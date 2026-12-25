//! Azure Blob and S3 behind one interface. The only crate that talks to the shared storage.
//!
//! Reading needs a [`Credential`]. Writing also needs a [`Writer`], which only [`Writer::for_trusted_ci`] can make: a program that was not
//! started by a trusted CI run cannot be written to upload, whatever its key allows.

mod client;
mod credential;
mod download;
mod sigv4;
mod target;
mod upload;
mod writer;

pub use client::{Found, Limits, Split, Storage, StorageError, Stored};
pub use credential::{AccessKey, Credential, Sas};
pub use target::{InvalidTarget, S3Kind, Target};
pub use upload::Created;
pub use writer::{CiRun, NotAWriter, Writer};
