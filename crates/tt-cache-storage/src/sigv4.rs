//! AWS Signature Version 4: [`presign`] makes one URL for one method on one object, that dies after [`EXPIRES`] seconds.
//!
//! Cloudflare R2 documents presigned URLs for GET, HEAD, PUT and DELETE only, so a POST has its signature in headers: [`sign_headers`].

use hmac::{Hmac, KeyInit, Mac};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use sha2::{Digest as _, Sha256};
use time::{OffsetDateTime, macros::format_description};

use crate::AccessKey;

const EXPIRES: u32 = 900;
const ALGORITHM: &str = "AWS4-HMAC-SHA256";
const PAYLOAD: &str = "UNSIGNED-PAYLOAD";
const VALUE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
const PATH: &AsciiSet = &VALUE.remove(b'/');

pub(crate) struct Request<'a> {
    pub method: &'a str,
    /// `scheme://host[:port]`
    pub endpoint: &'a str,
    /// Unescaped, with the bucket: `/bucket/key`
    pub path: &'a str,
    pub query: &'a [(&'a str, &'a str)],
    /// Every `x-amz-*` header that the request will carry, in lowercase: S3 refuses one that is not signed.
    pub headers: &'a [(&'a str, &'a str)],
}

/// The URL, signature included.
pub(crate) fn presign(request: &Request<'_>, key: &AccessKey, region: &str, now: OffsetDateTime) -> String {
    let scope = Scope::new(region, now);
    let headers = with_host(request);
    let names = names(&headers);
    let (credential, expires) = (format!("{}/{}", key.id.expose(), scope.text), EXPIRES.to_string());
    let mut query = request.query.to_vec();
    query.extend([
        ("X-Amz-Algorithm", ALGORITHM),
        ("X-Amz-Credential", &credential),
        ("X-Amz-Date", &scope.stamp),
        ("X-Amz-Expires", &expires),
        ("X-Amz-SignedHeaders", &names),
    ]);
    if let Some(token) = &key.session_token {
        query.push(("X-Amz-Security-Token", token.expose()));
    }
    let (path, query) = (escape(request.path, PATH), canonical_query(&query));
    let signature = scope.signature(key, &format!("{}\n{path}\n{query}\n{}", request.method, canonical_headers(&headers, &names)));
    format!("{}{path}?{query}&X-Amz-Signature={signature}", request.endpoint)
}

/// The URL without a signature, and the headers that carry it: the request needs them next to its own.
pub(crate) fn sign_headers(request: &Request<'_>, key: &AccessKey, region: &str, now: OffsetDateTime) -> (String, Vec<(&'static str, String)>) {
    let scope = Scope::new(region, now);
    let mut added = vec![("x-amz-content-sha256", PAYLOAD.to_owned()), ("x-amz-date", scope.stamp.clone())];
    if let Some(token) = &key.session_token {
        added.push(("x-amz-security-token", token.expose().to_owned()));
    }
    let mut headers = with_host(request);
    headers.extend(added.iter().cloned());
    headers.sort();
    let names = names(&headers);
    let (path, query) = (escape(request.path, PATH), canonical_query(request.query));
    let signature = scope.signature(key, &format!("{}\n{path}\n{query}\n{}", request.method, canonical_headers(&headers, &names)));
    let credential = format!("{}/{}", key.id.expose(), scope.text);
    added.push(("authorization", format!("{ALGORITHM} Credential={credential},SignedHeaders={names},Signature={signature}")));
    (format!("{}{path}?{query}", request.endpoint), added)
}

/// The day and region that a signature is good for.
struct Scope<'a> {
    stamp: String,
    region: &'a str,
    text: String,
}

impl<'a> Scope<'a> {
    fn new(region: &'a str, now: OffsetDateTime) -> Self {
        let now = now.to_offset(time::UtcOffset::UTC);
        let stamp = now.format(format_description!("[year][month][day]T[hour][minute][second]Z")).expect("a valid format");
        let text = format!("{}/{region}/s3/aws4_request", &stamp[..8]);
        Self { stamp, region, text }
    }

