//! The package stores of pnpm, uv and NuGet in the shared cache.
//!
//! A store is named after what decides its content ([`Manifest`]), restored into a new folder of this job ([`restore`]) and uploaded only from
//! such a folder ([`StoreDir::of_caller`], [`save`]). So what everybody downloads was made from the lockfiles alone.

mod manifest;
mod origin;
mod pack;
mod private;
mod restore;
mod save;
mod toolchain;
mod unpack;

pub use manifest::{Manifest, Private};
pub use origin::{NotOurs, StoreDir, exported_as};
pub use pack::Whole;
pub use restore::{NotRestored, Restored, restore};
pub use save::{NotSaved, Packed, Saved, has_inside, pack, pack_whole, save};
pub use toolchain::Toolchain;
pub use unpack::UnpackError;
