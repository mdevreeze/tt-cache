use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a valid cache name")]
pub struct InvalidName;

/// Turborepo's hash of one task: 1 to 128 hex digits, kept as Turborepo wrote them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TurboHash(String);

impl TurboHash {
    pub fn parse(text: &str) -> Result<Self, InvalidName> {
        let valid = (1..=128).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit());
        valid.then(|| Self(text.to_owned())).ok_or(InvalidName)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TurboHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where an object lies in the container or bucket: `<kind>/<key>`. There is one constructor per kind of cache, so no caller can name another
/// tool's objects.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObjectName(String);

impl ObjectName {
    pub fn turbo(hash: &TurboHash) -> Self {
        Self(format!("turbo/{hash}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ObjectName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turbo_hash_cannot_leave_its_folder() {
        assert_eq!(ObjectName::turbo(&TurboHash::parse("00fFa1").unwrap()).as_str(), "turbo/00fFa1");
        for bad in ["", "../x", "a/b", "a?b", "xyz", "a b", "é", &"a".repeat(129)] {
            assert_eq!(TurboHash::parse(bad), Err(InvalidName), "{bad}");
        }
    }
}
