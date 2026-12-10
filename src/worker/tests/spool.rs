use std::collections::VecDeque;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use tokio::sync::{Notify, watch};

use super::{Failure, OutpostTransport, Runtime, Shared, WorkerTimings};
use crate::api::ApiError;
use crate::journal::Journal;
use crate::models::{
    AssignmentListing, ClaimedAssignment, OperationAck, OperationEnvelope, OperationResult,
};

struct Transport {
    receipts: Mutex<VecDeque<Result<OperationAck, ApiError>>>,
}

impl OutpostTransport for Transport {
    async fn register(&self, _: &str) -> Result<(), ApiError> {
        unreachable!()
    }

    async fn heartbeat(&self) -> Result<(), ApiError> {
        unreachable!()
    }

    async fn assignments(&self) -> Result<Vec<AssignmentListing>, ApiError> {
        unreachable!()
    }

    async fn claim(&self, _: &str) -> Result<ClaimedAssignment, ApiError> {
        unreachable!()
    }

    async fn feed(
        &self,
        _: &ClaimedAssignment,
        _: i64,
        _: u32,
    ) -> Result<Vec<OperationEnvelope>, ApiError> {
        unreachable!()
    }

    async fn renew(&self, _: &ClaimedAssignment) -> Result<(), ApiError> {
        unreachable!()
    }

    async fn start(&self, _: &ClaimedAssignment, _: &str, _: Option<&str>) -> Result<(), ApiError> {
        unreachable!()
    }

    async fn result(
        &self,
        lease: &ClaimedAssignment,
        id: &str,
        status: &str,
        result: &OperationResult,
        _: Option<&str>,
    ) -> Result<OperationAck, ApiError> {
        assert_eq!(lease.fence_token, 2);
        assert_eq!(id, "op");
        assert_eq!(status, "failed");
        assert_eq!(
            *result,
            OperationResult::Failure {
                error: "local error".into()
            }
        );
        self.receipts.lock().unwrap().pop_front().unwrap()
    }

    async fn release(&self, _: &ClaimedAssignment) -> Result<(), ApiError> {
        unreachable!()
    }
}

#[tokio::test]
async fn retries_a_spooled_receipt_until_the_transport_acknowledges_it() {
    let folder = tempfile::tempdir().unwrap();
    let mut runtime = Runtime {
        shared: Arc::new(Shared {
            transport: Transport {
                receipts: Mutex::new(VecDeque::from([
                    Err(ApiError::Status {
                        status: 503,
                        detail: "unavailable".into(),
                    }),
                    Ok(OperationAck {
                        receipt_status: "failed".into(),
                    }),
                ])),
            },
            timings: WorkerTimings::default(),
            draining: watch::channel(false).0,
            lease_lost: watch::channel(false).0,
            lease: Mutex::new(None),
            credential_lost: std::sync::atomic::AtomicBool::new(false),
        }),
        forced: Arc::new(Notify::new()),
        folder: folder.path().to_path_buf(),
        journals: folder.path().join("journal"),
        refused: HashSet::new(),
    };
    let lease = ClaimedAssignment {
        assignment_id: "assignment".into(),
        fence_token: 2,
        lease_token: "lease".into(),
        expires_at: "2099-01-01T00:00:00Z".into(),
    };
    let journal = Journal::open(&runtime.journals, &lease.assignment_id).unwrap();
    journal.received("op", 1).unwrap();
    journal.started("op").unwrap();
    journal
        .terminal(
            "op",
            "failed",
            &OperationResult::Failure {
                error: "local error".into(),
            },
        )
        .unwrap();
    let pending = journal.unacknowledged_results().unwrap();

    assert!(matches!(
        runtime.repost(&journal, &lease, &pending[0]).await,
        Err(Failure::Api(ApiError::Status { status: 503, .. }))
    ));
    assert_eq!(journal.unacknowledged_results().unwrap(), pending);
    runtime.repost(&journal, &lease, &pending[0]).await.unwrap();
    assert!(journal.unacknowledged_results().unwrap().is_empty());
}
