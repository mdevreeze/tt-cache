/// The container or bucket that holds the shared cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Azure { endpoint: String, container: String },
    S3 { endpoint: String, bucket: String, region: String, kind: S3Kind },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum S3Kind {
    Aws,
    R2,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidTarget {
    #[error("the storage endpoint is not a plain http(s)://host[:port] address")]
    Endpoint,
    #[error("the container or bucket name is missing or invalid")]
    Container,
    #[error("the region is invalid")]
    Region,
}

impl Target {
    /// `endpoint` may have a path: Azure's local emulator has the account there.
    pub fn azure(endpoint: &str, container: &str) -> Result<Self, InvalidTarget> {
        let endpoint = endpoint.trim_end_matches('/');
        let rest = after_scheme(endpoint).ok_or(InvalidTarget::Endpoint)?;
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        if !is_host(host) || !path.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'/') {
            return Err(InvalidTarget::Endpoint);
        }
        if container.is_empty() || !container.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'$') {
            return Err(InvalidTarget::Container);
        }
        Ok(Self::Azure { endpoint: endpoint.to_owned(), container: container.to_owned() })
    }

    /// `region` is what the settings say; without one, Cloudflare R2 gets `auto` and everything else `ambient_region` or `us-east-1`.
    pub fn s3(endpoint: Option<&str>, bucket: &str, region: Option<&str>, ambient_region: Option<&str>) -> Result<Self, InvalidTarget> {
        let edge = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let bytes = bucket.as_bytes();
        if !(3..=63).contains(&bytes.len())
            || !edge(bytes[0])
            || !edge(bytes[bytes.len() - 1])
            || !bytes.iter().all(|&b| edge(b) || b == b'.' || b == b'-')
        {
            return Err(InvalidTarget::Container);
        }
        let given = endpoint.unwrap_or("").trim_end_matches('/');
        // Cloudflare's dashboard shows the endpoint with the bucket behind it
        let without_bucket = given.strip_suffix(bucket).and_then(|e| e.strip_suffix('/')).unwrap_or(given);
        let host = after_scheme(without_bucket).unwrap_or("");
        let https = without_bucket.starts_with("https://");
        let (kind, endpoint) = if given.is_empty() || (https && after_scheme(given).is_some_and(|h| h.ends_with(".amazonaws.com"))) {
            (S3Kind::Aws, given)
        } else if https && host.ends_with(".r2.cloudflarestorage.com") {
            (S3Kind::R2, without_bucket)
        } else {
            (S3Kind::Other, given)
        };
        let region = match (region, kind) {
            (Some(region), _) => region,
            (None, S3Kind::R2) => "auto",
            (None, _) => ambient_region.unwrap_or("us-east-1"),
        };
        if region.is_empty() || !region.bytes().all(|b| edge(b) || b == b'-') {
            return Err(InvalidTarget::Region);
        }
        let endpoint = if endpoint.is_empty() { format!("https://s3.{region}.amazonaws.com") } else { endpoint.to_owned() };
        if !after_scheme(&endpoint).is_some_and(is_host) {
            return Err(InvalidTarget::Endpoint);
        }
        Ok(Self::S3 { endpoint, bucket: bucket.to_owned(), region: region.to_owned(), kind })
    }
}

fn after_scheme(url: &str) -> Option<&str> {
    url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))
}

/// `host` or `host:port`: no user, no path, no query.
fn is_host(text: &str) -> bool {
    let (host, port) = text.split_once(':').map_or((text, None), |(h, p)| (h, Some(p)));
    !host.is_empty()
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && port.is_none_or(|p| p.parse::<u16>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s3(endpoint: &str, region: Option<&str>) -> (String, String, S3Kind) {
        match Target::s3(Some(endpoint), "cache", region, Some("eu-west-1")).unwrap() {
            Target::S3 { endpoint, region, kind, .. } => (endpoint, region, kind),
            Target::Azure { .. } => unreachable!(),
        }
    }

    #[test]
    fn s3_endpoint_and_region() {
        assert_eq!(s3("", None), ("https://s3.eu-west-1.amazonaws.com".into(), "eu-west-1".into(), S3Kind::Aws));
        let r2 = "https://abc.r2.cloudflarestorage.com";
        assert_eq!(s3(&format!("{r2}/cache/"), None), (r2.into(), "auto".into(), S3Kind::R2));
        assert_eq!(s3(r2, Some("weur")), (r2.into(), "weur".into(), S3Kind::R2));
        assert_eq!(s3("http://127.0.0.1:9000", None).2, S3Kind::Other);
    }

    #[test]
    fn bad_targets_are_refused() {
        for bad in ["ftp://x", "https://user@host", "https://host/other", "https://host?x", "https://host:port", "host"] {
            assert!(Target::s3(Some(bad), "cache", None, None).is_err(), "{bad}");
        }
        for bad in ["", "ab", "-cache", "Cache", "a/b", "cache-"] {
            assert_eq!(Target::s3(None, bad, None, None), Err(InvalidTarget::Container), "{bad}");
        }
        assert_eq!(Target::s3(None, "cache", Some("eu west"), None), Err(InvalidTarget::Region));
        assert_eq!(Target::azure("", "cache"), Err(InvalidTarget::Endpoint));
        assert_eq!(Target::azure("https://a.blob.core.windows.net", "a/b"), Err(InvalidTarget::Container));
        assert!(Target::azure("http://127.0.0.1:10000/devstoreaccount1/", "cache").is_ok());
    }
}
