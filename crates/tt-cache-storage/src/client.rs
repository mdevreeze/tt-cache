use std::{collections::HashMap, io, pin::Pin, sync::Mutex, time::Duration};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use reqwest::{
    Method, Response, StatusCode,
    header::{CONTENT_LENGTH, ETAG, HeaderMap},
};
use time::OffsetDateTime;
use tokio::time::timeout;
use tt_cache_model::{Digest, ObjectName};

use crate::{
    Credential, Target,
    sigv4::{self, Request},
};

/// How long the storage may take before it counts as down.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub connect: Duration,
    /// A transfer that moves fewer than `least` bytes in this time is given up, and so is a request that gets no answer.
    pub idle: Duration,
    pub least: u64,
    /// For the whole answer to a probe.
    pub probe: Duration,
    pub split: Split,
}

/// How [`Storage::download`] and [`Storage::create`] use several connections for one large object.
#[derive(Clone, Copy, Debug)]
pub struct Split {
    pub from_bytes: u64,
    pub connections: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { connect: Duration::from_secs(5), idle: Duration::from_secs(10), least: 1, probe: Duration::from_secs(5), split: Split::default() }
    }
}

impl Default for Split {
    fn default() -> Self {
        Self { from_bytes: 8 << 20, connections: 8 }
    }
}

/// The shared storage. Cheap to share behind an `Arc`; every method takes `&self`.
pub struct Storage(pub(crate) Backend);

pub(crate) enum Backend {
    Remote(Box<Remote>),
    Memory(Mutex<HashMap<String, (Bytes, Stored)>>),
}

pub(crate) struct Remote {
    pub http: reqwest::Client,
    pub target: Target,
    pub credential: Credential,
    pub limits: Limits,
}

/// What the storage knows about an object without reading it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    pub size: u64,
    /// Missing on objects that an older version wrote.
    pub digest: Option<Digest>,
}

/// An object that is being read.
pub struct Found {
    pub stored: Stored,
    pub body: Pin<Box<dyn Stream<Item = Result<Bytes, StorageError>> + Send>>,
}

