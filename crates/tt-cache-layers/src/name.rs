use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tt_cache_model::{Digest, LayersName};

/// Names the cache of `image` after the layers of its base image, so a build whose base has changed does not download a cache that it cannot
/// use. `base` is what `docker buildx imagetools inspect --format '{{json .Image}}'` prints. `None` when that names no layers.
pub fn cache_name(image: &str, base: &str, extra: &[String], salt: &str) -> Option<LayersName> {
    let base: Value = serde_json::from_str(base).ok()?;
    // an image for several platforms: the one that the runners build
    let base = if base.get("rootfs").is_some() { &base } else { base.get("linux/amd64")? };
    let layers = base["rootfs"]["diff_ids"].as_array()?.iter().map(|id| id.as_str().filter(|id| id.starts_with("sha256:")));
    let layers: Vec<&str> = layers.collect::<Option<_>>()?;
    if layers.is_empty() {
        return None;
    }
    let mut words = vec!["tt-buildkit-v1"];
    words.extend(layers);
    words.push("--");
    words.extend(extra.iter().map(String::as_str));
    words.extend(["--", salt]);
    let inputs = Digest::from_bytes(Sha256::digest(words.join("\n")).into());
    LayersName::parse(&format!("{image}-{}", &inputs.as_str()[..16])).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"{"rootfs":{"diff_ids":["sha256:aaaa"]}}"#;

    #[test]
    fn the_name_changes_with_everything_that_decides_the_layers() {
        let name = |base: &str, extra: &str, salt: &str| cache_name("web", base, &[extra.to_owned()], salt).unwrap();
        // the name that caches have which are already stored
        assert_eq!(name(BASE, "stable", "").as_str(), "web-999aa4c38b8e1f24");
        let other = BASE.replace("aaaa", "bbbb");
        for changed in [name(&other, "stable", ""), name(BASE, "2026-12-07", ""), name(BASE, "stable", "x")] {
            assert_ne!(changed, name(BASE, "stable", ""));
        }
        let platforms = format!(r#"{{"linux/arm64":{other},"linux/amd64":{BASE}}}"#);
        assert_eq!(name(&platforms, "stable", ""), name(BASE, "stable", ""));
    }

    #[test]
    fn no_name_without_layers() {
        for base in ["", "[]", "{}", r#"{"rootfs":{"diff_ids":[]}}"#, r#"{"rootfs":{"diff_ids":["md5:x"]}}"#, r#"{"linux/arm64":{}}"#] {
            assert_eq!(cache_name("web", base, &[], ""), None, "{base}");
        }
        assert_eq!(cache_name("a/b", BASE, &[], ""), None);
    }
}
