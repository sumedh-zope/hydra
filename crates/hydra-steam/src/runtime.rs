//! The crate's tokio runtime and the cancel handle its blocking calls take.

use std::future::Future;
use std::sync::OnceLock;

use tokio_util::sync::CancellationToken;

use crate::{Error, Result};

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("hydra-steam")
            .enable_all()
            .build()
            .expect("the Steam runtime")
    })
}

/// Runs `future` on the crate's runtime in the background.
pub(crate) fn spawn<F>(future: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    runtime().spawn(future);
}

/// Runs `future` on the crate's runtime and blocks the calling thread until
/// it ends. Not for the runtime's own threads (tokio panics there).
pub fn block_on<F: Future>(future: F) -> F::Output {
    runtime().block_on(future)
}

/// Stops a blocking call: the call returns [`Error::Cancelled`] soon after
/// [`Cancel::cancel`]. Clones share one state.
#[derive(Clone, Debug, Default)]
pub struct Cancel(CancellationToken);

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    /// `future`'s result, or [`Error::Cancelled`] once cancelled (`future`
    /// is dropped then).
    pub(crate) async fn run<T>(&self, future: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            _ = self.0.cancelled() => Err(Error::Cancelled),
            result = future => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_call_returns_cancelled() {
        let cancel = Cancel::new();
        cancel.cancel();
        let result: Result<()> = block_on(cancel.run(std::future::pending()));
        assert!(matches!(result, Err(Error::Cancelled)));
    }

    #[test]
    fn a_call_that_ends_returns_its_result() {
        let cancel = Cancel::new();
        let result = block_on(cancel.run(async { Ok(7) }));
        assert_eq!(result.unwrap(), 7);
        assert!(!cancel.is_cancelled());
    }
}
