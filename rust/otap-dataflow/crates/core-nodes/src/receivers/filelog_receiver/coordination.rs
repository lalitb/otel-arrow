// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Experimental one-time control-plane rendezvous. No source observations,
//! scanner state, durable progress or payloads are sent via the coordinator.

use super::{
    config::Config,
    runtime_worker::{self, Intake, Offer, ScannerSetup},
    workers::{Cancellation, Discovery, WorkerOutcome, Workers},
};
use async_trait::async_trait;
use otel_arrow_dfe_config::{error::Error as ConfigError, node::NodeUserConfig};
use otel_arrow_dfe_engine::work_coordinator::*;
use tokio::sync::oneshot;

pub(super) const ROLE: &str = "discovery";
const SOURCE: &str = "source";

pub(super) struct Protocol;
impl WorkProtocol for Protocol {
    type Work = ();
    type ParticipantRequest = Connect;
    type CoordinatorNotice = ();
}

pub(super) struct Endpoint {
    pub(super) observations: Discovery<Offer>,
    pub(super) setup: oneshot::Receiver<ScannerSetup>,
    pub(super) intake: Intake,
    pub(super) ready: Option<oneshot::Sender<()>>,
}

impl Endpoint {
    pub(super) fn run(self, cancel: Cancellation) {
        let Some(setup) = futures::executor::block_on(self.observations.receive_setup(self.setup))
        else {
            return;
        };
        if self.ready.is_some_and(|tx| tx.send(()).is_err()) {
            return;
        }
        if let Err(error) = runtime_worker::discover(setup, self.observations, self.intake, cancel)
        {
            panic!("filelog discovery stopped: {error}");
        }
    }
}

pub(super) struct Connect {
    grant: AssignmentGrant,
    endpoint: Endpoint,
    started: oneshot::Sender<Result<(), CoordinatorError>>,
    joined: oneshot::Sender<WorkerOutcome>,
}

// Until `started`, neither the scanner setup nor any observation can be
// populated. Charge one Tokio mpsc allocation block (32 slots on 64-bit)
// plus a conservative 32 KiB for channel controls, four oneshots, the
// pressure watch, shared probe/cancellation state, and the short grant ID.
// Shared objects are charged once, not once per handle. Subsequent discovery
// allocations remain in Filelog's separately bounded discovery budget.
const CONNECT_BYTES: usize = size_of::<Connect>() + 32 * size_of::<Offer>() + 32 * 1024;
impl RetainedBytes for Connect {
    fn retained_bytes(&self) -> usize {
        CONNECT_BYTES
    }
}

pub(super) fn declarations(
    user: &NodeUserConfig,
) -> Result<Vec<CoordinatorDeclaration>, ConfigError> {
    let config =
        Config::from_json(user.config.clone()).map_err(|e| ConfigError::InvalidUserConfig {
            error: e.to_string(),
        })?;
    if !config.discovery.coordinated {
        return Ok(Vec::new());
    }
    #[cfg(test)]
    let control = super::runtime_tests::probe().map(|p| p.provider_control);
    let mut declaration = CoordinatorDeclaration::new::<Protocol, _>(ROLE, move || {
        Box::new(Provider {
            #[cfg(test)]
            control,
        })
    });
    declaration.limits = CoordinatorLimits {
        participants: 1,
        catalog_items: 1,
        catalog_bytes: 256,
        message_items: 1,
        message_bytes: CONNECT_BYTES + 256,
        ..Default::default()
    };
    Ok(vec![declaration])
}

#[cfg(test)]
pub(super) enum TestControl {
    Withdraw,
    Fail,
}

struct Provider {
    #[cfg(test)]
    control: Option<flume::Receiver<TestControl>>,
}

struct HostWorkers(Workers);

impl Drop for HostWorkers {
    fn drop(&mut self) {
        self.0.finish_discovery_host();
    }
}

