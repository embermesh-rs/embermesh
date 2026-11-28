//! Running the roles' storage futures to completion on the spot.

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

/// Polls `fut` once with a no-op waker and returns its output.
///
/// # Panics
///
/// If the future is pending: every storage backend in the host completes without waiting.
pub fn block_now<F: Future>(fut: F) -> F::Output {
    let mut cx = Context::from_waker(Waker::noop());
    match pin!(fut).poll(&mut cx) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("block_now: the future is pending, host storage must not wait"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_future_completes() {
        assert_eq!(block_now(async { 7 }), 7);
    }

    #[test]
    #[should_panic(expected = "pending")]
    fn pending_future_panics() {
        block_now(std::future::pending::<()>());
    }
}
