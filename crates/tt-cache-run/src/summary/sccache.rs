use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::{first, number, ranked};

/// From `sccache --show-stats --stats-format=json` of this run's own server. Nothing when it saw no compile.
pub fn lines(report: &Value) -> Vec<String> {
    let stats = &report["stats"];
    let count = |name: &str| stats[name].as_u64().unwrap_or(0);
    if count("compile_requests") == 0 {
        return Vec::new();
    }
    let (hits, misses) = (counts(&stats["cache_hits"]["counts"]), counts(&stats["cache_misses"]["counts"]));

    // C and C++ come from build scripts
    let others: BTreeSet<_> = hits.keys().chain(misses.keys()).map(String::as_str).filter(|language| *language != "Rust").collect();
    let languages = std::iter::once("Rust").chain(others).map(|language| {
        let (hit, miss) = (hits.get(language).unwrap_or(&0), misses.get(language).unwrap_or(&0));
        let rate = if hit + miss > 0 { format!(" ({:.0}% hit rate)", 100.0 * *hit as f64 / (hit + miss) as f64) } else { String::new() };
        format!("{language} {hit} hit / {miss} miss{rate}")
    });
    let mut lines = vec![format!("  sccache ({}): {}", place(report), languages.collect::<Vec<_>>().join("; "))];

    let not_cacheable = count("requests_not_cacheable");
    if not_cacheable > 0 {
        let reasons = counts(&stats["not_cached"]);
        let reasons = ranked(&reasons).into_iter().map(|(why, n)| format!("{} {n}", if why == "-" { "reads stdin" } else { why }));
        let reasons = first(reasons, 4, ", ", ", ...");
        lines.push(format!("    not cacheable: {not_cacheable} calls{}", if reasons.is_empty() { reasons } else { format!(" ({reasons})") }));
    }

    let mut cache = format!(
        "    cache errors {}, read errors {}, write errors {}, timeouts {}",
        counts(&stats["cache_errors"]["counts"]).values().sum::<u64>(),
        count("cache_read_errors"),
        count("cache_write_errors"),
        count("cache_timeouts")
    );
    for (what, total, n) in [("read", "cache_read_hit_duration", hits.values().sum()), ("write", "cache_write_duration", count("cache_writes"))] {
        if n > 0 {
            let ms = number(&stats[total]["secs"]) * 1e3 + number(&stats[total]["nanos"]) / 1e6;
            cache += &format!(", avg {what} {:.0}ms", ms / n as f64);
        }
    }
    lines.push(cache);
    lines
}

/// Names the storage only. Whatever could hold a credential is cut off all the same.
fn place(report: &Value) -> &str {
    let place = report["cache_location"].as_str().unwrap_or("?");
    let end = ["?", ";", "SharedAccessSignature", "sig="].iter().filter_map(|mark| place.find(mark)).min();
    place[..end.unwrap_or(place.len())].trim()
}

fn counts(value: &Value) -> BTreeMap<String, u64> {
    value.as_object().into_iter().flatten().filter_map(|(name, n)| Some((name.clone(), n.as_u64()?))).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn counts_reasons_and_times() {
        let report = json!({
            "stats": {
                "compile_requests": 150, "requests_not_cacheable": 40, "cache_errors": {"counts": {"Rust": 2}},
                "cache_hits": {"counts": {"Rust": 90, "C/C++": 10}}, "cache_misses": {"counts": {"Rust": 10}}, "cache_timeouts": 3,
                "cache_read_errors": 1, "cache_write_errors": 0, "cache_writes": 10, "cache_write_duration": {"secs": 2, "nanos": 0},
                "cache_read_hit_duration": {"secs": 15, "nanos": 0},
                "not_cached": {"crate-type": 30, "-": 4, "missing input": 3, "a": 2, "b": 1},
            },
            "cache_location": "azblob, name: cache, prefix: /sccache/ ?sv=1&sig=SECRET",
        });
        let expected = [
            "  sccache (azblob, name: cache, prefix: /sccache/): Rust 90 hit / 10 miss (90% hit rate); C/C++ 10 hit / 0 miss (100% hit rate)",
            "    not cacheable: 40 calls (crate-type 30, reads stdin 4, missing input 3, a 2, ...)",
            "    cache errors 2, read errors 1, write errors 0, timeouts 3, avg read 150ms, avg write 200ms",
        ];
        assert_eq!(lines(&report), expected);
    }

    #[test]
    fn nothing_without_a_compile() {
        for report in [json!(null), json!([]), json!({"stats": []}), json!({"stats": {"compile_requests": 0}, "cache_location": "x"})] {
            assert!(lines(&report).is_empty(), "{report}");
        }
    }

    #[test]
    fn a_place_that_starts_with_a_credential_is_not_shown() {
        assert_eq!(place(&json!({"cache_location": "sig=SECRET"})), "");
    }
}