#[async_trait(?Send)]
impl WorkCoordinator<Protocol> for Provider {
    async fn run(
        self: Box<Self>,
        mut runtime: CoordinatorRuntime<Protocol>,
    ) -> Result<(), CoordinatorError> {
        runtime
            .replace_catalog(vec![WorkSpec {
                id: WorkId(SOURCE.into()),
                work: (),
            }])
            .await?;
        runtime.ready()?;
        let stop = runtime.shutdown_signal();
        let mut owner = None;
        let result = loop {
            #[cfg(test)]
            let control = async {
                if let Some(rx) = &self.control
                    && let Ok(command) = rx.recv_async().await
                {
                    return command;
                }
                std::future::pending().await
            };
            #[cfg(test)]
            let request = tokio::select! {
                biased;
                command = control => match command {
                    TestControl::Withdraw => { runtime.replace_catalog(Vec::new()).await?; continue; }
                    TestControl::Fail => break Err(CoordinatorError::Failed("injected discovery failure".into())),
                },
                request = runtime.recv() => request,
            };
            #[cfg(not(test))]
            let request = runtime.recv().await;
            let (session, request) = match request {
                Ok(request) => request,
                Err(CoordinatorError::Unavailable) if *stop.borrow() => break Ok(()),
                Err(error) => break Err(error),
            };
            let Connect {
                grant,
                endpoint,
                started,
                joined,
            } = request;
            if owner.is_some()
                || grant.identity().session != session
                || grant.identity().work_id.0 != SOURCE
            {
                let _ = started.send(Err(CoordinatorError::Stale));
                continue;
            }
            // This authenticates current admission in the *issuing* domain.
            // Issuer provenance relies on Session::connect using its own grant.
            let ticket = match grant.try_admit() {
                Ok(ticket) => ticket,
                Err(error) => {
                    let _ = started.send(Err(error));
                    continue;
                }
            };
            let mut workers = HostWorkers(Workers::sharing(endpoint.observations.cancellation()));
            if let Err(error) = workers.0.start_observed_discovery(joined, move |cancel| {
                let _ticket = ticket;
                endpoint.run(cancel);
            })
            {
                break Err(CoordinatorError::Failed(error.to_string()));
            }
            owner = Some(workers);
            if started.send(Ok(())).is_err() {
                break Err(CoordinatorError::Failed(
                    "filelog participant abandoned startup".into(),
                ));
            }
        };
        if let Some(mut workers) = owner {
            let report = workers.0.join().await;
            if report.discovery
                != Some(WorkerOutcome::Joined {
                    deadline_missed: false,
                })
            {
                workers.0.await_discovery_exit().await;
                return Err(CoordinatorError::Failed(format!(
                    "filelog discovery shutdown: {report:?}"
                )));
            }
        }
        result
    }
}

pub(super) struct Session {
    participant: WorkParticipant<Protocol>,
    grant: AssignmentGrant,
}

pub(super) struct BatchAdmission {
    grant: AssignmentGrant,
    current: Option<AdmissionTicket>,
    carry: Option<AdmissionTicket>,
    pub(super) closed: bool,
}

impl BatchAdmission {
    pub(super) fn new(grant: AssignmentGrant) -> Self {
        Self {
            grant,
            current: None,
            carry: None,
            closed: false,
        }
    }

    pub(super) fn begin(&mut self, carry: bool) -> bool {
        let Ok(ticket) = self.grant.try_admit() else {
            self.closed = true;
            return false;
        };
        let slot = if carry {
            &mut self.carry
        } else {
            &mut self.current
        };
        debug_assert!(slot.is_none());
        *slot = Some(ticket);
        true
    }

    pub(super) fn applied(&mut self) {
        self.current = self.carry.take();
    }
    pub(super) fn valid_current(&self) -> bool {
        self.current.as_ref().is_some_and(AdmissionTicket::is_valid)
    }
}

impl Session {
    pub(super) async fn activate(
        mut participant: WorkParticipant<Protocol>,
    ) -> Result<Self, CoordinatorError> {
        participant.ready_for_assignments().await?;
        let mut accepted = None;
        loop {
            let ParticipantEvent::Assignments(snapshot) = participant.recv().await? else {
                continue;
            };
            if snapshot.assignments.is_empty() {
                continue;
            }
            let [assignment] = snapshot.assignments.as_slice() else {
                return Err(CoordinatorError::Stale);
            };
            if assignment.work.id.0 != SOURCE {
                return Err(CoordinatorError::Stale);
            }
            match &assignment.phase {
                AssignmentPhase::Offered(id) => {
                    participant.accept(id).await?;
                    accepted = Some(id.clone());
                }
                AssignmentPhase::Active(grant) if accepted.as_ref() == Some(grant.identity()) => {
                    participant.activated(grant).await?;
                    return Ok(Self {
                        participant,
                        grant: grant.clone(),
                    });
                }
                _ => return Err(CoordinatorError::Stale),
            }
        }
    }

    pub(super) fn grant(&self) -> &AssignmentGrant {
        &self.grant
    }

    pub(super) fn connect(
        &self,
        endpoint: Endpoint,
        joined: oneshot::Sender<WorkerOutcome>,
    ) -> Result<oneshot::Receiver<Result<(), CoordinatorError>>, CoordinatorError> {
        let (started, receipt) = oneshot::channel();
        self.participant.request(Connect {
            grant: self.grant.clone(),
            endpoint,
            started,
            joined,
        })?;
        Ok(receipt)
    }

