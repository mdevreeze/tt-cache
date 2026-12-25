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
    #[error("TT_CACHE_STORAGE_PROVIDER is '{0}', not azure or s3")]
    Provider(String),
    #[error("the storage endpoint is not a plain http(s)://host[:port] address")]
    Endpoint,
    #[error("the container or bucket name is missing or invalid")]
    Container,
    #[error("the region is invalid")]
    Region,
}

impl Target {
    /// `url` has the bucket or container as its last part. The provider follows from the host; an emulator or a proxy needs `provider`.
    pub fn parse(url: &str, provider: Option<&str>, region: Option<&str>) -> Result<Self, InvalidTarget> {
        let url = url.trim_end_matches('/');
        let rest = after_scheme(url).ok_or(InvalidTarget::Endpoint)?;
        let (path, bucket) = rest.rsplit_once('/').ok_or(InvalidTarget::Container)?;
        let endpoint = &url[..url.len() - bucket.len() - 1];
        let azure = path.ends_with(".blob.core.windows.net");
        match provider.unwrap_or(if azure { "azure" } else { "s3" }) {
            "azure" => Self::azure(endpoint, bucket),
            "s3" => Self::s3(endpoint, bucket, region),
            other => Err(InvalidTarget::Provider(other.to_owned())),
        }
    }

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

    /// `region` is what the settings say; without one, it follows from an AWS address, is `auto` on Cloudflare R2 and `us-east-1` elsewhere.
    pub fn s3(endpoint: &str, bucket: &str, region: Option<&str>) -> Result<Self, InvalidTarget> {
        let edge = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let bytes = bucket.as_bytes();
        if !(3..=63).contains(&bytes.len())
            || !edge(bytes[0])
            || !edge(bytes[bytes.len() - 1])
            || !bytes.iter().all(|&b| edge(b) || b == b'.' || b == b'-')
        {
            return Err(InvalidTarget::Container);
        }
        let endpoint = endpoint.trim_end_matches('/');
        let host = after_scheme(endpoint).filter(|host| is_host(host)).ok_or(InvalidTarget::Endpoint)?;
        let (kind, usual_region) = match host.strip_suffix(".amazonaws.com") {
            Some(aws) => (S3Kind::Aws, aws.strip_prefix("s3.").unwrap_or("us-east-1")),
            None if host.ends_with(".r2.cloudflarestorage.com") => (S3Kind::R2, "auto"),
            None => (S3Kind::Other, "us-east-1"),
        };
        let region = region.unwrap_or(usual_region);
        if region.is_empty() || !region.bytes().all(|b| edge(b) || b == b'-') {
            return Err(InvalidTarget::Region);
        }
        Ok(Self::S3 { endpoint: endpoint.to_owned(), bucket: bucket.to_owned(), region: region.to_owned(), kind })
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

    fn s3(url: &str, region: Option<&str>) -> (String, String, S3Kind) {
        match Target::parse(url, None, region).unwrap() {
            Target::S3 { endpoint, region, kind, bucket } if bucket == "cache" => (endpoint, region, kind),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_url_shows_the_provider_and_the_region() {
        let r2 = "https://abc.r2.cloudflarestorage.com";
        for (endpoint, given, region, kind) in [
            (r2, None, "auto", S3Kind::R2),
            (r2, Some("weur"), "weur", S3Kind::R2),
            ("https://s3.eu-west-1.amazonaws.com", None, "eu-west-1", S3Kind::Aws),
            ("https://s3.amazonaws.com", None, "us-east-1", S3Kind::Aws),
            ("http://127.0.0.1:9000", None, "us-east-1", S3Kind::Other),
        ] {
            assert_eq!(s3(&format!("{endpoint}/cache/"), given), (endpoint.into(), region.into(), kind));
        }
        let azure = |endpoint: &str| Target::Azure { endpoint: endpoint.into(), container: "cache".into() };
        assert_eq!(Target::parse("https://a.blob.core.windows.net/cache", None, None), Ok(azure("https://a.blob.core.windows.net")));
        assert_eq!(Target::parse("http://127.0.0.1:10000/account/cache", Some("azure"), None), Ok(azure("http://127.0.0.1:10000/account")));
    }

    #[test]
    fn bad_targets_are_refused() {
        let s3 = |url: &str| Target::parse(url, None, None);
        for bad in [
            "",
            "host/cache",
            "ftp://x/cache",
            "https://user@host/cache",
            "https://host/other/cache",
            "https://host?x/cache",
            "https://host:port/cache",
        ] {
            assert_eq!(s3(bad), Err(InvalidTarget::Endpoint), "{bad}");
        }
        for bad in ["https://host", "https://host/", "https://host/ab", "https://host/-cache", "https://host/Cache", "https://host/cache-"] {
            assert_eq!(s3(bad), Err(InvalidTarget::Container), "{bad}");
        }
        assert_eq!(Target::parse("https://host/cache", None, Some("eu west")), Err(InvalidTarget::Region));
        assert_eq!(Target::parse("https://host/cache", Some("gcs"), None), Err(InvalidTarget::Provider("gcs".into())));
        assert_eq!(Target::parse("https://a.blob.core.windows.net/a_b", None, None), Err(InvalidTarget::Container));
    }
}
