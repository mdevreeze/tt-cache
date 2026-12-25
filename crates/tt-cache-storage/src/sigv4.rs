//! AWS Signature Version 4 in the query string: one URL for one method on one object, that dies after [`EXPIRES`] seconds.
//!
//! Cloudflare R2 documents presigned URLs for GET, HEAD, PUT and DELETE only, which is all this crate sends.

use hmac::{Hmac, KeyInit, Mac};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use sha2::{Digest as _, Sha256};
use time::{OffsetDateTime, macros::format_description};

use crate::AccessKey;

const EXPIRES: u32 = 900;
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

pub(crate) fn presign(request: &Request<'_>, key: &AccessKey, region: &str, now: OffsetDateTime) -> String {
    let now = now.to_offset(time::UtcOffset::UTC);
    let stamp = now.format(format_description!("[year][month][day]T[hour][minute][second]Z")).expect("a valid format");
    let day = &stamp[..8];
    let scope = format!("{day}/{region}/s3/aws4_request");

    let mut headers = vec![("host", host(request.endpoint))];
    headers.extend(request.headers.iter().map(|(name, value)| (*name, (*value).to_owned())));
    headers.sort();
    let names = headers.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(";");

    let credential = format!("{}/{scope}", key.id.expose());
    let expires = EXPIRES.to_string();
    let mut query = request.query.to_vec();
    query.extend([
        ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
        ("X-Amz-Credential", &credential),
        ("X-Amz-Date", &stamp),
        ("X-Amz-Expires", &expires),
        ("X-Amz-SignedHeaders", &names),
    ]);
    if let Some(token) = &key.session_token {
        query.push(("X-Amz-Security-Token", token.expose()));
    }
    let mut query: Vec<_> = query.iter().map(|(k, v)| (escape(k, VALUE), escape(v, VALUE))).collect();
    query.sort();
    let query = query.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");

    let path = escape(request.path, PATH);
    let headers: String = headers.iter().map(|(name, value)| format!("{name}:{value}\n")).collect();
    let canonical = format!("{}\n{path}\n{query}\n{headers}\n{names}\nUNSIGNED-PAYLOAD", request.method);
    let to_sign = format!("AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}", hex(&Sha256::digest(canonical.as_bytes())));
    let mut signing_key = format!("AWS4{}", key.secret.expose()).into_bytes();
    for part in [day, region, "s3", "aws4_request", &to_sign] {
        signing_key = hmac(&signing_key, part);
    }
    format!("{}{path}?{query}&X-Amz-Signature={}", request.endpoint, hex(&signing_key))
}

/// What an HTTP client sends as `Host`: without the scheme's own port.
fn host(endpoint: &str) -> String {
    let (scheme, host) = endpoint.split_once("://").unwrap_or(("", endpoint));
    let default_port = if scheme == "https" { ":443" } else { ":80" };
    host.strip_suffix(default_port).unwrap_or(host).to_lowercase()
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
    }
}