    pub(super) async fn revoked(&mut self) -> Result<(), CoordinatorError> {
        loop {
            if let ParticipantEvent::Assignments(view) = self.participant.recv().await? {
                match view.assignments.as_slice() {
                    [work] if matches!(&work.phase, AssignmentPhase::Revoking(g) if g.identity() == self.grant.identity()) =>
                    {
                        return Ok(());
                    }
                    [work] if matches!(&work.phase, AssignmentPhase::Active(g) if g.identity() == self.grant.identity()) =>
                        {}
                    _ => return Err(CoordinatorError::Stale),
                }
            }
        }
    }

    pub(super) async fn release(&self) -> Result<(), CoordinatorError> {
        self.participant.released(&self.grant).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receivers::filelog_receiver::workers;
    use std::{num::NonZeroUsize, sync::Arc, time::Duration};

    fn endpoint(cancel: Cancellation) -> (Endpoint, oneshot::Sender<ScannerSetup>) {
        let (observations, _, _) = workers::channels::<Offer, (), ()>(
            NonZeroUsize::MIN,
            NonZeroUsize::MIN,
            cancel.clone(),
            cancel,
        );
        let (tx, setup) = oneshot::channel();
        let (_, paused) = tokio::sync::watch::channel(false);
        (
            Endpoint {
                observations,
                setup,
                intake: Intake {
                    budget: Arc::default(),
                    paused,
                },
                ready: None,
            },
            tx,
        )
    }

    /// Scenario: a bound participant connects before installation, then twice after activation.
    /// Guarantees: only the authorized first connection starts; cancellation proves native join independently of host shutdown.
    #[tokio::test]
    async fn connect_requires_activation_and_is_single_use() {
        let timeout = Duration::from_secs(30);
        tokio::time::timeout(
            timeout,
            tokio::task::LocalSet::new().run_until(async {
                let id = ParticipantSession {
                    core_id: 0,
                    generation: 1,
                    nonce: 1,
                };
                let (withdraw, commands) = flume::bounded(1);
                let declaration = CoordinatorDeclaration::new::<Protocol, _>(ROLE, move || {
                    Box::new(Provider { control: Some(commands) })
                });
                let (binding, task) = declaration
                    .prepare(
                        CoordinatorKey {
                            group_id: "g".into(),
                            pipeline_id: "p".into(),
                            node_id: "logs".into(),
                            role: ROLE.into(),
                        },
                        vec![id],
                        Arc::new(|_| {}),
                    )
                    .unwrap();
                let (_ready, run) = task.into_parts();
                let host = tokio::task::spawn_local(run());
                let mut participant = binding.take::<Protocol>(0, 1).unwrap();
                participant.ready_for_assignments().await.unwrap();
                let grant = loop {
                    if let ParticipantEvent::Assignments(view) = participant.recv().await.unwrap()
                        && let [work] = view.assignments.as_slice()
                    {
                        match &work.phase {
                            AssignmentPhase::Offered(id) => participant.accept(id).await.unwrap(),
                            AssignmentPhase::Active(grant) => break grant.clone(),
                            _ => panic!("unexpected withdrawal"),
                        }
                    }
                };
                let mut session = Session { participant, grant };
                let workers = Workers::new(timeout).unwrap();
                let connect = || {
                    let (endpoint, setup) = endpoint(workers.cancellation());
                    let (tx, joined) = oneshot::channel();
                    (session.connect(endpoint, tx).unwrap(), setup, joined)
                };
                let (early, _, _) = connect();
                assert!(matches!(early.await.unwrap(), Err(CoordinatorError::Stale)));
                session.participant.activated(&session.grant).await.unwrap();
                let (started, setup, joined) = connect();
                started.await.unwrap().unwrap();
                let (duplicate, _, _) = connect();
                assert!(matches!(
                    duplicate.await.unwrap(),
                    Err(CoordinatorError::Stale)
                ));
                withdraw.send(TestControl::Withdraw).unwrap();
                session.revoked().await.unwrap();
                // No read worker was started. Only discovery can prevent retirement.
                assert!(session.release().await.is_err(), "live scanner lost its admission ticket");
                let _ = workers.cancellation().cancel();
                assert_eq!(
                    joined.await.unwrap(),
                    WorkerOutcome::Joined {
                        deadline_missed: false
                    }
                );
                assert!(setup.is_closed());
                session.release().await.unwrap();
                assert_eq!(binding.status().catalog_items, 0);
                assert!(!binding.status().stopped);
                binding.begin_shutdown();
                drop(session);
                host.await.unwrap().unwrap();
            }),
        )
        .await
        .expect("host lifecycle deadline");
    }
}
