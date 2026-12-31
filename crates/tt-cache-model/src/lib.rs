//! The types every other crate shares. No IO, no environment, no clock.
//!
//! A value of one of these types has been checked: code that takes an [`ObjectName`] does not have to wonder whether it escapes its prefix.

mod digest;
mod name;
mod package;
mod secret;
mod writes;

pub use digest::Digest;
pub use name::{InvalidName, LayersName, ObjectName, TurboHash};
pub use package::{PackageTool, StoreKey};
pub use secret::Secret;
pub use writes::WritesFrom;
