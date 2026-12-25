use std::{
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::{
    Body, Method, RequestBuilder, Response, StatusCode,
    header::{CONTENT_LENGTH, CONTENT_TYPE, IF_NONE_MATCH},
};
use time::OffsetDateTime;
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    time::timeout,
};
use tokio_util::{io::ReaderStream, sync::CancellationToken};
use tt_cache_model::ObjectName;

use crate::{
    Credential, Limits, Storage, StorageError, Stored, Target, Writer,
    client::{Backend, Remote, etag, lock, metadata_prefix},
    sigv4::{self, Request},
};

/// After its last byte, the storage may need a while to put a large object away.
const ANSWER: Duration = Duration::from_secs(30);
/// S3 wants at least 5 MiB in every part but the last, R2 parts of one size.
const PART: u64 = 8 << 20;
const MAX_PARTS: u64 = 49;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Created {
    New,
    /// Another writer was first. Its object stays.
    AlreadyThere,
}

/// A piece of a local file.
#[derive(Clone, Copy)]
struct Piece<'a> {
    file: &'a Path,
    start: u64,
    size: u64,
}

impl Storage {
    /// Uploads a file and replaces what was there: an object that failed its check is repaired by the next writer.
    pub async fn put(&self, _: &Writer, name: &ObjectName, file: &Path, stored: &Stored) -> Result<(), StorageError> {
        match &self.0 {
            Backend::Remote(remote) => success(&remote.put_whole(name, file, stored, false).await?),
            Backend::Memory(objects) => {
                let bytes = tokio::fs::read(file).await.map_err(file_error)?;
                lock(objects).insert(name.as_str().to_owned(), (bytes.into(), stored.clone()));
                Ok(())
            }
        }
    }

    /// Uploads a file unless there is an object with this name. Nobody sees the object before it is whole. Large files go in parts; those of
    /// an upload that fails are removed.
    pub async fn create(&self, _: &Writer, name: &ObjectName, file: &Path, stored: &Stored, stop: &CancellationToken) -> Result<Created, StorageError> {
        match &self.0 {
            Backend::Remote(remote) => remote.create(name, file, stored, stop).await,
            Backend::Memory(objects) => {
                let bytes = tokio::fs::read(file).await.map_err(file_error)?;
                let mut objects = lock(objects);
                if objects.contains_key(name.as_str()) {
                    return Ok(Created::AlreadyThere);
                }
                objects.insert(name.as_str().to_owned(), (bytes.into(), stored.clone()));
                Ok(Created::New)
            }
        }
    }
}

impl Remote {
    async fn create(&self, name: &ObjectName, file: &Path, stored: &Stored, stop: &CancellationToken) -> Result<Created, StorageError> {
        let large = stored.size >= self.limits.split.from_bytes;
        let whole = async { created(&self.put_whole(name, file, stored, true).await?) };
        let result = match self.target {
            Target::S3 { .. } if large => return self.create_multipart(name, file, stored, stop).await,
            Target::Azure { .. } if large => stop.run_until_cancelled(self.create_from_blocks(name, file, stored)).await,
            _ => stop.run_until_cancelled(whole).await,
        };
        result.unwrap_or(Err(StorageError::Stopped))
    }

    async fn put_whole(&self, name: &ObjectName, file: &Path, stored: &Stored, only_new: bool) -> Result<Response, StorageError> {
        let metadata = metadata(&self.target, stored);
        let signed: Vec<_> = metadata.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        let mut request = with_headers(self.http.put(self.url(&Method::PUT, Some(name), &[], &signed)), &metadata);
        if matches!(self.target, Target::Azure { .. }) {
            request = request.header("x-ms-blob-type", "BlockBlob");
        }
        if only_new {
            request = request.header(IF_NONE_MATCH, "*");
        }
        self.send(request, Piece { file, start: 0, size: stored.size }).await
    }

