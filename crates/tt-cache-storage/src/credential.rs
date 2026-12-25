use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tt_cache_model::Secret;

/// What opens the storage. Knows from its own text whether it may write and when it ends.
#[derive(Clone, Debug)]
pub enum Credential {
    Sas(Sas),
    AccessKey(AccessKey),
}

/// An Azure shared access signature: a query string.
#[derive(Clone, Debug)]
pub struct Sas(Secret);

/// An S3 access key.
#[derive(Clone, Debug)]
pub struct AccessKey {
    pub(crate) id: Secret,
    pub(crate) secret: Secret,
    pub(crate) session_token: Option<Secret>,
    expires: Option<String>,
    /// An access key does not show what it may do, so its owner says it. Anything but an explicit `ro` counts as able to write.
    read_only: bool,
}

impl Credential {
    /// False only when it is certain: a credential that does not say what it may do counts as able to write.
    pub fn can_write(&self) -> bool {
        match self {
            Self::Sas(sas) => sas.can_write(),
            Self::AccessKey(key) => !key.read_only,
        }
    }

    /// An end that cannot be read does not count as passed: the storage decides then.
    pub fn expired(&self, now: OffsetDateTime) -> bool {
        let end = match self {
            Self::Sas(sas) => sas.field("se").map(|v| v.replace("%3A", ":").replace("%3a", ":").replace("%2B", "+")),
            Self::AccessKey(key) => key.expires.clone(),
        };
        end.and_then(|e| parse_time(&e)).is_some_and(|end| end <= now)
    }
}

/// A SAS may end with a bare date, or with a time without seconds.
fn parse_time(text: &str) -> Option<OffsetDateTime> {
    let full = match text.len() {
        10 => format!("{text}T00:00:00Z"),
        17 if text.ends_with('Z') => format!("{}:00Z", &text[..16]),
        _ => text.to_owned(),
    };
    OffsetDateTime::parse(&full, &Rfc3339).ok()
}

impl Sas {
    /// Accepts the token as the portal shows it, with a leading `?` or line breaks. `None` when nothing is left.
    pub fn parse(text: &str) -> Option<Self> {
        let token: String = text.chars().filter(|c| !matches!(c, '\r' | '\n' | ' ')).collect();
        let token = token.strip_prefix('?').unwrap_or(&token);
        (!token.is_empty()).then(|| Self(Secret::new(token)))
    }

    pub(crate) fn query(&self) -> &str {
        self.0.expose()
    }

    fn field(&self, name: &str) -> Option<&str> {
        self.query().split('&').find_map(|f| f.strip_prefix(name)?.strip_prefix('='))
    }

    /// Read-only needs an explicit `sp` of only `r` and `l`, and no stored access policy (`si`): its permissions cannot be seen from here.
    fn can_write(&self) -> bool {
        let policy = self.query().split('&').any(|f| f == "si" || f.starts_with("si="));
        let read_only = self.field("sp").is_some_and(|sp| !sp.is_empty() && sp.bytes().all(|b| b == b'r' || b == b'l'));
        policy || !read_only
    }
}

impl AccessKey {
    /// Reads the lines that `aws configure export-credentials --format env-no-export` prints, plus `TT_CACHE_S3_ACCESS=ro|rw`.
    /// `None` when the key is incomplete or malformed.
    pub fn parse(text: &str) -> Option<Self> {
        let (mut id, mut secret, mut session_token, mut expires, mut read_only) = (None, None, None, None, false);
        for line in text.lines() {
            let line: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            let Some((name, value)) = line.split_once('=') else { continue };
            let name = name.strip_prefix("export").unwrap_or(name);
            let value = value.strip_prefix(['"', '\'']).unwrap_or(value);
            let value = value.strip_suffix(['"', '\'']).unwrap_or(value);
            let slot = match name {
                "AWS_ACCESS_KEY_ID" => &mut id,
                "AWS_SECRET_ACCESS_KEY" => &mut secret,
                "AWS_SESSION_TOKEN" => &mut session_token,
                "AWS_CREDENTIAL_EXPIRATION" => &mut expires,
                "TT_CACHE_S3_ACCESS" | "TT_S3_ACCESS" => {
                    read_only = value == "ro";
                    continue;
                }
                _ => continue,
            };
            if !value.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=_.:~-".contains(&b)) {
                return None;
            }
            *slot = (!value.is_empty()).then(|| value.to_owned());
        }
        Some(Self { id: Secret::new(id?), secret: Secret::new(secret?), session_token: session_token.map(Secret::new), expires, read_only })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn sas(text: &str) -> Credential {
        Credential::Sas(Sas::parse(text).unwrap())
    }

    #[test]
    fn only_an_explicit_read_only_sas_is_read_only() {
        assert!(!sas("?sv=1&sp=rl&sig=x\n").can_write());
        for writes in ["sp=racwl&sig=x", "sig=x", "sp=&sig=x", "sp=rl&si=policy", "sp=rl&si=", "sp=rl&si"] {
            assert!(sas(writes).can_write(), "{writes}");
        }
        assert!(Sas::parse(" ?\n").is_none());
    }

    #[test]
    fn expiry() {
        let now = datetime!(2026-12-23 12:00 UTC);
        for (end, expired) in [
            ("2026-12-23T11%3A59%3A59Z", true),
            ("2026-12-23T12:00:01Z", false),
            ("2026-12-23T11:59Z", true),
            ("2026-12-23", true),
            ("2026-12-24", false),
            ("soon", false),
        ] {
            assert_eq!(sas(&format!("sp=r&se={end}&sig=x")).expired(now), expired, "{end}");
        }
        assert!(!sas("sp=r&sig=x").expired(now));
    }

    #[test]
    fn access_key_lines() {
        let text = "export AWS_ACCESS_KEY_ID=\"AK\"\nAWS_SECRET_ACCESS_KEY=s+/k\r\nAWS_SESSION_TOKEN=\nAWS_CREDENTIAL_EXPIRATION=2020-01-01T00:00:00+00:00\n";
        let key = AccessKey::parse(text).unwrap();
        assert_eq!((key.id.expose(), key.secret.expose(), key.session_token.is_none()), ("AK", "s+/k", true));
        let key = Credential::AccessKey(key);
        assert!(key.can_write() && key.expired(datetime!(2026-12-23 12:00 UTC)));
        for (line, writes) in [("TT_CACHE_S3_ACCESS=ro", false), ("TT_S3_ACCESS=ro", false), ("TT_CACHE_S3_ACCESS=rw", true), ("TT_CACHE_S3_ACCESS=x", true)] {
            assert_eq!(Credential::AccessKey(AccessKey::parse(&format!("{text}{line}")).unwrap()).can_write(), writes, "{line}");
        }
        assert!(AccessKey::parse("AWS_ACCESS_KEY_ID=AK").is_none());
        assert!(AccessKey::parse("AWS_ACCESS_KEY_ID=A\"K\nAWS_SECRET_ACCESS_KEY=s").is_none());
    }
}
