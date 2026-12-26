use std::io;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why a task, or a step around it, does not go on.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// It is not safe to go on, and to build again would not help.
    #[error("{0}")]
    Fatal(String),
    /// These outputs must never be stored. The task runs again without the cache.
    #[error("{0}")]
    Refused(String),
    /// A cached artifact that cannot be used. It has to be built again.
    #[error("{0}")]
    Invalid(String),
    /// Somebody ended this process with this signal.
    #[error("ended by signal {0}")]
    Stopped(i32),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Fatal(error.to_string())
    }
}

impl From<rustix::io::Errno> for Error {
    fn from(error: rustix::io::Errno) -> Self {
        io::Error::from(error).into()
    }
}

/// `return Err(...)` with a text in the form of `format!`.
macro_rules! stop {
    ($kind:ident, $($text:tt)*) => {
        return Err($crate::error::Error::$kind(format!($($text)*)))
    };
}
pub(crate) use stop;
