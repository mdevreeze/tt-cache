//! `NuGet.config` can hold credentials. Only what is left without them goes into a key, so a new password changes no key.

use std::{fs, path::Path, sync::LazyLock};

use regex::Regex;
use roxmltree::{Document, Node};
use tt_cache_stage::{hash, include::text_of};

/// Elements that are left out, with everything in them.
const BLOCKS: [&str; 4] = ["packagesourcecredentials", "packagesourcecredential", "apikeys", "tokencredentials"];

fn regex(pattern: &str) -> Regex {
    Regex::new(&format!("(?i){pattern}")).expect("a constant")
}

static SECRET_TAG: LazyLock<Regex> = LazyLock::new(|| regex("pass|pwd|token|secret|api-?key|user-?name|credential"));
static SECRET_ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| regex("pass|pwd|token|secret|api-?key|user-?(name|id)?$|credential|sig$"));
/// For the `key` of a setting.
static SECRET_KEY: LazyLock<Regex> = LazyLock::new(|| regex("pass|pwd|token|secret|api-?key|user|credential|sas|auth|sig"));
static VARIABLE: LazyLock<Regex> = LazyLock::new(|| regex(r"%[^%\s]+%"));
static LOGIN: LazyLock<Regex> = LazyLock::new(|| regex(r"://[^/@\s]*@"));
static SECRET_PARAMETER: LazyLock<Regex> =
    LazyLock::new(|| regex(r"([?&;](?:sig|token|access_token|apikey|api_key|key|password|pwd|sv|se|sp|sr|st|spr|skoid|sktid)=)[^&;\s]*"));
static VALUES: LazyLock<Regex> = LazyLock::new(|| regex(r#""[^"]*"|'[^']*'|>[^<]+<"#));

/// A checksum of the settings in these files.
pub fn checksum(root: &Path, files: &[String]) -> String {
    let mut files: Vec<_> = files.iter().collect();
    files.sort_unstable();
    let texts: Vec<_> = files.into_iter().map(|file| format!("{file}\n{}", without_secrets(&root.join(file)))).collect();
    hash::of_bytes(texts.join("\n").as_bytes()).to_string()
}

fn without_secrets(file: &Path) -> String {
    let Ok(data) = fs::read(file) else { return "unreadable".to_owned() };
    let text = xml_text(&data);
    if let Some(document) = text.as_deref().and_then(|text| Document::parse(text.trim_start_matches('\u{feff}')).ok()) {
        let mut clean = String::new();
        write(document.root_element(), &mut clean);
        return clean;
    }
    // only the shape: nobody can tell which values are secret
    let shape = VALUES.replace_all(&text.unwrap_or_else(|| String::from_utf8_lossy(&data).into_owned()), "").into_owned();
    format!("unparseable:{}", hash::of_bytes(shape.as_bytes()))
}

/// XML in UTF-16 needs no byte order mark: it always starts with `<`.
fn xml_text(data: &[u8]) -> Option<String> {
    match data {
        [b'<', 0, ..] => text_of(&[b"\xff\xfe", data].concat()),
        [0, b'<', ..] => text_of(&[b"\xfe\xff", data].concat()),
        _ => text_of(data),
    }
}

/// NuGet keeps its settings in attributes, so the text between elements is left out.
fn write(element: Node, clean: &mut String) {
    let name = element.tag_name().name();
    let mut attributes: Vec<_> = element
        .attributes()
        .map(|attribute| (attribute.name(), if SECRET_ATTRIBUTE.is_match(attribute.name()) { String::new() } else { scrub(attribute.value()) }))
        .collect();
    attributes.sort_unstable();
    clean.push_str(&format!("<{name} {attributes:?}>"));
    element.children().filter(|child| child.is_element() && !is_secret(*child, name)).for_each(|child| write(child, clean));
    clean.push_str(&format!("</{name}>"));
}

fn is_secret(element: Node, parent: &str) -> bool {
    let tag = element.tag_name().name().to_lowercase();
    // the key of a package source is its name
    let is_setting = tag == "add" && !parent.eq_ignore_ascii_case("packageSources");
    BLOCKS.contains(&&*tag) || SECRET_TAG.is_match(&tag) || is_setting && element.attribute("key").is_some_and(|key| SECRET_KEY.is_match(key))
}

/// The value without a login in a URL, without the parameters of a signed URL, and without the names of variables.
fn scrub(value: &str) -> String {
    let value = LOGIN.replace_all(value, "://");
    let value = SECRET_PARAMETER.replace_all(&value, "$1");
    VARIABLE.replace_all(&value, "%ENV%").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(data: impl AsRef<[u8]>) -> String {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), data).unwrap();
        without_secrets(file.path())
    }

    fn settings(host: &str, secret: &str, token: &str, user: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Configuration>
  <PackageSources><add key="token-feed" value="https://{user}:{secret}@{host}/v3/index.json?sig={token}&amp;x=2024" /></PackageSources>
  <PackageSourceCredentials><corp><add key="Username" value="{user}" /></corp></PackageSourceCredentials>
  <ApiKeys><add key="https://pkgs.example/push" value="{token}" /></ApiKeys>
  <config><add key="http_proxy.password" value="{secret}" /><add key="globalPackagesFolder" value="%NUGET_{secret}%/pk" /></config>
  <Foo><ClearTextPassword>{secret}</ClearTextPassword><Auth password="{secret}" user="{user}">{token}</Auth></Foo>
</Configuration>"#
        )
    }

    #[test]
    fn a_new_secret_changes_nothing() {
        let before = clean(settings("pkgs.example", "hunter2", "tok-1", "svc"));
        assert_eq!(before, clean(settings("pkgs.example", "correct-horse", "tok-2", "someone")));
        assert_ne!(before, clean(settings("other.example", "hunter2", "tok-1", "svc")));
        for secret in ["hunter2", "tok-1", "svc", "NUGET_"] {
            assert!(!before.contains(secret), "{secret}: {before}");
        }
        assert!(before.contains("pkgs.example") && before.contains("x=2024") && before.contains("token-feed") && before.contains("%ENV%/pk"));
    }

    #[test]
    fn encodings() {
        let text = r#"<?xml version="1.0" encoding="utf-16"?><configuration><config><add key="http_proxy" value="http://proxy.example"/></config></configuration>"#;
        let expected = clean(text);
        assert!(expected.contains("proxy.example"));
        for mark in ["", "\u{feff}"] {
            let text = format!("{mark}{text}");
            let little: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let big: Vec<_> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
            assert!(clean(&text) == expected && clean(little) == expected && clean(big) == expected);
        }
    }

    #[test]
    fn broken_settings_show_no_value() {
        let broken = |secret: &str| format!("<configuration><apikeys key=\"{secret}\">{secret}</configuration>");
        assert_eq!(clean(broken("a")), clean(broken("b")));
        assert!(clean(broken("a")).starts_with("unparseable:"));
        assert_ne!(clean(broken("a")), clean("<configuration><config key=\"a\">"));
        assert_eq!(without_secrets(Path::new("/gone")), "unreadable");
    }
}
