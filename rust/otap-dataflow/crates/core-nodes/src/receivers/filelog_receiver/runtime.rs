// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::{
    config::{CompiledConfig, Config},
    coordination::{self, Protocol, Session},
    delivery::{Correlation, send_attempt},
    runtime_worker::{self, Command, DiscoveryInputs},
    startup::{StartupError, WorkerInputs},
    workers::{self, WorkerOutcome, Workers},
};
use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_engine::{
    ReceiverFactory,
    control::NodeControlMsg,
    error::{Error, ReceiverErrorKind},
    local::receiver as local,
    memory_limiter::LocalReceiverAdmissionState,
    receiver::ReceiverWrapper,
    state_dir::StateDirectory,
    terminal_state::TerminalState,
    wiring_contract::{OutputFanoutRule, TopicRequirements, WiringContract},
    work_coordinator::{ParticipantEvent, WorkParticipant},
};
use otel_arrow_dfe_filelog_checkpoint::store::StateRoot;
use otel_arrow_dfe_otap::{OTAP_RECEIVER_FACTORIES, pdata::OtapPdata};
use std::time::{Duration, Instant};
use std::{num::NonZeroUsize, os::fd::AsFd, path::Path, sync::Arc};
use tokio::sync::oneshot;

/// Only the first request enqueues Drain. Subsequent requests can shorten,
/// but cannot restart, the deadline for the same worker and downstream path.
fn request_drain(until: &mut Option<Instant>, local: Duration, outer: Option<Instant>) -> bool {
    if let Some(deadline) = until {
        if let Some(outer) = outer {
            *deadline = (*deadline).min(outer);
        }
        return false;
    }
    let now = Instant::now();
    let deadline = now
        .checked_add(local)
        .unwrap_or_else(|| outer.unwrap_or(now));
    *until = Some(outer.map_or(deadline, |outer| deadline.min(outer)));
    true
}

struct Receiver {
    config: CompiledConfig,
    root: StateDirectory,
    pressure: LocalReceiverAdmissionState,
    participant: Option<WorkParticipant<Protocol>>,
}

fn invalid(message: impl ToString) -> ConfigError {
    ConfigError::InvalidUserConfig {
        error: message.to_string(),
    }
}

fn compile(
    value: &serde_json::Value,
    group: &str,
    pipeline: &str,
    node: &str,
) -> Result<CompiledConfig, ConfigError> {
    let config = Config::from_json(value.clone()).map_err(invalid)?;
    if !config.framing.force_flush_period.is_zero() {
        return Err(invalid(
            "experimental filelog supports only framing.force_flush_period: 0s; idle partial records are retained until more bytes arrive",
        ));
    }
    if config.rotation.on_truncate == super::config::TruncatePolicy::ReadNew {
        return Err(invalid(
            "experimental filelog supports only rotation.on_truncate: fail; restarting a truncated file at a new epoch is unsupported",
        ));
    }
    let compiled = config
        .compile(group, pipeline, node, Path::new(""))
        .map_err(invalid)?;
    let config = compiled.inputs().settings();
    if config.follow_symlinks {
        return Err(invalid(
            "experimental filelog requires follow_symlinks: false",
        ));
    }
    Ok(compiled)
}