    /// Azure: blocks, and a list that turns them into an object. The names of the blocks are unique to this upload, so writers of the same
    /// object cannot mix theirs. Azure forgets blocks that no list names.
    async fn create_from_blocks(&self, name: &ObjectName, file: &Path, stored: &Stored) -> Result<Created, StorageError> {
        let upload = uuid::Uuid::new_v4();
        let blocks: Vec<_> = pieces(file, stored.size).enumerate().map(|(i, piece)| (base64(format!("{upload}-{i:06}").as_bytes()), piece)).collect();
        stream::iter(&blocks)
            .map(async |(id, piece)| {
                let url = self.url(&Method::PUT, Some(name), &[("comp", "block"), ("blockid", id)], &[]);
                success(&self.send(self.http.put(url).header(VERSION.0, VERSION.1), *piece).await?)
            })
            .buffer_unordered(self.limits.split.connections.max(1))
            .try_collect::<()>()
            .await?;
        let ids: String = blocks.iter().map(|(id, _)| format!("<Uncommitted>{id}</Uncommitted>")).collect();
        let request = self.http.put(self.url(&Method::PUT, Some(name), &[("comp", "blocklist")], &[]));
        let request = with_headers(request, &metadata(&self.target, stored)).header(VERSION.0, VERSION.1).header(IF_NONE_MATCH, "*");
        let list = format!("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>{ids}</BlockList>");
        created(&answer(request.header(CONTENT_TYPE, "application/xml").body(list)).await?)
    }

    /// S3: parts of an upload that has a name of its own. S3 keeps, and bills, the parts of an upload that nobody ends.
    async fn create_multipart(&self, name: &ObjectName, file: &Path, stored: &Stored, stop: &CancellationToken) -> Result<Created, StorageError> {
        let id = stop.run_until_cancelled(self.start_multipart(name, stored)).await.unwrap_or(Err(StorageError::Stopped))?;
        let result = stop.run_until_cancelled(self.send_multipart(name, file, stored, &id)).await.unwrap_or(Err(StorageError::Stopped));
        if result != Ok(Created::New) {
            let request = self.http.delete(self.url(&Method::DELETE, Some(name), &[("uploadId", &id)], &[]));
            let _ = timeout(Duration::from_secs(2), request.send()).await;
        }
        result
    }

    async fn start_multipart(&self, name: &ObjectName, stored: &Stored) -> Result<String, StorageError> {
        let answer = answer(self.post(name, &[("uploads", "")], &metadata(&self.target, stored))?.body("")).await?;
        success(&answer)?;
        let text = answer.text().await.map_err(|e| StorageError::transport(&e))?;
        element(&text, "UploadId").filter(|id| !id.is_empty()).map(str::to_owned).ok_or(StorageError::Unusable("no upload id"))
    }

    async fn send_multipart(&self, name: &ObjectName, file: &Path, stored: &Stored, id: &str) -> Result<Created, StorageError> {
        let mut parts: Vec<(usize, String)> = stream::iter(pieces(file, stored.size).enumerate())
            .map(async |(i, piece)| {
                let number = (i + 1).to_string();
                let url = self.url(&Method::PUT, Some(name), &[("partNumber", &number), ("uploadId", id)], &[]);
                let answer = self.send(self.http.put(url), piece).await?;
                success(&answer)?;
                Ok((i + 1, etag(&answer).ok_or(StorageError::Unusable("no ETag"))?.to_owned()))
            })
            .buffer_unordered(self.limits.split.connections.max(1))
            .try_collect()
            .await?;
        parts.sort();
        let parts: String = parts.iter().map(|(number, etag)| format!("<Part><PartNumber>{number}</PartNumber><ETag>{etag}</ETag></Part>")).collect();
        let list = format!("<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{parts}</CompleteMultipartUpload>");
        let request = self.post(name, &[("uploadId", id)], &[])?.header(IF_NONE_MATCH, "*").header(CONTENT_TYPE, "application/xml");
        let answer = answer(request.body(list)).await?;
        if created(&answer)? == Created::AlreadyThere {
            return Ok(Created::AlreadyThere);
        }
        // S3 may answer 200 first and report the failure in the body
        let text = answer.text().await.map_err(|e| StorageError::transport(&e))?;
        if text.contains("<CompleteMultipartUploadResult") {
            return Ok(Created::New);
        }
        match element(&text, "Code") {
            Some("PreconditionFailed" | "ConditionalRequestConflict") => Ok(Created::AlreadyThere),
            _ => Err(StorageError::Status(500)),
        }
    }

