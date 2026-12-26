use std::path::Path;

use serde_json::Value;

use super::{duration, number};
use crate::folder::{files, json};

/// What `tt-cache store` reported about each package store, next to the measured time of an install without it.
pub fn lines(timings: &Path, bench: &Value) -> Vec<String> {
    let restores = files(timings, ".json").into_iter().filter(|file| !file.to_string_lossy().ends_with(".save.json"));
    restores.filter_map(|file| line(&json(&file), bench)).collect()
}

fn line(report: &Value, bench: &Value) -> Option<String> {
    let tool = report["tool"].as_str()?;
    if report["hit"] != true {
        return Some(format!("  store {tool:<6} {} (restore not used)", report["status"].as_str().unwrap_or("miss")));
    }
    let restore = number(&report["download_ms"]) + number(&report["extract_ms"]);
    let install = number(&bench[tool]["install_after_restore_ms"]);
    let (fresh, flag) = match bench[tool]["fresh_install_ms"].as_f64() {
        Some(fresh) => (duration(fresh), if restore + install >= fresh { "  <-- SLOWER than fresh install" } else { "" }),
        None => ("n/a (run tt-cache store bench)".to_owned(), ""),
    };
    Some(format!("  store {tool:<6} restore {} (+{} install) vs fresh {fresh}{flag}", duration(restore), duration(install)))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;

    #[test]
    fn each_store_against_a_fresh_install() {
        let dir = tempfile::tempdir().unwrap();
        for (name, report) in [
            ("nuget.json", json!({"tool": "nuget", "hit": true, "download_ms": 3000, "extract_ms": 1000})),
            ("nuget.save.json", json!({"tool": "nuget", "hit": true})),
            ("pnpm.json", json!({"tool": "pnpm", "hit": true, "download_ms": 40, "extract_ms": 20})),
            ("uv.json", json!({"tool": "uv", "hit": false, "status": "budget"})),
            ("yarn.json", json!({"tool": "yarn", "hit": true, "download_ms": 200})),
        ] {
            fs::write(dir.path().join(name), report.to_string()).unwrap();
        }
        let bench = json!({"pnpm": {"fresh_install_ms": 9000, "install_after_restore_ms": 1500}, "nuget": {"fresh_install_ms": 4000}});
        let expected = [
            "  store nuget  restore 4.0s (+0ms install) vs fresh 4.0s  <-- SLOWER than fresh install",
            "  store pnpm   restore 60ms (+1.5s install) vs fresh 9.0s",
            "  store uv     budget (restore not used)",
            "  store yarn   restore 0.2s (+0ms install) vs fresh n/a (run tt-cache store bench)",
        ];
        assert_eq!(lines(dir.path(), &bench), expected);
    }
}
