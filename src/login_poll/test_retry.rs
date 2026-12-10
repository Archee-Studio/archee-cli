use std::cell::Cell;

use super::{ApiError, retry_transient};

#[tokio::test]
async fn stops_when_profile_verification_is_refused() {
    let calls = Cell::new(0);
    let result = retry_transient(|| async {
        calls.set(calls.get() + 1);
        Err::<(), _>(ApiError::Status {
            status: 401,
            detail: "token refused".to_owned(),
        })
    })
    .await;

    assert!(matches!(result, Err(ApiError::Status { status: 401, .. })));
    assert_eq!(calls.get(), 1);
}

#[tokio::test]
async fn a_lost_reply_is_asked_again_and_three_failures_give_up() {
    let calls = Cell::new(0);
    let result = retry_transient(|| async {
        calls.set(calls.get() + 1);
        if calls.get() == 1 {
            Err(ApiError::Status {
                status: 503,
                detail: "gateway".to_owned(),
            })
        } else {
            Ok("profile")
        }
    })
    .await;
    assert!(matches!(result, Ok("profile")));
    assert_eq!(calls.get(), 2);

    let calls = Cell::new(0);
    let result = retry_transient(|| async {
        calls.set(calls.get() + 1);
        Err::<(), _>(ApiError::Status {
            status: 500,
            detail: "down".to_owned(),
        })
    })
    .await;
    assert!(matches!(result, Err(ApiError::Status { status: 500, .. })));
    assert_eq!(calls.get(), 3);
}
