//! Runs one task of the build so that its outputs can be stored.
//!
//! A cache is only as good as what goes in. A task must build from what its key covers, so it starts without the outputs of last time, and with checked
//! outputs of the tasks that it needs. What it stores is exactly what it declares, without secrets. And a file that tt-cache did not create is never
//! replaced or removed.
//!
//! - [`run_task`] is what Turborepo calls for a task: `task.rs` has the order of the steps.
//! - [`check_report`] checks the stored outputs after a run.
//! - [`hold`] keeps other runs out of the checkout.

mod archive;
mod artifact;
mod cargo;
mod changed;
mod check;
mod checkout;
mod digests;
mod dir;
mod docs;
mod entry;
mod error;
mod git;
mod glob;
pub mod hash;
mod hold;
mod inplace;
pub mod inputs;
mod leaks;
mod ledger;
mod lockfiles;
mod opened;
mod outputs;
pub mod parallel;
mod place;
pub mod policy;
mod processes;
mod redact;
mod signals;
mod steps;
mod task;
mod undeclared;

pub use archive::Limits;
pub use cargo::take_programs;
pub use changed::{CHANGED, note_sources};
pub use check::check_report;
pub use checkout::{Checkout, Settings, Task};
pub use docs::include;
pub use entry::is_clean_entry;
pub use error::{Error, Result};
pub use glob::Glob;
pub use hold::{LOCKED, run as hold};
pub use inplace::{after_install, before_install};
pub use lockfiles::{check as check_lockfiles, save as save_lockfiles};
pub use opened::{WATCH, find_missed};
pub use task::run as run_task;

const FOLDER: &str = ".turboturbo";

/// Changes with every change of this crate or the secret policy. It is a part of every key: what is stored depends on this code.
pub const VERSION: &str = env!("TT_CACHE_SOURCES");

fn log(text: &str) {
    eprintln!("tt-stage: {text}");
}
