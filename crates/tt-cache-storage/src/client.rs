use std::{
    collections::HashMap,
    io,
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use reqwest::{
    Method, Response, StatusCode,
    header::{CONTENT_LENGTH, HeaderMap},
};
use time::OffsetDateTime;
use tokio::time::timeout;
use tokio_util::io::ReaderStream;
use tt_cache_model::{Digest, ObjectName};

use crate::{
    Credential, Target, Writer,
    sigv4::{self, Request},
};

/// After its last byte, the storage may need a while to put a large object away.
const ANSWER: Duration = Duration::from_secs(30);

/// How long the storage may take before it counts as down.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub connect: Duration,
    /// Without a single byte, during any transfer, and for an answer that has no body yet.
    pub idle: Duration,
    /// For the whole answer to a probe.
    pub probe: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self { connect: Duration::from_secs(5), idle: Duration::from_secs(10), probe: Duration::from_secs(5) }
    }
}

/// The shared storage. Cheap to share behind an `Arc`; every method takes `&self`.
pub struct Storage(Backend);

enum Backend {
    Remote { http: reqwest::Client, target: Target, credential: Credential, limits: Limits },
    Memory(Mutex<HashMap<String, (Bytes, Stored)>>),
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
    #[error("cannot read the file to upload ({0})")]
    File(io::ErrorKind),
}

impl StorageError {
    /// True when the next request will most likely fail too, so the rest of the run does better without the storage.
    pub fn is_outage(&self) -> bool {
        match self {
            Self::Status(code) => matches!(code, 401 | 403 | 429 | 500..),
            Self::Unreachable(_) => true,
            Self::Unusable(_) | Self::Setup(_) | Self::File(_) => false,
        }
    }

    const TIMEOUT: Self = Self::Unreachable("timeout");

    fn transport(error: &reqwest::Error) -> Self {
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
        Ok(Self(Backend::Remote { http, target, credential, limits }))
    }

    /// Lives as long as the value: for tests.
    pub fn in_memory() -> Self {
        Self(Backend::Memory(Mutex::default()))
    }

    /// Asks for one small answer that needs a working connection and an accepted credential.
    pub async fn probe(&self) -> Result<(), StorageError> {
        let Backend::Remote { http, target, limits, .. } = &self.0 else { return Ok(()) };
        let query: &[_] = match target {
            Target::Azure { .. } => &[("restype", "container"), ("comp", "list"), ("maxresults", "1")],
            Target::S3 { .. } => &[("list-type", "2"), ("max-keys", "1")],
        };
        let request = http.get(self.url(&Method::GET, None, query, &[])).timeout(limits.probe);
        let answer = request.send().await.map_err(|e| StorageError::transport(&e))?;
        expect(&answer, StatusCode::OK)
    }

    /// `None` when there is no such object.
    pub async fn head(&self, name: &ObjectName) -> Result<Option<Stored>, StorageError> {
        match &self.0 {
            Backend::Remote { .. } => Ok(self.lookup(Method::HEAD, name).await?.map(|(stored, _)| stored)),
            Backend::Memory(objects) => Ok(lock(objects).get(name.as_str()).map(|(_, stored)| stored.clone())),
        }
    }

    /// `None` when there is no such object. The caller checks the bytes against [`Stored::digest`].
    pub async fn get(&self, name: &ObjectName) -> Result<Option<Found>, StorageError> {
        match &self.0 {
            Backend::Remote { limits, .. } => Ok(self.lookup(Method::GET, name).await?.map(|(stored, answer)| {
                let body = unless_idle(answer.bytes_stream().map_err(|e| StorageError::transport(&e)).boxed(), limits.idle).boxed();
                Found { stored, body }
            })),
            Backend::Memory(objects) => Ok(lock(objects).get(name.as_str()).cloned().map(|(bytes, stored)| {
                let body = stream::iter([Ok(bytes)]).boxed();
                Found { stored, body }
            })),
        }
    }

