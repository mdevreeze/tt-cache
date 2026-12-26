use std::{future::Future, time::Duration};

use tokio::{
    signal::unix::{SignalKind, signal},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

/// What is under way gets this long to clean up after itself.
const CLEAN_UP: Duration = Duration::from_secs(2);

/// For a command that is only this work. It is told to stop after `seconds`, or when somebody ends this process. Work that does not listen ends
/// with the process soon after.
pub fn stop_after(seconds: u64) -> CancellationToken {
    let stop = CancellationToken::new();
    let (told, mut ended, mut interrupted) = (stop.clone(), signal(SignalKind::terminate()).ok(), signal(SignalKind::interrupt()).ok());
    tokio::spawn(async move {
        tokio::select! {
            () = sleep(Duration::from_secs(seconds)) => {}
            Some(_) = async { ended.as_mut()?.recv().await } => {}
            Some(_) = async { interrupted.as_mut()?.recv().await } => {}
        }
        told.cancel();
        sleep(CLEAN_UP).await;
        std::process::exit(0);
    });
    stop
}

/// For work that is only a part of this process. `None` when it did not listen, or failed in a way that it should not.
pub async fn within<T, F>(seconds: u64, work: impl FnOnce(CancellationToken) -> F) -> Option<T>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let stop = CancellationToken::new();
    let _when_dropped = stop.clone().drop_guard();
    let mut task = tokio::spawn(work(stop.clone()));
    tokio::select! {
        done = &mut task => return done.ok(),
        () = sleep(Duration::from_secs(seconds)) => stop.cancel(),
    }
    let done = timeout(CLEAN_UP, &mut task).await;
    task.abort();
    done.ok()?.ok()
}
