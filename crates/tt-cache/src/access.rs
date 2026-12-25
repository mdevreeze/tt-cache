//! Which storage this run uses, and what it may do there.

use std::{fs, path::Path};

use time::OffsetDateTime;
use tt_cache_storage::{AccessKey, CiRun, Credential, NotAWriter, Sas, Target, Writer};

use crate::env::Env;

pub struct Access {
    pub target: Target,
    pub credential: Credential,
    pub writer: Option<Writer>,
    /// Set when the run asked to write and may not.
    pub note: Option<String>,
}

#[derive(Clone, Copy)]
enum Backend {
    Azure,
    S3,
}

impl Backend {
    fn credential_name(self) -> &'static str {
        match self {
            Self::Azure => "SAS",
            Self::S3 => "S3 credential",
        }
    }
}

fn backend(env: &Env) -> Result<Backend, String> {
    match env.get("TT_CACHE_BACKEND").unwrap_or("azure") {
        "azure" => Ok(Backend::Azure),
        "s3" => Ok(Backend::S3),
        other => Err(format!("unknown TT_CACHE_BACKEND='{other}' (want azure|s3)")),
    }
}

/// For one command that reads or writes and then ends. It may read with a key that could also write, because it hands the key to nobody; an
/// upload needs the [`Writer`], which is only there when this run may write. `Err` says why this run has no shared cache.
pub fn for_one_command(env: &Env, now: OffsetDateTime) -> Result<(Target, Credential, Result<Writer, String>), String> {
    let backend = backend(env)?;
    let (target, what) = (target(env, backend)?, backend.credential_name());
    let credential = credential(env, backend).ok_or_else(|| format!("no {what} configured"))?;
    if credential.expired(now) {
        return Err(format!("{what} expired"));
    }
    let writer = Writer::for_trusted_ci(env.get("TT_CACHE_WRITE") == Some("1"), &ci_run(env), &credential).map_err(|why| match why {
        NotAWriter::NotAsked => "TT_CACHE_WRITE is not 1".to_owned(),
        NotAWriter::NotTrusted => format!("TT_CACHE_WRITE=1 ignored: {why}"),
        NotAWriter::ReadOnlyCredential => format!("the {what} is read-only"),
    });
    Ok((target, credential, writer))
}

/// For the cache service. `Err` says why this run has no shared cache.
pub fn decide(env: &Env, now: OffsetDateTime) -> Result<Access, String> {
    let backend = backend(env)?;
    let target = target(env, backend)?;
    let what = backend.credential_name();
    let mut credential = credential(env, backend).ok_or_else(|| format!("no {what} configured"))?;
    let (writer, note) = match Writer::for_trusted_ci(env.get("TT_CACHE_WRITE") == Some("1"), &ci_run(env), &credential) {
        Ok(writer) => (Some(writer), None),
        Err(NotAWriter::NotAsked) => (None, None),
        Err(why) => (None, Some(format!("TT_CACHE_WRITE=1 ignored: {why}"))),
    };
    // a service that does not write never holds a key that could
    if writer.is_none() && credential.can_write() {
        let hint = match backend {
            Backend::Azure => "TT_CACHE_SAS_RO[_FILE]",
            Backend::S3 => "TT_CACHE_S3_CREDENTIALS_RO[_FILE]",
        };
        credential = read_only_credential(env, backend)
            .filter(|c| !c.can_write())
            .ok_or_else(|| format!("only a read-write {what} available and writes not enabled; no read-only {what} ({hint})"))?;
    }
    if credential.expired(now) {
        return Err(format!("{what} expired"));
    }
    Ok(Access { target, credential, writer, note })
}

