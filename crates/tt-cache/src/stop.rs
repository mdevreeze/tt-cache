use std::time::Duration;

use tokio::{
    signal::unix::{SignalKind, signal},
    time::sleep,
};
use tokio_util::sync::CancellationToken;

/// What is under way gets this long to clean up after itself.
const CLEAN_UP: Duration = Duration::from_secs(2);

/// Tells the work to stop after `seconds`, or when somebody ends this process. Work that does not listen is cut off soon after.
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
