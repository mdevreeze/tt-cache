use std::{fs, path::Path};

use serde_json::Value;

use crate::folder::{NOT_INSTALLED, json};

/// Which caches the run really used, and whether the checkout was clean enough to write. `None` when the run did not get to that check.
///
/// `cache-mode-start` and `cache-mode` hold `off`, or the `TURBO_CACHE` that Turborepo had at its start and at the end of the run.
pub fn line(state: &Path) -> Option<String> {
    let checkout = json(&state.join("clean.json"));
    if !checkout.is_object() {
        return None;
    }
    let read = |name: &str| fs::read_to_string(state.join(name)).ok().map(|text| text.trim().to_owned()).filter(|text| !text.is_empty());
    let end = read("cache-mode").unwrap_or_else(|| "?".to_owned());
    let start = read("cache-mode-start").unwrap_or_else(|| end.clone());
    let dropped = if start.contains("remote:") && !end.contains("remote:") {
        "; remote dropped MID-RUN (circuit breaker tripped: the rest of the run used the local cache only)"
    } else {
        ""
    };
    Some(format!("  {}{dropped}: {}", mode(&start, &checkout, state.join(NOT_INSTALLED).is_file()), cleanness(&checkout)))
}

fn mode(mode: &str, checkout: &Value, builds_nothing: bool) -> String {
    if mode == "off" {
        return "CACHE WRITES off, remote reads off (TT_CACHE_OFF=1: local turbo cache only)".to_owned();
    }
    let reads = if mode.contains("remote:r") {
        "remote reads on"
    } else {
        "remote reads OFF (no usable key or cache service: .turboturbo/local/node_modules/state/turbo-server.log)"
    };
    let writes = match (checkout["wanted"] == true, checkout["clean"] == true) {
        _ if mode.contains("remote:rw") => "enabled",
        (true, false) => "DISABLED (checkout not clean)",
        (true, true) if builds_nothing => "off (nothing to write)",
        (true, true) => "off (not a writer: untrusted run, branch not protected, read-only key or no remote)",
        (false, _) => "off (TT_CACHE_WRITE not set)",
    };
    format!("CACHE WRITES {writes}, {reads}")
}

fn cleanness(checkout: &Value) -> String {
    if checkout["clean"] == true {
        return "checkout clean".to_owned();
    }
    let paths: Vec<_> = checkout["paths"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let count = checkout["count"].as_u64().unwrap_or(0);
    let more = if count > paths.len() as u64 { " ..." } else { "" };
    format!("checkout NOT clean ({count} untracked/ignored file(s): {}{more})", paths.join(", "))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn line_of(files: &[(&str, &str)], checkout: Value) -> String {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            fs::write(dir.path().join(name), format!("{text}\n")).unwrap();
        }
        fs::write(dir.path().join("clean.json"), checkout.to_string()).unwrap();
        line(dir.path()).unwrap()
    }

    #[test]
    fn a_run_that_builds_nothing_writes_nothing() {
        let line = line_of(&[("cache-mode", "remote:ro,local:rw"), (NOT_INSTALLED, "")], json!({"wanted": true, "clean": true}));
        assert!(line.contains("CACHE WRITES off (nothing to write), remote reads on"), "{line}");
    }

    #[test]
    fn what_the_run_really_did() {
        let clean = json!({"wanted": true, "clean": true});
        let dirty = json!({"wanted": true, "clean": false, "count": 3, "paths": ["a", "b"]});
        for (mode, checkout, expected) in [
            ("off", &clean, "CACHE WRITES off, remote reads off (TT_CACHE_OFF=1"),
            ("remote:rw,local:rw", &clean, "CACHE WRITES enabled, remote reads on: checkout clean"),
            (
                "remote:r,local:rw",
                &dirty,
                "DISABLED (checkout not clean), remote reads on: checkout NOT clean (3 untracked/ignored file(s): a, b ...)",
            ),
            ("remote:r,local:rw", &clean, "not a writer"),
            ("remote:r,local:rw", &json!({"clean": true}), "off (TT_CACHE_WRITE not set), remote reads on"),
            ("local:rw", &dirty, "remote reads OFF"),
        ] {
            let line = line_of(&[("cache-mode", mode)], checkout.clone());
            assert!(line.contains(expected), "{mode}: {line}");
        }
    }

    #[test]
    fn a_remote_that_failed_during_the_run_is_said_apart() {
        let line = line_of(&[("cache-mode-start", "remote:rw,local:rw"), ("cache-mode", "local:rw")], json!({"wanted": true, "clean": true}));
        assert!(line.contains("CACHE WRITES enabled, remote reads on; remote dropped MID-RUN"), "{line}");
    }
}
