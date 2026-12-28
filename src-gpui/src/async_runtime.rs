//! Background work never blocks the GPUI foreground executor.
use std::{future::Future, sync::LazyLock};
static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all().thread_name("argus-worker");
    #[cfg(windows)]
    builder.on_thread_start(argus_core::privilege::lower_current_thread_priority);
    builder.build().expect("background runtime")
});
pub fn spawn<F: Future + Send + 'static>(task: F) -> tokio::task::JoinHandle<F::Output>
where
    F::Output: Send + 'static,
{
    RUNTIME.spawn(task)
}
#[cfg(any(windows, test))]
pub fn block_on<F: Future>(task: F) -> F::Output {
    RUNTIME.block_on(task)
}