    fn signature(&self, key: &AccessKey, canonical: &str) -> String {
        let to_sign = format!("{ALGORITHM}\n{}\n{}\n{}", self.stamp, self.text, hex(&Sha256::digest(canonical.as_bytes())));
        let mut signing_key = format!("AWS4{}", key.secret.expose()).into_bytes();
        for part in [&self.stamp[..8], self.region, "s3", "aws4_request", &to_sign] {
            signing_key = hmac(&signing_key, part);
        }
        hex(&signing_key)
    }
}

fn with_host<'a>(request: &Request<'a>) -> Vec<(&'a str, String)> {
    let mut headers = vec![("host", host(request.endpoint))];
    headers.extend(request.headers.iter().map(|(name, value)| (*name, (*value).to_owned())));
    headers.sort();
    headers
}

fn names(headers: &[(&str, String)]) -> String {
    headers.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(";")
}

fn canonical_headers(headers: &[(&str, String)], names: &str) -> String {
    let lines: String = headers.iter().map(|(name, value)| format!("{name}:{value}\n")).collect();
    format!("{lines}\n{names}\n{PAYLOAD}")
}

fn canonical_query(query: &[(&str, &str)]) -> String {
    let mut query: Vec<_> = query.iter().map(|(name, value)| (escape(name, VALUE), escape(value, VALUE))).collect();
    query.sort();
    query.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("&")
}

/// What an HTTP client sends as `Host`: without the scheme's own port.
fn host(endpoint: &str) -> String {
    let (scheme, host) = endpoint.split_once("://").unwrap_or(("", endpoint));
    let default_port = if scheme == "https" { ":443" } else { ":80" };
    host.strip_suffix(default_port).unwrap_or(host).to_lowercase()
}

/// One value in a query string.
pub(crate) fn escape_value(text: &str) -> String {
    escape(text, VALUE)
}

fn escape(text: &str, keep: &'static AsciiSet) -> String {
    utf8_percent_encode(text, keep).to_string()
}

fn hmac(key: &[u8], text: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(text.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values: tt-cache/s3sign.py for the same requests at the same second.
    #[test]
    fn signs_like_the_script_it_replaces() {
        let now = OffsetDateTime::from_unix_timestamp(1_798_053_275).unwrap();
        let plain = "AWS_ACCESS_KEY_ID=AKIA\nAWS_SECRET_ACCESS_KEY=s+/k\n";
        let (key, session) = (AccessKey::parse(plain).unwrap(), AccessKey::parse(&format!("{plain}AWS_SESSION_TOKEN=tok/en+==")).unwrap());
        let object = "/cache/turbo/ab";
        let get = Request { method: "GET", endpoint: "https://s3.eu-west-1.amazonaws.com", path: object, query: &[], headers: &[] };
        let headers = [("x-amz-meta-size", "12"), ("x-amz-meta-sha256", "ff")];
        let put = Request { method: "PUT", endpoint: "http://127.0.0.1:9000", path: object, query: &[], headers: &headers };
        let list = Request { method: "GET", endpoint: "https://h:443", path: "/cache", query: &[("list-type", "2"), ("max-keys", "1")], headers: &[] };
        for (request, key, signature) in [
            (get, &session, "8287da4d8cdd357a8f286994c08ca445a2ebf942647a62580968bf005c199ffa"),
            (put, &key, "1cf0214b52cb7ca049c94f8860c3e1433cef68fc01859671c9cf5439476f08d0"),
            (list, &key, "2dae0f0e98057897bfa4983552c0fc3f9da69a1f5f16ac3aa5fe9548d6ba14c5"),
        ] {
            let url = presign(&request, key, "eu-west-1", now);
            assert_eq!(url.rsplit_once("&X-Amz-Signature=").unwrap().1, signature, "{url}");
        }
        let headers = [("x-amz-meta-size", "12")];
        let post = Request { method: "POST", endpoint: "http://127.0.0.1:9000", path: "/cache/pnpm/ab", query: &[("uploads", "")], headers: &headers };
        let (url, added) = sign_headers(&post, &session, "eu-west-1", now);
        assert_eq!(url, "http://127.0.0.1:9000/cache/pnpm/ab?uploads=");
        let signature = "Signature=7d4415236a54183c3c77b0c52413e55b29f41f892427f798fbd2d028844a0378";
        assert!(added.last().is_some_and(|(name, value)| *name == "authorization" && value.ends_with(signature)), "{added:?}");
    }
}