    /// Uploads a file and replaces what was there: an object that failed its check is repaired by the next writer.
    pub async fn put(&self, _: &Writer, name: &ObjectName, file: &Path, stored: &Stored) -> Result<(), StorageError> {
        let Backend::Remote { http, target, limits, .. } = &self.0 else {
            let bytes = tokio::fs::read(file).await.map_err(|e| StorageError::File(e.kind()))?;
            if let Backend::Memory(objects) = &self.0 {
                lock(objects).insert(name.as_str().to_owned(), (bytes.into(), stored.clone()));
            }
            return Ok(());
        };
        let size = stored.size.to_string();
        let prefix = metadata_prefix(target);
        let (sha256_name, size_name) = (format!("{prefix}sha256"), format!("{prefix}size"));
        let mut headers = vec![(size_name.as_str(), size.as_str())];
        if let Some(digest) = &stored.digest {
            headers.push((&sha256_name, digest.as_str()));
        }
        let mut request = http.put(self.url(&Method::PUT, Some(name), &[], &headers));
        if matches!(target, Target::Azure { .. }) {
            request = request.header("x-ms-blob-type", "BlockBlob");
        }
        for (name, value) in &headers {
            request = request.header(*name, *value);
        }
        let file = tokio::fs::File::open(file).await.map_err(|e| StorageError::File(e.kind()))?;
        let moved = Arc::new(AtomicU64::new(0));
        let count = moved.clone();
        let body = ReaderStream::with_capacity(file, 256 << 10).inspect_ok(move |part| _ = count.fetch_add(part.len() as u64, Relaxed));
        let request = request.header(CONTENT_LENGTH, &size).body(reqwest::Body::wrap_stream(body));
        let answer = unless_stalled(request.send(), &moved, stored.size, limits.idle).await?;
        if answer.status().is_success() { Ok(()) } else { Err(StorageError::Status(answer.status().as_u16())) }
    }

    async fn lookup(&self, method: Method, name: &ObjectName) -> Result<Option<(Stored, Response)>, StorageError> {
        let Backend::Remote { http, target, limits, .. } = &self.0 else { return Ok(None) };
        let url = self.url(&method, Some(name), &[], &[]);
        let answer = timeout(limits.idle, http.request(method, url).send()).await.map_err(|_| StorageError::TIMEOUT)?;
        let answer = answer.map_err(|e| StorageError::transport(&e))?;
        if answer.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        expect(&answer, StatusCode::OK)?;
        // without a length nobody downstream could tell a cut transfer from a whole one
        let size = header(answer.headers(), CONTENT_LENGTH.as_str()).and_then(|v| v.parse().ok()).ok_or(StorageError::Unusable("no length"))?;
        let digest = match header(answer.headers(), &format!("{}sha256", metadata_prefix(target))) {
            Some(text) => Some(Digest::parse(text).ok_or(StorageError::Unusable("bad checksum metadata"))?),
            None => None,
        };
        Ok(Some((Stored { size, digest }, answer)))
    }

    /// The address of one request, credential included: never log it.
    fn url(&self, method: &Method, name: Option<&ObjectName>, query: &[(&str, &str)], headers: &[(&str, &str)]) -> String {
        let Backend::Remote { target, credential, .. } = &self.0 else { return String::new() };
        let key = name.map(|n| format!("/{n}")).unwrap_or_default();
        match (target, credential) {
            (Target::Azure { endpoint, container }, Credential::Sas(sas)) => {
                let query: String = query.iter().map(|(name, value)| format!("{name}={value}&")).collect();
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

/// Waits for an upload for as long as `moved` keeps growing. Once it has reached `total`, only the answer is missing.
async fn unless_stalled(
    upload: impl Future<Output = reqwest::Result<Response>>,
    moved: &AtomicU64,
    total: u64,
    idle: Duration,
) -> Result<Response, StorageError> {
    let mut upload = std::pin::pin!(upload);
    let mut before = 0;
    loop {
        if let Ok(answer) = timeout(if before == total { ANSWER.max(idle) } else { idle }, &mut upload).await {
            return answer.map_err(|e| StorageError::transport(&e));
        }
        let now = moved.load(Relaxed);
        if now == before {
            return Err(StorageError::TIMEOUT);
        }
        before = now;
    }
}

fn metadata_prefix(target: &Target) -> &'static str {
    match target {
        Target::Azure { .. } => "x-ms-meta-",
        Target::S3 { .. } => "x-amz-meta-",
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

fn expect(answer: &Response, wanted: StatusCode) -> Result<(), StorageError> {
    if answer.status() == wanted { Ok(()) } else { Err(StorageError::Status(answer.status().as_u16())) }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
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
