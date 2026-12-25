//! The layers of Docker images in the shared cache.
//!
//! BuildKit keeps a cache in a folder (`type=local`) with the layout of an OCI image: an index, which names blobs by their checksum. The
//! shared cache holds every blob once for all images, and one index per [`cache_name`]. An index is stored and restored after all of its
//! blobs, and BuildKit ignores a folder without one, so nobody ever builds from half a cache.

mod layout;
mod name;
mod restore;
mod save;

pub use layout::Unreadable;
pub use name::cache_name;
pub use restore::{NotRestored, Restored, Room, restore};
pub use save::{NotSaved, Saved, save};

/// Blobs that are moved at the same time. The storage client uses several connections for each large one.
const AT_ONCE: usize = 4;
