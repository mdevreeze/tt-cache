use std::{
    fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// The phases of the run. Each line of the file is `phase <tab> start in seconds`, from several processes.
pub fn lines(file: &Path) -> Vec<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
    durations(&fs::read_to_string(file).unwrap_or_default(), now)
}

fn durations(text: &str, now: f64) -> Vec<String> {
    let phase = |line| str::split_once(line, '\t').and_then(|(name, start)| Some((start.parse::<f64>().ok()?, name)));
    let mut phases: Vec<_> = text.lines().filter_map(phase).collect();
    phases.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (Some(first), Some(last)) = (phases.first(), phases.last()) else {
        return Vec::new();
    };
    let total = format!("    {:7.2}s  total to the summary", last.0 - first.0);
    let ends = phases.iter().skip(1).map(|(start, _)| *start).chain([now]);
    let each = phases.iter().zip(ends).map(|((start, name), end)| format!("    {:7.2}s  {name}", end - start));
    ["  profile (TT_CACHE_PROFILE=1):".to_owned()].into_iter().chain(each).chain([total]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phases_in_the_order_of_time() {
        let expected = [
            "  profile (TT_CACHE_PROFILE=1):",
            "       1.50s  check",
            "      10.00s  build",
            "       0.25s  summary",
            "      11.50s  total to the summary",
        ];
        assert_eq!(durations("check\t100.0\nsummary\t111.5\nbroken\nbuild\t101.5\n", 111.75), expected);
        assert!(durations("", 1.0).is_empty());
    }
}
