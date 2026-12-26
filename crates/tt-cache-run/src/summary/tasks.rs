use std::collections::BTreeMap;

use serde_json::Value;

use super::number;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Hit,
    Miss,
    Failed,
}

#[derive(Debug, PartialEq)]
pub struct Task {
    pub status: Status,
    /// How often it was executed, and for how long in total.
    pub passes: usize,
    pub ran_ms: f64,
    pub saved_ms: f64,
    pub source: &'static str,
}

/// One final status per task over all passes of Turborepo in this run. A task that was executed in any pass is no hit, also when a later
/// pass restored what the earlier one had built. It failed if its last execution failed.
pub fn merge(passes: &[Value]) -> BTreeMap<String, Task> {
    let mut tasks = BTreeMap::new();
    for report in passes.iter().flat_map(|pass| pass["tasks"].as_array().into_iter().flatten()) {
        let Some(id) = report["taskId"].as_str() else { continue };
        let task = tasks.entry(id.to_owned()).or_insert(Task { status: Status::Hit, passes: 0, ran_ms: 0.0, saved_ms: 0.0, source: "local" });
        let (cache, execution) = (&report["cache"], &report["execution"]);
        if cache["status"] == "HIT" {
            if task.passes == 0 {
                task.saved_ms = number(&cache["timeSaved"]);
                task.source = if cache["source"] == "LOCAL" { "local" } else { "remote" };
            }
            continue;
        }
        task.passes += 1;
        task.ran_ms += (number(&execution["endTime"]) - number(&execution["startTime"])).max(0.0);
        task.status = if number(&execution["exitCode"]) == 0.0 { Status::Miss } else { Status::Failed };
    }
    tasks
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn ran(id: &str, exit_code: u8, ms: u32) -> Value {
        json!({"taskId": id, "cache": {"status": "MISS"}, "execution": {"startTime": 0, "endTime": ms, "exitCode": exit_code}})
    }

    fn hit(id: &str) -> Value {
        json!({"taskId": id, "cache": {"status": "HIT", "source": "LOCAL", "timeSaved": 5}, "execution": {"startTime": 0, "endTime": 9}})
    }

    #[test]
    fn one_status_over_all_passes() {
        let first = json!({"tasks": [ran("domain", 0, 1000), ran("svc", 1, 1000), hit("common"), ran("late", 0, 10)]});
        let second = json!({"tasks": [hit("domain"), ran("svc", 0, 2000), hit("common"), ran("svc.tests", 0, 1000), ran("late", 2, 10)]});
        let tasks = merge(&[first, second]);
        let got = |id: &str| (tasks[id].status, tasks[id].passes, tasks[id].ran_ms);
        assert_eq!(got("domain"), (Status::Miss, 1, 1000.0), "the second pass restored what the first had built");
        assert_eq!(got("svc"), (Status::Miss, 2, 3000.0));
        assert_eq!(got("common"), (Status::Hit, 0, 0.0));
        assert_eq!(got("svc.tests"), (Status::Miss, 1, 1000.0));
        assert_eq!(got("late").0, Status::Failed);
    }
}
