//! Worker transport tests: a scripted transport stands in for the HTTP client.

use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;

use super::*;
use crate::models::{AssignmentListing, OperationAck, OperationEnvelope, OperationResult};

type Script<T> = StdMutex<VecDeque<Result<T, ApiError>>>;

fn scripted<T>(answers: impl IntoIterator<Item = Result<T, ApiError>>) -> Script<T> {
    StdMutex::new(answers.into_iter().collect())
}

fn take<T>(
    script: &Script<T>,
    fallback: impl FnOnce() -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    script
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .pop_front()
        .unwrap_or_else(fallback)
}

/// A transport that answers from scripts and records every call, so lease and journal rules
/// run without a server.
#[derive(Default)]
struct ScriptedTransport {
    calls: StdMutex<Vec<String>>,
    register: Script<()>,
    heartbeat: Script<()>,
    assignments: Script<Vec<AssignmentListing>>,
    claim: Script<ClaimedAssignment>,
    feed: Script<Vec<OperationEnvelope>>,
    renew: Script<()>,
    start: Script<()>,
    result: Script<OperationAck>,
    release: Script<()>,
}

impl ScriptedTransport {
    fn record(&self, call: impl Into<String>) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.into());
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[expect(
    clippy::panic_in_result_fn,
    reason = "a scripted transport must stop the test on an unscripted call"
)]
fn unreachable<T>() -> Result<T, ApiError> {
    panic!("the worker made an unscripted call")
}

impl OutpostTransport for ScriptedTransport {
    async fn register(&self, _workdir_id: &str) -> Result<(), ApiError> {
        self.record("register");
        take(&self.register, unreachable)
    }

    async fn heartbeat(&self) -> Result<(), ApiError> {
        self.record("heartbeat");
        take(&self.heartbeat, || Ok(()))
    }

    async fn assignments(&self) -> Result<Vec<AssignmentListing>, ApiError> {
        self.record("assignments");
        take(&self.assignments, || Ok(Vec::new()))
    }

    async fn claim(&self, assignment_id: &str) -> Result<ClaimedAssignment, ApiError> {
        self.record(format!("claim:{assignment_id}"));
        take(&self.claim, unreachable)
    }

    async fn feed(
        &self,
        _lease: &ClaimedAssignment,
        after: i64,
        _wait_seconds: u32,
    ) -> Result<Vec<OperationEnvelope>, ApiError> {
        self.record(format!("feed:{after}"));
        take(&self.feed, || Ok(Vec::new()))
    }

    async fn renew(&self, _lease: &ClaimedAssignment) -> Result<(), ApiError> {
        self.record("renew");
        take(&self.renew, || Ok(()))
    }

    async fn start(
        &self,
        _lease: &ClaimedAssignment,
        operation_id: &str,
        _project_id: Option<&str>,
    ) -> Result<(), ApiError> {
        self.record(format!("start:{operation_id}"));
        take(&self.start, || Ok(()))
    }

    async fn result(
        &self,
        _lease: &ClaimedAssignment,
        operation_id: &str,
        _status: &str,
        _result: &OperationResult,
        _project_id: Option<&str>,
    ) -> Result<OperationAck, ApiError> {
        self.record(format!("result:{operation_id}"));
        take(&self.result, || {
            Ok(OperationAck {
                receipt_status: "succeeded".to_owned(),
            })
        })
    }

    async fn release(&self, _lease: &ClaimedAssignment) -> Result<(), ApiError> {
        self.record("release");
        take(&self.release, || Ok(()))
    }
}

fn a_lease(expires_at: &str) -> ClaimedAssignment {
    ClaimedAssignment {
        assignment_id: "assignment-1".to_owned(),
        fence_token: 7,
        lease_token: "lease-1".to_owned(),
        expires_at: expires_at.to_owned(),
    }
}

fn shared(
    transport: ScriptedTransport,
) -> (
    Arc<Shared<ScriptedTransport>>,
    watch::Receiver<bool>,
    watch::Receiver<bool>,
) {
    let (draining, draining_seen) = watch::channel(false);
    let (lease_lost, lease_seen) = watch::channel(false);
    let shared = Arc::new(Shared {
        transport,
        timings: WorkerTimings::default(),
        draining,
        lease_lost,
        lease: Mutex::new(None),
        credential_lost: AtomicBool::new(false),
    });
    (shared, draining_seen, lease_seen)
}

#[tokio::test]
async fn an_invalid_lease_is_discarded() {
    for (expires_at, expected_calls) in [
        ("2099-01-01T00:00:00Z", &["renew"][..]),
        ("2000-01-01T00:00:00Z", &[][..]),
    ] {
        let transport = ScriptedTransport {
            renew: scripted([Err(ApiError::Status {
                status: 403,
                detail: "fence moved".to_owned(),
            })]),
            ..Default::default()
        };
        let (shared, _draining, lease_seen) = shared(transport);
        shared.set_lease(Some(a_lease(expires_at)));
        shared.renew().await;

        assert!(*lease_seen.borrow(), "{expires_at}");
        assert!(shared.current_lease().is_none(), "{expires_at}");
        assert_eq!(shared.transport.calls(), expected_calls, "{expires_at}");
    }
}

#[tokio::test]
async fn a_rejected_credential_drains_the_worker() {
    let transport = ScriptedTransport {
        heartbeat: scripted([Err(ApiError::Status {
            status: 401,
            detail: "token revoked".to_owned(),
        })]),
        ..Default::default()
    };
    let (shared, draining_seen, _lease_seen) = shared(transport);

    Arc::clone(&shared).heartbeat_loop().await;

    assert!(*draining_seen.borrow());
    assert!(
        shared
            .credential_lost
            .load(std::sync::atomic::Ordering::SeqCst)
    );
}

mod spool;