#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Receiver)]
#[distributed_slice(OTAP_RECEIVER_FACTORIES)]
static FILELOG_RECEIVER: ReceiverFactory<OtapPdata> = ReceiverFactory {
    name: "urn:otel:receiver:filelog",
    create: |pipeline, node, user, receiver, _| {
        if pipeline.num_cores() != 1 || user.outputs.len() > 1 {
            return Err(invalid("filelog requires one core and one direct output"));
        }
        let root = pipeline
            .state_directory()
            .cloned()
            .ok_or_else(|| invalid("filelog requires a durable state directory"))?;
        let config = compile(
            &user.config,
            pipeline.pipeline_group_id().as_ref(),
            pipeline.pipeline_id().as_ref(),
            receiver.name.as_ref(),
        )?;
        let pressure =
            LocalReceiverAdmissionState::from_process_state(&pipeline.memory_pressure_state());
        let participant = config
            .inputs()
            .settings()
            .discovery
            .coordinated
            .then(|| pipeline.work_coordinator::<Protocol>(coordination::ROLE))
            .transpose()
            .map_err(invalid)?;
        Ok(ReceiverWrapper::local(
            Receiver {
                config,
                root,
                pressure,
                participant,
            },
            node,
            user,
            receiver,
        )
        .with_startup_readiness())
    },
    context_declarations: None,
    work_coordinators: Some(coordination::declarations),
    wiring_contract: WiringContract {
        topic_requirements: TopicRequirements::SUBSCRIBER_ACK
            .union(TopicRequirements::SINGLE_SUBSCRIBER),
        output_fanout: OutputFanoutRule::ExactlyOneDestination,
    },
    validate_config: |value| compile(value, "group", "pipeline", "filelog").map(drop),
};

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for Receiver {
    async fn start(
        self: Box<Self>,
        mut control: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        if let Some(mut idle) = self.collect(&mut control, &effects).await? {
            // Collection returned only after both joins and the release receipt.
            // No worker channels, namespace lock or tickets survive into idle.
            #[cfg(test)]
            if let Some(p) = super::runtime_tests::probe() {
                p.drain_event(super::runtime_tests::DrainEvent::Retired);
            }
            loop {
                tokio::select! {
                    biased;
                    event = idle.recv() => match event {
                        Ok(ParticipantEvent::Assignments(view)) if view.assignments.is_empty() => {}
                        Ok(ParticipantEvent::CoordinatorNotice(())) => {}
                        other => return Err(Error::ReceiverError {
                            receiver: effects.receiver_id(), kind: ReceiverErrorKind::Other,
                            error: other.err().map_or_else(|| "filelog does not support reassignment".into(), |e| e.to_string()),
                            source_detail: String::new(),
                        }),
                    },
                    msg = control.recv() => match msg? {
                        NodeControlMsg::Shutdown { .. } => break,
                        NodeControlMsg::DrainIngress { .. } => {
                            effects.notify_receiver_drained().await?;
                            break;
                        }
                        #[cfg(test)]
                        NodeControlMsg::MemoryPressureChanged { .. } => {
                            if let Some(p) = super::runtime_tests::probe() {
                                p.drain_event(super::runtime_tests::DrainEvent::IdleControl);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(TerminalState::default())
    }
}

impl Receiver {
    async fn collect(
        self: Box<Self>,
        control: &mut local::ControlChannel<OtapPdata>,
        effects: &local::EffectHandler<OtapPdata>,
    ) -> Result<Option<WorkParticipant<Protocol>>, Error> {
        let error = |error: String| Error::ReceiverError {
            receiver: effects.receiver_id(),
            kind: ReceiverErrorKind::Other,
            error,
            source_detail: String::new(),
        };
        let Receiver {
            root,
            config,
            pressure,
            participant,
        } = *self;
        let drain_timeout = config.inputs().settings().drain_timeout;
        let mut workers = Workers::new(config.inputs().settings().worker_shutdown_timeout)
            .map_err(|e| error(e.to_string()))?;
        let cancel = workers.cancellation();
        let (observations, input, mut output) = workers::channels(
            NonZeroUsize::MIN,
            NonZeroUsize::MIN,
            cancel.clone(),
            cancel.clone(),
        );
        let (scanner_tx, scanner_rx) = oneshot::channel::<runtime_worker::ScannerSetup>();
        let (ready_tx, mut ready) = oneshot::channel();
        let (done_tx, mut done) = oneshot::channel();
        let (pause_tx, paused) = tokio::sync::watch::channel(pressure.should_shed_ingress());
        let intake = runtime_worker::Intake {
            budget: Arc::default(),
            paused,
        };
        let mut reader_ready = Some(ready_tx);
        let endpoint = DiscoveryInputs {
            observations,
            setup: scanner_rx,
            intake: intake.clone(),
            ready: if participant.is_some() {
                reader_ready.take()
            } else {
                None
            },
        };
        let mut joined = None;
        let mut session = None;
        let mut loss = participant.as_ref().map(WorkParticipant::authority_loss);
        let commands = output.command_sender();
        #[cfg(test)]
        let probe = super::runtime_tests::probe();
        #[cfg(test)]
        if let Some(p) = &probe {
            p.register(commands.clone());
        }
        let setup = async {
            let authority = if let Some(participant) = participant {
                session = Some(
                    Session::activate(participant)
                        .await
                        .map_err(|e| error(e.to_string()))?,
                );
                let session = session.as_ref().expect("activated");
                let (tx, rx) = oneshot::channel();
                let receipt = session
                    .connect(endpoint, tx)
                    .map_err(|e| error(e.to_string()))?;
                joined = Some(rx);
                receipt
                    .await
                    .map_err(|_| error("filelog discovery startup abandoned".into()))?
                    .map_err(|e| error(e.to_string()))?;
                let grant = session.grant();
                Some((
                    grant.clone(),
                    grant.try_admit().map_err(|e| error(e.to_string()))?,
                ))
            } else {
                workers
                    .start_discovery(move |cancel| endpoint.run(cancel))
                    .map_err(|e| error(e.to_string()))?;
                None
            };
            workers
                .start_read_checkpoint(move |cancel| {
                    let result = (|| {
                        let root = StateRoot::from_borrowed_fd(root.as_fd())?;
                        #[cfg(not(test))]
                        let startup = WorkerInputs::open(config, &root, &cancel)?;
                        #[cfg(test)]
                        let startup = WorkerInputs::open_observing(config, &root, &cancel, || {
                            if let Some(probe) = &probe {
                                probe.namespace_locked();
                            }
                        })?;
                        runtime_worker::run(
                            startup,
                            input,
                            scanner_tx,
                            reader_ready,
                            intake,
                            cancel,
                            authority,
                            #[cfg(test)]
                            probe,
                        )
                    })();
                    let _ = done_tx.send(result);
                })
                .map_err(|e| error(e.to_string()))
        };
        let startup = if loss.is_none() {
            setup.await
        } else {
            tokio::pin!(setup);
            loop {
                tokio::select! {
                    biased;
                    _ = async { loss.as_mut().expect("coordinated").changed().await }, if loss.is_some() => break Err(error("filelog coordinator authority lost during startup".into())),
                    msg = control.recv() => match msg {
                        Ok(NodeControlMsg::MemoryPressureChanged { update }) => {
                            pressure.apply(update);
                            let _ = pause_tx.send_replace(pressure.should_shed_ingress());
                        }
                        Ok(NodeControlMsg::Shutdown { .. } | NodeControlMsg::DrainIngress { .. }) => break Err(error("filelog startup interrupted".into())),
                        Err(e) => break Err(e.into()),
                        _ => {}
                    },
                    result = &mut setup => break result,
                }
            }
        };
        let reader_started = startup.is_ok();
        let mut starting = true;
        let mut draining = false;
        let mut send = std::pin::pin!(None);
        let mut sending: Option<Correlation> = None;
        // One outstanding batch permits at most one matching Ack/Nack. Keep it
        // and its send outcome here until a worker command slot becomes available.
        let mut awaiting_reply: Option<Correlation> = None;
        let mut pending_sent = None;
        let mut pending_reply = None;
        let mut pending_drain = false;
        let mut revoked = false;
        let mut engine_drain = false;
        let mut drain_until: Option<Instant> = None;
        let reactor = async {
            startup?;
            loop {
                tokio::select! {
                    biased;
                    _ = async { tokio::time::sleep_until(drain_until.expect("drain deadline").into()).await }, if drain_until.is_some() => {
                        return Err(error("filelog delivery drain timed out".into()));
                    }
                    _ = async { loss.as_mut().expect("coordinated").changed().await }, if loss.is_some() => {
                        return Err(error("filelog coordinator authority lost".into()));
                    }
                    result = async {session.as_mut().expect("coordinated").revoked().await}, if session.is_some() && !revoked => {
                        result.map_err(|e| error(e.to_string()))?;
                        if starting { return Err(error("filelog grant revoked during startup".into())); }
                        revoked = true;
                        let _ = pause_tx.send_replace(true);
                        if request_drain(&mut drain_until, drain_timeout, None) {
                            draining = true;
                            pending_drain = true;
                        }
                    }
                    _ = cancel.cancelled() => {
                        if draining { break; }
                        return Err(error("filelog worker stopped".to_owned()));
                    }
                    message = control.recv() => {
                        let (data, ack) = match message? {
                            NodeControlMsg::Shutdown { .. } => { draining = false; break; },
                            NodeControlMsg::DrainIngress { deadline, .. } => {
                                engine_drain = true;
                                if starting && session.is_some() {
                                    return Err(error("filelog coordinator startup interrupted".into()));
                                }
                                if session.is_some() {
                                    let _ = pause_tx.send_replace(true);
                                }
                                if request_drain(&mut drain_until, drain_timeout, Some(deadline)) {
                                    draining = true;
                                    pending_drain = true;
                                    #[cfg(test)]
                                    if let Some(p) = super::runtime_tests::probe() {
                                        p.drain_event(super::runtime_tests::DrainEvent::Armed);
                                    }
                                }
                                continue;
                            }
                            NodeControlMsg::Ack(ack) => (ack.unwind.route.calldata, true),
                            NodeControlMsg::Nack(nack) => (nack.unwind.route.calldata, false),
                            NodeControlMsg::MemoryPressureChanged { update } => {
                                pressure.apply(update);
                                let _ = pause_tx.send_if_modified(|paused| {
                                    let next = (draining && session.is_some()) || pressure.should_shed_ingress();
                                    let changed = next != *paused;
                                    *paused = next;
                                    changed
                                });
                                continue;
                            }
                            _ => continue,
                        };
                        if awaiting_reply.is_some_and(|id| data == id.calldata()) {
                            awaiting_reply = None;
                            pending_reply = Some(Command::Completion(data, ack));
                        }
                    }
                    permit = commands.reserve(), if pending_drain || pending_sent.is_some()
                        || (sending.is_none() && pending_reply.is_some()) => {
                        let permit = permit.map_err(|_| error(workers::ChannelError::CommandsClosed.to_string()))?;
                        if pending_drain {
                            permit.send(Command::Drain);
                            pending_drain = false;
                            #[cfg(test)]
                            if let Some(p) = super::runtime_tests::probe() {
                                p.drain_event(super::runtime_tests::DrainEvent::Queued);
                            }
                        } else if let Some(sent) = pending_sent.take() {
                            permit.send(sent);
                        } else {
                            permit.send(pending_reply.take().expect("pending completion"));
                        }
                    }
                    ready_result = &mut ready, if starting => {
                        ready_result.map_err(|_| error("read worker failed during startup".to_owned()))?;
                        starting = false;
                        effects.signal_ready();
                    }
                    outcome = async {
                        send.as_mut().as_pin_mut().expect("pending publication").await
                    }, if sending.is_some() => {
                        let id = sending.take().expect("pending publication");
                        send.set(None);
                        pending_sent = Some(Command::Sent(id, outcome?));
                        #[cfg(test)]
                        if commands.capacity() == 0 && let Some(p) = super::runtime_tests::probe() {
                            p.drain_event(super::runtime_tests::DrainEvent::PublicationBlocked);
                        }
                    }
                    batch = output.batch(), if !starting && sending.is_none()
                        && pending_sent.is_none() && pending_reply.is_none() && !pending_drain => {
                        let attempt = match batch {
                            Ok(attempt) => attempt,
                            Err(_) if draining => break,
                            Err(e) => return Err(error(e.to_string())),
                        };
                        sending = Some(attempt.correlation);
                        awaiting_reply = sending;
                        send.set(Some(send_attempt(effects, attempt, cancel.cancelled())));
                    }
                }
            }
            Ok(())
        };
        // Bound the whole drain, including a blocked worker command or downstream send.
        let result = reactor.await;
        let deadline = cancel.cancel();
        let mut report = workers.join().await;
        let remote_requested = joined.is_some();
        if let Some(rx) = joined {
            report.discovery = tokio::time::timeout_at(deadline.into(), rx)
                .await
                .ok()
                .and_then(Result::ok);
        }
        let clean = |outcome: &Option<WorkerOutcome>| {
            matches!(
                outcome,
                Some(WorkerOutcome::Joined {
                    deadline_missed: false
                })
            )
        };
        if (reader_started && !clean(&report.read_checkpoint))
            || ((remote_requested || report.discovery.is_some()) && !clean(&report.discovery))
        {
            let cause = result.err().map(|e| format!("{e}; ")).unwrap_or_default();
            return Err(error(format!("{cause}filelog worker shutdown: {report:?}")));
        }
        if !reader_started {
            result?;
            return Err(error("filelog read worker not started".into()));
        }
        // Once joined the result is available even if worker exit and channel closure raced.
        let worker_result = done.try_recv().map_err(|e| error(e.to_string()))?;
        let completed_drain = matches!(worker_result, Ok(runtime_worker::WorkerExit::Drained));
        if let Err(e) = worker_result {
            let expected_shutdown = e.downcast_ref::<workers::ChannelError>()
                == Some(&workers::ChannelError::Cancelled)
                || matches!(
                    e.downcast_ref::<StartupError>(),
                    Some(StartupError::Worker(workers::ChannelError::Cancelled))
                );
            if !expected_shutdown {
                return Err(error(e.to_string()));
            }
        }
        result?;
        if draining {
            if loss.as_ref().is_some_and(|rx| *rx.borrow()) {
                return Err(error(
                    "filelog coordinator authority lost during drain".into(),
                ));
            }
            if !completed_drain {
                return Err(error(
                    "filelog worker stopped before completing drain".to_owned(),
                ));
            }
            if revoked {
                let session = session.expect("coordinated");
                session.release().await.map_err(|e| error(e.to_string()))?;
                if !engine_drain {
                    return Ok(Some(session.into_participant()));
                }
            }
            effects.notify_receiver_drained().await?;
        }
        Ok(None)
    }
}

/// Scenario: the experimental factory validates idle-flush and truncate settings for a literal file.
/// Guarantees: default and explicit zero idle flush are accepted, while unsupported behavior names the required setting.
#[cfg(test)]
#[test]
fn experimental_config_rejects_unsupported_behavior() {
    let mut value = serde_json::json!({"include":["/logs/app.log"]});
    let validate = FILELOG_RECEIVER.validate_config;
    validate(&value).unwrap();
    value["framing"] = serde_json::json!({"force_flush_period":"0s"});
    validate(&value).unwrap();
    value["framing"]["force_flush_period"] = "100ms".into();
    assert!(
        validate(&value)
            .unwrap_err()
            .to_string()
            .contains("framing.force_flush_period: 0s")
    );
    value["framing"]["force_flush_period"] = "0s".into();
    value["rotation"] = serde_json::json!({"on_truncate":"read_new"});
    assert!(
        validate(&value)
            .unwrap_err()
            .to_string()
            .contains("rotation.on_truncate: fail")
    );
}
