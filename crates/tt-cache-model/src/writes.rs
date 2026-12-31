/// Which runs of trusted CI a job lets write to the shared cache: `TT_CACHE_WRITE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WritesFrom {
    /// `1`
    AnyBranch,
    /// `protected`
    ProtectedBranches,
}

impl WritesFrom {
    /// `None` is nobody. A value that is not known is that too: a typing error must not open the cache.
    pub fn parse(setting: Option<&str>) -> Option<Self> {
        match setting? {
            "1" => Some(Self::AnyBranch),
            "protected" => Some(Self::ProtectedBranches),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_that_is_not_known_lets_nobody_write() {
        assert_eq!(WritesFrom::parse(Some("1")), Some(WritesFrom::AnyBranch));
        assert_eq!(WritesFrom::parse(Some("protected")), Some(WritesFrom::ProtectedBranches));
        for setting in [None, Some(""), Some("0"), Some("true"), Some("Protected"), Some("protect")] {
            assert_eq!(WritesFrom::parse(setting), None, "{setting:?}");
        }
    }
}