fn target(env: &Env, backend: Backend) -> Result<Target, String> {
    match backend {
        Backend::Azure => {
            let endpoint = env
                .owned("TT_CACHE_AZURE_BLOB_ENDPOINT")
                .or_else(|| env.get("TT_CACHE_AZURE_ACCOUNT").map(|account| format!("https://{account}.blob.core.windows.net")))
                .ok_or("set TT_CACHE_AZURE_ACCOUNT or TT_CACHE_AZURE_BLOB_ENDPOINT to enable the remote cache")?;
            Target::azure(&endpoint, env.get("TT_CACHE_AZURE_CONTAINER").unwrap_or("cache")).map_err(|e| format!("azure: {e}"))
        }
        Backend::S3 => {
            let bucket = env.get("TT_CACHE_S3_BUCKET").ok_or("s3: TT_CACHE_S3_BUCKET is missing")?;
            Target::s3(env.get("TT_CACHE_S3_ENDPOINT"), bucket, env.get("TT_CACHE_S3_REGION"), env.get("AWS_REGION")).map_err(|e| format!("s3: {e}"))
        }
    }
}

/// The value wins over the file.
fn text(env: &Env, value: &str, file: &str) -> Option<String> {
    env.owned(value).or_else(|| read(&env.path(file)?))
}

fn read(file: &Path) -> Option<String> {
    fs::read_to_string(file).ok()
}

fn sas(text: &str) -> Option<Credential> {
    Sas::parse(text).map(Credential::Sas)
}

fn access_key(text: &str) -> Option<Credential> {
    AccessKey::parse(text).map(Credential::AccessKey)
}

fn credential(env: &Env, backend: Backend) -> Option<Credential> {
    match backend {
        Backend::Azure => sas(&text(env, "TT_CACHE_AZURE_SAS", "TT_CACHE_AZURE_SAS_FILE")?),
        Backend::S3 => {
            if env.get("TT_CACHE_S3_CREDENTIALS").or(env.get("TT_CACHE_S3_CREDENTIALS_FILE")).is_some() {
                return access_key(&text(env, "TT_CACHE_S3_CREDENTIALS", "TT_CACHE_S3_CREDENTIALS_FILE")?);
            }
            // the job's own AWS_* count in CI only, where a role login puts them: a developer's shell often holds keys for other work
            let in_ci = env.get("TF_BUILD").or(env.get("GITHUB_ACTIONS")).is_some();
            if in_ci && env.get("AWS_ACCESS_KEY_ID").is_some() {
                let names = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_CREDENTIAL_EXPIRATION", "TT_CACHE_S3_ACCESS"];
                let lines: String = names.iter().filter_map(|name| Some(format!("{name}={}\n", env.get(name)?))).collect();
                return access_key(&lines);
            }
            access_key(&read(&developer_key(env))?)
        }
    }
}

fn read_only_credential(env: &Env, backend: Backend) -> Option<Credential> {
    match backend {
        Backend::Azure => {
            let developer = || read(&env.path("TT_CACHE_DEV_SAS_FILE").unwrap_or_else(|| env.config_file("dev.sas")));
            let given = env.get("TT_CACHE_SAS_RO").or(env.get("TT_CACHE_SAS_RO_FILE")).is_some();
            sas(&if given { text(env, "TT_CACHE_SAS_RO", "TT_CACHE_SAS_RO_FILE") } else { developer() }?)
        }
        Backend::S3 => {
            let given = env.get("TT_CACHE_S3_CREDENTIALS_RO").or(env.get("TT_CACHE_S3_CREDENTIALS_RO_FILE")).is_some();
            access_key(&if given { text(env, "TT_CACHE_S3_CREDENTIALS_RO", "TT_CACHE_S3_CREDENTIALS_RO_FILE") } else { read(&developer_key(env)) }?)
        }
    }
}

fn developer_key(env: &Env) -> std::path::PathBuf {
    env.path("TT_CACHE_S3_DEV_FILE").unwrap_or_else(|| env.config_file("dev.s3"))
}

