//! What a run of the build does around Turborepo, apart from the caches: the state in `.turboturbo/`, the steps that other programs do, and the
//! summary at the end. The command `tt-cache run` puts these together with the caches.

mod folder;
mod process;
mod scripts;
pub mod summary;
mod turbo;
mod vars;

pub use folder::{Folder, json};
pub use process::{exit_code, within};
pub use scripts::Scripts;
pub use turbo::Turbo;
pub use vars::{Change, Vars};
