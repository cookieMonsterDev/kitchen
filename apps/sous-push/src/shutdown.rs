use tokio_util::sync::CancellationToken;

/// How a node stops: first it takes no new work, and later it gives up what is still open.
#[derive(Clone, Default)]
pub struct Shutdown {
    pub stop: CancellationToken,
    pub abort: CancellationToken,
}