fn ci_run(env: &Env) -> CiRun {
    CiRun {
        azure_pipelines: env.owned("TF_BUILD"),
        azure_build_reason: env.owned("BUILD_REASON"),
        azure_pull_request_id: env.owned("SYSTEM_PULLREQUEST_PULLREQUESTID"),
        azure_is_fork: env.owned("SYSTEM_PULLREQUEST_ISFORK"),
        github_actions: env.owned("GITHUB_ACTIONS"),
        github_event_name: env.owned("GITHUB_EVENT_NAME"),
        github_event: env.path("GITHUB_EVENT_PATH").and_then(|file| read(&file)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT: (&str, &str) = ("TT_CACHE_AZURE_ACCOUNT", "acc");
    const WRITES: (&str, &str) = ("TT_CACHE_AZURE_SAS", "sp=racwl&sig=rw");
    const READS: (&str, &str) = ("TT_CACHE_SAS_RO", "sp=rl&sig=ro");
    const ASKED: (&str, &str) = ("TT_CACHE_WRITE", "1");
    const CI: (&str, &str) = ("TF_BUILD", "True");

    fn run(pairs: &[(&str, &str)]) -> Result<Access, String> {
        decide(&Env::of(pairs), OffsetDateTime::now_utc())
    }

    #[test]
    fn a_trusted_ci_run_writes() {
        let access = run(&[ACCOUNT, WRITES, READS, ASKED, CI]).unwrap();
        assert!(access.writer.is_some() && access.credential.can_write());
    }

    #[test]
    fn everyone_else_gets_the_read_only_key() {
        for pairs in [&[ACCOUNT, WRITES, READS][..], &[ACCOUNT, WRITES, READS, ASKED], &[ACCOUNT, WRITES, READS, CI]] {
            let access = run(pairs).unwrap();
            assert!(access.writer.is_none() && !access.credential.can_write());
        }
        assert!(run(&[ACCOUNT, WRITES, READS, ASKED]).unwrap().note.unwrap().contains("trusted CI"));
    }

    #[test]
    fn one_command_reads_with_any_key_and_writes_like_the_service() {
        let one = |pairs: &[_]| for_one_command(&Env::of(pairs), OffsetDateTime::now_utc());
        assert!(one(&[ACCOUNT, WRITES, ASKED, CI]).unwrap().2.is_ok());
        for (pairs, why) in [
            (&[ACCOUNT, WRITES, CI][..], "TT_CACHE_WRITE is not 1"),
            (&[ACCOUNT, WRITES, ASKED], "trusted CI"),
            (&[ACCOUNT, ("TT_CACHE_AZURE_SAS", "sp=rl&sig=ro"), ASKED, CI], "read-only"),
        ] {
            let error = one(pairs).unwrap().2.unwrap_err();
            assert!(error.contains(why), "{error}");
        }
        assert!(one(&[ACCOUNT, ("TT_CACHE_AZURE_SAS", "sp=rl&se=2020-01-01&sig=x")]).err().unwrap().contains("expired"));
    }

    #[test]
    fn no_cache_rather_than_a_wrong_one() {
        for (pairs, why) in [
            (&[ACCOUNT, WRITES][..], "no read-only SAS"),
            (&[ACCOUNT, WRITES, ("TT_CACHE_SAS_RO", "sp=rw&sig=x")], "no read-only SAS"),
            (&[ACCOUNT], "no SAS configured"),
            (&[WRITES, READS], "TT_CACHE_AZURE_ACCOUNT"),
            (&[ACCOUNT, ("TT_CACHE_AZURE_SAS", "sp=rl&se=2020-01-01&sig=x")], "expired"),
            (&[("TT_CACHE_BACKEND", "gcs"), WRITES], "unknown TT_CACHE_BACKEND"),
            (&[("TT_CACHE_BACKEND", "s3"), WRITES], "TT_CACHE_S3_BUCKET"),
        ] {
            let error = run(pairs).err().unwrap();
            assert!(error.contains(why), "{error}");
        }
    }

    #[test]
    fn a_developers_own_aws_keys_are_left_alone() {
        let keys = [("TT_CACHE_BACKEND", "s3"), ("TT_CACHE_S3_BUCKET", "cache"), ("AWS_ACCESS_KEY_ID", "AK"), ("AWS_SECRET_ACCESS_KEY", "s")];
        assert!(run(&keys).err().unwrap().contains("no S3 credential"));
        let ci: Vec<_> = keys.into_iter().chain([("TT_CACHE_S3_ACCESS", "ro"), ("GITHUB_ACTIONS", "true")]).collect();
        assert!(run(&ci).is_ok());
    }
}