/// Never holds a URL: it has the credential.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StorageError {
    #[error("storage answered {0}")]
    Status(u16),
    #[error("storage unreachable ({0})")]
    Unreachable(&'static str),
    #[error("storage gave an unusable answer ({0})")]
    Unusable(&'static str),
    #[error("cannot set up the storage client ({0})")]
    Setup(&'static str),
    #[error("the object does not match its checksum")]
    Damaged,
    #[error("the local file cannot be used ({0})")]
    File(io::ErrorKind),
    #[error("stopped before it was complete")]
    Stopped,
}

impl StorageError {
    /// True when the next request will most likely fail too, so the rest of the run does better without the storage.
    pub fn is_outage(&self) -> bool {
        match self {
            Self::Status(code) => matches!(code, 401 | 403 | 429 | 500..),
            Self::Unreachable(_) => true,
            Self::Unusable(_) | Self::Setup(_) | Self::Damaged | Self::File(_) | Self::Stopped => false,
        }
    }

    pub(crate) const TIMEOUT: Self = Self::Unreachable("timeout");

    pub(crate) fn transport(error: &reqwest::Error) -> Self {
        Self::Unreachable(if error.is_timeout() {
            "timeout"
        } else if error.is_connect() {
            "no connection"
        } else {
            "connection lost"
        })
    }
}

impl Storage {
    pub fn remote(target: Target, credential: Credential, limits: Limits) -> Result<Self, StorageError> {
        match (&target, &credential) {
            (Target::Azure { .. }, Credential::Sas(_)) | (Target::S3 { .. }, Credential::AccessKey(_)) => {}
            _ => return Err(StorageError::Setup("the credential is for another kind of storage")),
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none()) // a credential must not follow a redirect to another host
            .connect_timeout(limits.connect)
            // no `read_timeout`: during an upload it counts from the first byte sent, so it would cut off every long one
            .build()
            .map_err(|_| StorageError::Setup("TLS"))?;
        Ok(Self(Backend::Remote(Box::new(Remote { http, target, credential, limits }))))
    }

    /// Lives as long as the value: for tests.
    pub fn in_memory() -> Self {
        Self(Backend::Memory(Mutex::default()))
    }

    /// Asks for one small answer that needs a working connection and an accepted credential.
    pub async fn probe(&self) -> Result<(), StorageError> {
        let Backend::Remote(remote) = &self.0 else { return Ok(()) };
        let query: &[_] = match remote.target {
            Target::Azure { .. } => &[("restype", "container"), ("comp", "list"), ("maxresults", "1")],
            Target::S3 { .. } => &[("list-type", "2"), ("max-keys", "1")],
        };
        let request = remote.http.get(remote.url(&Method::GET, None, query, &[])).timeout(remote.limits.probe);
        let answer = request.send().await.map_err(|e| StorageError::transport(&e))?;
        expect(&answer, StatusCode::OK)
    }

    /// `None` when there is no such object.
    pub async fn head(&self, name: &ObjectName) -> Result<Option<Stored>, StorageError> {
        match &self.0 {
            Backend::Remote(remote) => Ok(remote.lookup(Method::HEAD, name).await?.map(|(stored, _)| stored)),
            Backend::Memory(objects) => Ok(lock(objects).get(name.as_str()).map(|(_, stored)| stored.clone())),
        }
    }

    /// `None` when there is no such object. The caller checks the bytes against [`Stored::digest`].
    pub async fn get(&self, name: &ObjectName) -> Result<Option<Found>, StorageError> {
        match &self.0 {
            Backend::Remote(remote) => Ok(remote.lookup(Method::GET, name).await?.map(|(stored, answer)| {
                let body = unless_idle(answer.bytes_stream().map_err(|e| StorageError::transport(&e)).boxed(), remote.limits.idle).boxed();
                Found { stored, body }
            })),
            Backend::Memory(objects) => Ok(lock(objects).get(name.as_str()).cloned().map(|(bytes, stored)| {
                let body = stream::iter([Ok(bytes)]).boxed();
                Found { stored, body }
            })),
        }
    }
}

impl Remote {
    pub async fn lookup(&self, method: Method, name: &ObjectName) -> Result<Option<(Stored, Response)>, StorageError> {
        let url = self.url(&method, Some(name), &[], &[]);
        let answer = timeout(self.limits.idle, self.http.request(method, url).send()).await.map_err(|_| StorageError::TIMEOUT)?;
        let answer = answer.map_err(|e| StorageError::transport(&e))?;
        if answer.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        expect(&answer, StatusCode::OK)?;
        // without a length nobody downstream could tell a cut transfer from a whole one
        let size = header(answer.headers(), CONTENT_LENGTH.as_str()).and_then(|v| v.parse().ok()).ok_or(StorageError::Unusable("no length"))?;
        let digest = match header(answer.headers(), &format!("{}sha256", metadata_prefix(&self.target))) {
            Some(text) => Some(Digest::parse(text).ok_or(StorageError::Unusable("bad checksum metadata"))?),
            None => None,
        };
        Ok(Some((Stored { size, digest }, answer)))
    }

    /// The address of one request, credential included: never log it.
    pub fn url(&self, method: &Method, name: Option<&ObjectName>, query: &[(&str, &str)], headers: &[(&str, &str)]) -> String {
        let key = name.map(|n| format!("/{n}")).unwrap_or_default();
        match (&self.target, &self.credential) {
            (Target::Azure { endpoint, container }, Credential::Sas(sas)) => {
                let query: String = query.iter().map(|(name, value)| format!("{name}={}&", sigv4::escape_value(value))).collect();
                format!("{endpoint}/{container}{key}?{query}{}", sas.query())
            }
            (Target::S3 { endpoint, bucket, region, .. }, Credential::AccessKey(access)) => {
                let path = format!("/{bucket}{key}");
                sigv4::presign(&Request { method: method.as_str(), endpoint, path: &path, query, headers }, access, region, OffsetDateTime::now_utc())
            }
            _ => unreachable!("Storage::remote pairs the credential with its target"),
        }
    }
}

/// Ends with an error when the next part takes longer than `limit`. The time that the reader takes between two parts does not count.
fn unless_idle<S>(body: S, limit: Duration) -> impl Stream<Item = Result<Bytes, StorageError>>
where
    S: Stream<Item = Result<Bytes, StorageError>> + Unpin,
{
    stream::try_unfold(body, move |mut body| async move {
        let part = timeout(limit, body.try_next()).await.map_err(|_| StorageError::TIMEOUT)??;
        Ok(part.map(|part| (part, body)))
    })
}

pub(crate) fn etag(answer: &Response) -> Option<&str> {
    header(answer.headers(), ETAG.as_str())
}

pub(crate) fn metadata_prefix(target: &Target) -> &'static str {
    match target {
        Target::Azure { .. } => "x-ms-meta-",
        Target::S3 { .. } => "x-amz-meta-",
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

pub(crate) fn expect(answer: &Response, wanted: StatusCode) -> Result<(), StorageError> {
    if answer.status() == wanted { Ok(()) } else { Err(StorageError::Status(answer.status().as_u16())) }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outages() {
        for (error, outage) in [
            (StorageError::Status(503), true),
            (StorageError::Status(403), true),
            (StorageError::Status(429), true),
            (StorageError::Status(400), false),
            (StorageError::Unreachable("timeout"), true),
            (StorageError::Unusable("no length"), false),
        ] {
            assert_eq!(error.is_outage(), outage, "{error}");
        }
    }

    #[test]
    fn a_credential_must_fit_its_target() {
        let sas = Credential::Sas(crate::Sas::parse("sp=r&sig=x").unwrap());
        let s3 = Target::parse("https://s3.amazonaws.com/cache", None, None).unwrap();
        assert!(matches!(Storage::remote(s3, sas, Limits::default()), Err(StorageError::Setup(_))));
    }
}
