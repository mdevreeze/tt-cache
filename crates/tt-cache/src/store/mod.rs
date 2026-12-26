//! `tt-cache store`: restores and saves the package stores of pnpm, uv and NuGet.
//!
//! `restore` prints the export that makes the package manager use the restored store, also when nothing was found: the job then fills that
//! new store, and `save` may upload it. `save` needs that export in its own environment.

mod bench;
mod job_store;

use std::{path::Path, time::Duration};

use futures_util::future::join_all;
use tokio_util::sync::CancellationToken;
use tt_cache_model::PackageTool;
use tt_cache_run::Change;

use crate::{env::Env, shell, stop::stop_after};
use job_store::{JobStore, Log};

/// For all restores together. A run that waits longer than this is better off without them.
const MAX_RESTORE: u64 = 30;

/// False when the command line is wrong.
pub async fn run(action: &str, args: &[String]) -> bool {
    let env = Env::read();
    match (action, args) {
        ("restore-all" | "save-all", [repository, manifest, logs]) => {
            let Ok(()) = std::env::set_current_dir(repository) else {
                return true;
            };
            if action == "restore-all" {
                if let Some(budget) = budget_for_all(&env) {
                    shell::print(&restore_all(&env, manifest.as_ref(), logs.as_ref(), &stop_after(budget)).await);
                }
            } else {
                let stores = planned(&env, manifest.as_ref(), logs.as_ref());
                let budget = env.number("TT_CACHE_BACKGROUND_SAVE_BUDGET", 30).min(save_budget(&env));
                let stop = stop_after(budget);
                join_all(stores.iter().map(|store| store.save(&stop))).await;
            }
            true
        }
        ("restore" | "save" | "bench", [tool, lockfiles @ ..]) if !lockfiles.is_empty() => {
            let Ok(tool) = tool.parse::<PackageTool>() else {
                return false;
            };
            let store = JobStore { env: &env, tool, lockfiles: lockfiles.iter().map(Into::into).collect(), log: Log::to_stderr(tool) };
            match action {
                "restore" => {
                    if let Some(changes) = store.restore(&stop_after(restore_budget(&env))).await {
                        shell::print(&changes);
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

/// The seconds for the restores of a whole run. `None` when the settings want no restores.
pub fn budget_for_all(env: &Env) -> Option<u64> {
    Some(env.number("TT_CACHE_STORE_RESTORE_BUDGET", MAX_RESTORE).min(MAX_RESTORE).min(restore_budget(env))).filter(|budget| *budget > 0)
}

/// Restores every store that the generated manifest has lockfiles for, all at the same time. The current folder is the repository.
pub async fn restore_all(env: &Env, manifest: &Path, logs: &Path, stop: &CancellationToken) -> Vec<Change> {
    let stores = planned(env, manifest, logs);
    join_all(stores.iter().map(|store| store.restore(stop))).await.into_iter().flatten().flatten().collect()
}

fn restore_budget(env: &Env) -> u64 {
    env.number("TT_CACHE_RESTORE_BUDGET", 30)
}

fn save_budget(env: &Env) -> u64 {
    env.number("TT_CACHE_SAVE_BUDGET", 120)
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