    /// An S3 request that is signed in its headers.
    fn post(&self, name: &ObjectName, query: &[(&str, &str)], metadata: &[(String, String)]) -> Result<RequestBuilder, StorageError> {
        let (Target::S3 { endpoint, bucket, region, .. }, Credential::AccessKey(key)) = (&self.target, &self.credential) else {
            return Err(StorageError::Setup("not S3"));
        };
        let headers: Vec<_> = metadata.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        let path = format!("/{bucket}/{name}");
        let request = Request { method: "POST", endpoint, path: &path, query, headers: &headers };
        let (url, signature) = sigv4::sign_headers(&request, key, region, OffsetDateTime::now_utc());
        let request = with_headers(self.http.post(url), metadata);
        Ok(signature.into_iter().fold(request, |request, (name, value)| request.header(name, value)))
    }

    async fn send(&self, request: RequestBuilder, piece: Piece<'_>) -> Result<Response, StorageError> {
        let mut file = tokio::fs::File::open(piece.file).await.map_err(file_error)?;
        file.seek(io::SeekFrom::Start(piece.start)).await.map_err(file_error)?;
        let moved = Arc::new(AtomicU64::new(0));
        let count = moved.clone();
        let body = ReaderStream::with_capacity(file.take(piece.size), 256 << 10)
            .inspect_ok(move |part| _ = count.fetch_add(part.len() as u64, Relaxed));
        let request = request.header(CONTENT_LENGTH, piece.size).body(Body::wrap_stream(body));
        unless_stalled(&self.limits, &moved, piece.size, async { request.send().await.map_err(|e| StorageError::transport(&e)) }).await
    }
}

/// Runs `transfer` for as long as `moved` keeps growing. Once it has reached `total`, only the answer is missing.
pub(crate) async fn unless_stalled<T>(
    limits: &Limits,
    moved: &AtomicU64,
    total: u64,
    transfer: impl Future<Output = Result<T, StorageError>>,
) -> Result<T, StorageError> {
    let mut transfer = std::pin::pin!(transfer);
    let mut before = 0;
    loop {
        let patience = if before == total { ANSWER.max(limits.idle) } else { limits.idle };
        if let Ok(result) = timeout(patience, &mut transfer).await {
            return result;
        }
        let now = moved.load(Relaxed);
        if now - before < limits.least.max(1) && (now < total || before == total) {
            return Err(StorageError::TIMEOUT);
        }
        before = now;
    }
}

const VERSION: (&str, &str) = ("x-ms-version", "2023-11-03");

async fn answer(request: RequestBuilder) -> Result<Response, StorageError> {
    let answer = timeout(ANSWER, request.send()).await.map_err(|_| StorageError::TIMEOUT)?;
    answer.map_err(|e| StorageError::transport(&e))
}

fn success(answer: &Response) -> Result<(), StorageError> {
    if answer.status().is_success() { Ok(()) } else { Err(StorageError::Status(answer.status().as_u16())) }
}

/// The answer to a request that must not replace anything.
fn created(answer: &Response) -> Result<Created, StorageError> {
    match answer.status() {
        StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED => Ok(Created::AlreadyThere),
        _ => success(answer).map(|()| Created::New),
    }
}

fn metadata(target: &Target, stored: &Stored) -> Vec<(String, String)> {
    let prefix = metadata_prefix(target);
    let digest = stored.digest.iter().map(|digest| (format!("{prefix}sha256"), digest.to_string()));
    digest.chain([(format!("{prefix}size"), stored.size.to_string())]).collect()
}

fn with_headers(request: RequestBuilder, headers: &[(String, String)]) -> RequestBuilder {
    headers.iter().fold(request, |request, (name, value)| request.header(name, value))
}

fn pieces(file: &Path, size: u64) -> impl Iterator<Item = Piece<'_>> {
    let step = size.div_ceil(MAX_PARTS).max(PART);
    (0..size.div_ceil(step)).map(move |i| Piece { file, start: i * step, size: step.min(size - i * step) })
}

/// The text of the first `<name>` in an answer of S3. Not for text that may contain markup.
fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    Some(rest.split_once("</")?.0)
}

pub(crate) fn file_error(error: io::Error) -> StorageError {
    StorageError::File(error.kind())
}

fn base64(bytes: &[u8]) -> String {
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
}
