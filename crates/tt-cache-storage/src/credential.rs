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
    /// An access key does not show what it may do, so its owner says it.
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
    /// `read_only` is what the owner of the key says about it. `None` when a value is empty or malformed.
    pub fn new(id: &str, secret: &str, session_token: Option<&str>, expires: Option<&str>, read_only: bool) -> Option<Self> {
        let good = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=_.:~-".contains(&b));
        if ![Some(id), Some(secret), session_token, expires].into_iter().flatten().all(good) {
            return None;
        }
        Some(Self {
            id: Secret::new(id),
            secret: Secret::new(secret),
            session_token: session_token.map(Secret::new),
            expires: expires.map(str::to_owned),
            read_only,
        })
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
    fn access_keys() {
        let now = datetime!(2026-12-23 12:00 UTC);
        let key = |expires, read_only| Credential::AccessKey(AccessKey::new("AK", "s+/k", None, expires, read_only).unwrap());
        assert!(key(None, false).can_write() && !key(None, true).can_write());
        assert!(key(Some("2020-01-01T00:00:00+00:00"), true).expired(now) && !key(None, true).expired(now));
        for (id, secret, token) in [("", "s", None), ("AK", "", None), ("A\"K", "s", None), ("AK&sp=rl", "s", None), ("AK", "s", Some("a b"))] {
            assert!(AccessKey::new(id, secret, token, None, true).is_none(), "{id} {secret}");
        }
    }
}
