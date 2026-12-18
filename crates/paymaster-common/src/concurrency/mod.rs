use std::future::Future;

mod shared;
mod workers;

pub use shared::SyncValue;
use thiserror::Error;
use tokio::task::JoinError;
pub use workers::ConcurrentExecutor;

#[derive(Error, Debug)]
pub enum Error {
    /// Indicates a join error on the concurrency Runtime
    #[error(transparent)]
    Join(#[from] JoinError),

    /// Indicates that no workers have been registered
    #[error("no workers")]
    NoWorkers,
}

/// Run independent reads concurrently, preserving the error order of sequential awaits.
/// A failed first read cancels the second. A failed second read waits for the first.
pub async fn try_join_ordered<A, B, E, F>(first: impl Future<Output = Result<A, E>>, second: impl Future<Output = Result<B, F>>) -> Result<(A, B), E>
where
    E: From<F>,
{
    // Keep the second result nested so only the first error can short-circuit.
    let (a, b) = tokio::try_join!(biased; first, async { Ok(second.await) })?;
    Ok((a, b?))
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};
    use std::time::Duration;

    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use super::try_join_ordered;

    #[tokio::test]
    async fn concurrent_reads_preserve_error_order() {
        let (tx, rx) = oneshot::channel();
        let first = async {
            rx.await.unwrap();
            Err::<(), _>("first")
        };
        let second = async {
            tx.send(()).unwrap();
            Err::<(), _>("second")
        };
        let result = timeout(Duration::from_secs(1), try_join_ordered(first, second)).await.unwrap();
        assert_eq!(result, Err("first"));
    }

    #[tokio::test]
    async fn first_error_does_not_wait_for_second_read() {
        let result = try_join_ordered(ready(Err::<(), _>("first")), pending::<Result<(), &str>>());
        assert_eq!(timeout(Duration::from_secs(1), result).await.unwrap(), Err("first"));
    }
}
