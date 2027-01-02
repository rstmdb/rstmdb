//! Running blocking work from async code without starving the runtime.

/// Runs `f`, which may block for a long time (waiting for the compaction
/// gate, a compaction pass, fsyncs), from code running on a tokio worker.
///
/// On a multi-thread runtime the worker first hands its other tasks to a
/// fresh worker (`block_in_place`), so requests on other connections keep
/// being served however many callers block at once. Elsewhere (a
/// current-thread runtime, as in unit tests, or no runtime) `f` simply runs.
pub(crate) fn off_runtime<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}
