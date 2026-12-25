//! `tt-cache store`: restores and saves the package stores of pnpm, uv and NuGet.
//!
//! `restore` prints the export that makes the package manager use the restored store, also when nothing was found: the job then fills that
//! new store, and `save` may upload it. `save` needs that export in its own environment.

mod bench;
mod job_store;

use std::{path::Path, time::Duration};

use futures_util::future::join_all;
use tokio::{
    signal::unix::{SignalKind, signal},
    time::sleep,
};
use tokio_util::sync::CancellationToken;
use tt_cache_model::PackageTool;

use crate::env::Env;
use job_store::{JobStore, Log};

/// For all restores together. A run that waits longer than this is better off without them.
const MAX_RESTORE: u64 = 30;
/// What is under way gets this long to clean up after itself.
const CLEAN_UP: Duration = Duration::from_secs(2);

/// False when the command line is wrong.
pub async fn run(action: &str, args: &[String]) -> bool {
    let env = Env::read();
    match (action, args) {
        ("restore-all" | "save-all", [repository, manifest, logs]) => {
            let Ok(()) = std::env::set_current_dir(repository) else { return true };
            let stores = planned(&env, manifest.as_ref(), logs.as_ref());
            if action == "restore-all" {
                // 0 is "no restores", not "no limit"
                let budget = env.number("TT_CACHE_STORE_RESTORE_BUDGET", MAX_RESTORE).min(MAX_RESTORE).min(restore_budget(&env));
                if budget > 0 {
                    let stop = stop_after(budget);
                    let exports = join_all(stores.iter().map(|store| store.restore(&stop))).await;
                    exports.into_iter().flatten().for_each(|export| println!("{export}"));
                }
            } else {
                let budget = env.number("TT_CACHE_BACKGROUND_SAVE_BUDGET", 30).min(save_budget(&env));
                let stop = stop_after(budget);
                join_all(stores.iter().map(|store| store.save(&stop))).await;
            }
            true
        }
        ("restore" | "save" | "bench", [tool, lockfiles @ ..]) if !lockfiles.is_empty() => {
            let Ok(tool) = tool.parse::<PackageTool>() else { return false };
            let store = JobStore { env: &env, tool, lockfiles: lockfiles.iter().map(Into::into).collect(), log: Log::to_stderr(tool) };
            match action {
                "restore" => {
                    if let Some(export) = store.restore(&stop_after(restore_budget(&env))).await {
                        println!("{export}");
                    }
                }
                "save" => store.save(&stop_after(save_budget(&env))).await,
                _ => bench::run(&store, Duration::from_secs(restore_budget(&env))).await,
            }
            true
        }
        _ => false,
    }
}

fn restore_budget(env: &Env) -> u64 {
    env.number("TT_CACHE_RESTORE_BUDGET", 30)
}

fn save_budget(env: &Env) -> u64 {
    env.number("TT_CACHE_SAVE_BUDGET", 120)
}

/// Tells the work to stop after `seconds`, or when somebody ends this process. Work that does not listen is cut off soon after.
fn stop_after(seconds: u64) -> CancellationToken {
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

/// The stores that the generated manifest has lockfiles for. Each has a log of its own.
fn planned<'a>(env: &'a Env, manifest: &Path, logs: &Path) -> Vec<JobStore<'a>> {
    let text = std::fs::read_to_string(manifest).unwrap_or_default();
    let manifest: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let stores = PackageTool::ALL.into_iter().filter_map(|tool| {
        let lockfiles: Vec<_> = manifest["locks"][tool.name()].as_array()?.iter().filter_map(|path| Some(path.as_str()?.into())).collect();
        let log = || Log::to_file(tool, &logs.join(format!("store-{tool}.log")));
        (!lockfiles.is_empty()).then(|| JobStore { env, tool, lockfiles, log: log() })
    });
    stores.collect()
}
