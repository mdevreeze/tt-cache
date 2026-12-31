//! The tools that mise compiles, each an entry of its own in the shared cache. Those that it only downloads are left to mise.
//!
//! mise says which tools a folder needs and where they go ([`Tool`]). [`Machine::identify`] names what is in such a folder by its entry in
//! `mise.lock`, or says why nobody can know that before the install. Then the tool is left to mise.

mod backend;
mod identity;
mod lock;
mod tool;

pub use identity::{Identity, Machine, RECORD};
pub use tool::Tool;
