use crate::Credential;

/// Proof that this process may write the shared cache. It has no public constructor but [`Writer::for_trusted_ci`].
#[derive(Clone, Copy, Debug)]
pub struct Writer(());

/// What the CI system says about the run, as it says it. The command reads these from the environment.
#[derive(Clone, Debug, Default)]
pub struct CiRun {
    /// `TF_BUILD`, `BUILD_REASON`, `SYSTEM_PULLREQUEST_PULLREQUESTID`, `SYSTEM_PULLREQUEST_ISFORK`
    pub azure_pipelines: Option<String>,
    pub azure_build_reason: Option<String>,
    pub azure_pull_request_id: Option<String>,
    pub azure_is_fork: Option<String>,
    /// `GITHUB_ACTIONS`, `GITHUB_EVENT_NAME`, and the text of the file at `GITHUB_EVENT_PATH`
    pub github_actions: Option<String>,
    pub github_event_name: Option<String>,
    pub github_event: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotAWriter {
    #[error("writing was not asked for")]
    NotAsked,
    #[error("writes need a trusted CI run (Azure Pipelines or GitHub Actions, not a fork pull request)")]
    NotTrusted,
    #[error("the credential can only read")]
    ReadOnlyCredential,
}

impl Writer {
    /// Cache writes are a privilege of CI. A developer's shell with a write key and the flag set stays a reader.
    pub fn for_trusted_ci(asked: bool, run: &CiRun, credential: &Credential) -> Result<Self, NotAWriter> {
        if !asked {
            return Err(NotAWriter::NotAsked);
        }
        if !run.is_trusted() {
            return Err(NotAWriter::NotTrusted);
        }
        if !credential.can_write() {
            return Err(NotAWriter::ReadOnlyCredential);
        }
        Ok(Self(()))
    }
}

fn given(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.is_empty())
}

impl CiRun {
    fn is_trusted(&self) -> bool {
        if matches!(given(&self.azure_pipelines), Some("True" | "true")) {
            let pull_request = given(&self.azure_build_reason) == Some("PullRequest")
                || given(&self.azure_pull_request_id).is_some()
                || given(&self.azure_is_fork).is_some();
            return !pull_request || matches!(given(&self.azure_is_fork), Some("False" | "false"));
        }
        if given(&self.github_actions) != Some("true") {
            return false;
        }
        match given(&self.github_event_name) {
            None | Some("pull_request_target") => false,
            Some(event) if event.starts_with("pull_request") => self.github_event.as_deref().is_some_and(same_repository),
            Some(_) => true,
        }
    }
}

/// True only when the event proves that the pull request's head and base are the same repository.
fn same_repository(event: &str) -> bool {
    let Ok(event) = serde_json::from_str::<serde_json::Value>(event) else { return false };
    let pull_request = &event["pull_request"];
    let (head, base) = (&pull_request["head"]["repo"], &pull_request["base"]["repo"]);
    let name = head["full_name"].as_str().unwrap_or("");
    !name.is_empty() && base["full_name"].as_str() == Some(name) && head["fork"].as_bool() == Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sas;

    fn some(value: &str) -> Option<String> {
        Some(value.to_owned())
    }

    fn azure(reason: Option<&str>, id: Option<&str>, fork: Option<&str>) -> CiRun {
        let own = |v: Option<&str>| v.map(str::to_owned);
        CiRun { azure_pipelines: some("True"), azure_build_reason: own(reason), azure_pull_request_id: own(id), azure_is_fork: own(fork), ..CiRun::default() }
    }

    fn github(event_name: Option<&str>, event: Option<&str>) -> CiRun {
        CiRun { github_actions: some("true"), github_event_name: event_name.map(str::to_owned), github_event: event.map(str::to_owned), ..CiRun::default() }
    }

    #[test]
    fn azure_pipelines() {
        assert!(azure(None, None, None).is_trusted());
        assert!(azure(Some("IndividualCI"), Some(""), None).is_trusted());
        assert!(azure(Some("PullRequest"), Some("7"), Some("False")).is_trusted());
        for (reason, id, fork) in [(Some("PullRequest"), None, None), (None, Some("7"), None), (None, None, Some("True")), (None, None, Some("maybe"))] {
            assert!(!azure(reason, id, fork).is_trusted(), "{reason:?} {id:?} {fork:?}");
        }
    }

    #[test]
    fn github_actions() {
        let event = |head: &str, fork: &str| format!(r#"{{"pull_request":{{"head":{{"repo":{{"full_name":"{head}","fork":{fork}}}}},"base":{{"repo":{{"full_name":"a/b"}}}}}}}}"#);
        assert!(github(Some("push"), None).is_trusted());
        assert!(github(Some("pull_request"), Some(&event("a/b", "false"))).is_trusted());
        for (name, payload) in [
            (None, None),
            (Some("pull_request_target"), Some(event("a/b", "false"))),
            (Some("pull_request"), None),
            (Some("pull_request"), Some("not json".to_owned())),
            (Some("pull_request"), Some(event("x/b", "true"))),
            (Some("pull_request"), Some(event("a/b", "true"))),
            (Some("pull_request"), Some(event("a/b", "null"))),
            (Some("pull_request_review"), Some(event("x/b", "false"))),
        ] {
            assert!(!github(name, payload.as_deref()).is_trusted(), "{name:?} {payload:?}");
        }
    }

    #[test]
    fn a_writer_needs_all_three() {
        let (rw, ro) = (Credential::Sas(Sas::parse("sp=racwl&sig=x").unwrap()), Credential::Sas(Sas::parse("sp=rl&sig=x").unwrap()));
        let ci = azure(None, None, None);
        assert!(Writer::for_trusted_ci(true, &ci, &rw).is_ok());
        assert_eq!(Writer::for_trusted_ci(false, &ci, &rw).unwrap_err(), NotAWriter::NotAsked);
        assert_eq!(Writer::for_trusted_ci(true, &CiRun::default(), &rw).unwrap_err(), NotAWriter::NotTrusted);
        assert_eq!(Writer::for_trusted_ci(true, &ci, &ro).unwrap_err(), NotAWriter::ReadOnlyCredential);
    }
}
