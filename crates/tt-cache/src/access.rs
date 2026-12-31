//! Which storage this run uses, and what it may do there.

use std::fs;

use time::OffsetDateTime;
use tt_cache_model::WritesFrom;
use tt_cache_storage::{CiRun, Credential, NotAWriter, Target, Writer};

use crate::{env::Env, storage_settings::StorageSettings};

const NO_KEY: &str = "no storage key configured";
const EXPIRED: &str = "the storage key expired";

pub struct Access {
    pub target: Target,
    pub credential: Credential,
    pub writer: Option<Writer>,
    /// Set when the run asked to write and may not.
    pub note: Option<String>,
}

/// For one command that reads or writes and then ends. It may read with a key that could also write, because it hands the key to nobody; an
/// upload needs the [`Writer`], which is only there when this run may write. `Err` says why this run has no shared cache.
pub fn for_one_command(env: &Env, now: OffsetDateTime) -> Result<(Target, Credential, Result<Writer, String>), String> {
    let StorageSettings { target, key, .. } = StorageSettings::read(env)?;
    let credential = key.ok_or(NO_KEY)?;
    if credential.expired(now) {
        return Err(EXPIRED.to_owned());
    }
    let setting = env.get("TT_CACHE_WRITE").unwrap_or_default();
    let writer = Writer::for_trusted_ci(WritesFrom::parse(Some(setting)), &ci_run(env), &credential).map_err(|why| match why {
        NotAWriter::NotAsked => "TT_CACHE_WRITE is not 1 or protected".to_owned(),
        NotAWriter::ReadOnlyCredential => "the storage key is read-only".to_owned(),
        NotAWriter::NotTrusted | NotAWriter::NotProtected => format!("TT_CACHE_WRITE={setting} ignored: {why}"),
    });
    Ok((target, credential, writer))
}

/// For the cache service. `Err` says why this run has no shared cache.
pub fn decide(env: &Env, now: OffsetDateTime) -> Result<Access, String> {
    let StorageSettings { target, key, read_key } = StorageSettings::read(env)?;
    let mut credential = key.ok_or(NO_KEY)?;
    let setting = env.get("TT_CACHE_WRITE").unwrap_or_default();
    let (writer, note) = match Writer::for_trusted_ci(WritesFrom::parse(Some(setting)), &ci_run(env), &credential) {
        Ok(writer) => (Some(writer), None),
        Err(NotAWriter::NotAsked) => (None, None),
        Err(why) => (None, Some(format!("TT_CACHE_WRITE={setting} ignored: {why}"))),
    };
    // a service that does not write never holds a key that could
    if writer.is_none() && credential.can_write() {
        credential = read_key
            .filter(|key| !key.can_write())
            .ok_or("only a read-write storage key available and writes not enabled; no read-only key (TT_CACHE_STORAGE_READ_KEY_SECRET)")?;
    }
    if credential.expired(now) {
        return Err(EXPIRED.to_owned());
    }
    Ok(Access { target, credential, writer, note })
}

fn ci_run(env: &Env) -> CiRun {
    CiRun {
        azure_pipelines: env.owned("TF_BUILD"),
        azure_build_reason: env.owned("BUILD_REASON"),
        azure_pull_request_id: env.owned("SYSTEM_PULLREQUEST_PULLREQUESTID"),
        azure_is_fork: env.owned("SYSTEM_PULLREQUEST_ISFORK"),
        github_actions: env.owned("GITHUB_ACTIONS"),
        github_event_name: env.owned("GITHUB_EVENT_NAME"),
        github_ref_type: env.owned("GITHUB_REF_TYPE"),
        github_ref_protected: env.owned("GITHUB_REF_PROTECTED"),
        github_event: env.path("GITHUB_EVENT_PATH").and_then(|file| fs::read_to_string(file).ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Never the settings file of whoever runs the test.
    const NO_FILE: (&str, &str) = ("TT_CACHE_STORAGE_FILE", "/nonexistent");
    const AZURE: (&str, &str) = ("TT_CACHE_STORAGE_URL", "https://acc.blob.core.windows.net/cache");
    const WRITES: (&str, &str) = ("TT_CACHE_STORAGE_KEY_SECRET", "sp=racwl&sig=rw");
    const READS: (&str, &str) = ("TT_CACHE_STORAGE_READ_KEY_SECRET", "sp=rl&sig=ro");
    const R2: (&str, &str) = ("TT_CACHE_STORAGE_URL", "https://abc.r2.cloudflarestorage.com/cache/");
    const KEY: [(&str, &str); 2] = [("TT_CACHE_STORAGE_KEY_ID", "AK"), ("TT_CACHE_STORAGE_KEY_SECRET", "s\n")];
    const READ_KEY: [(&str, &str); 2] = [("TT_CACHE_STORAGE_READ_KEY_ID", "RK"), ("TT_CACHE_STORAGE_READ_KEY_SECRET", "r")];
    const ASKED: (&str, &str) = ("TT_CACHE_WRITE", "1");
    const CI: (&str, &str) = ("TF_BUILD", "True");

    fn run(pairs: &[(&str, &str)]) -> Result<Access, String> {
        decide(&Env::of(&[&[NO_FILE], pairs].concat()), OffsetDateTime::now_utc())
    }

    #[test]
    fn a_trusted_ci_run_writes() {
        for pairs in [&[AZURE, WRITES, READS, ASKED, CI][..], &[R2, KEY[0], KEY[1], ASKED, CI]] {
            let access = run(pairs).unwrap();
            assert!(access.writer.is_some() && access.credential.can_write());
        }
    }

    #[test]
    fn everyone_else_gets_the_read_only_key() {
        for pairs in [
            &[AZURE, WRITES, READS][..],
            &[AZURE, WRITES, READS, ASKED],
            &[AZURE, WRITES, READS, CI],
            &[AZURE, READS, ASKED, CI],
            &[R2, KEY[0], KEY[1], READ_KEY[0], READ_KEY[1]],
            &[R2, READ_KEY[0], READ_KEY[1], ASKED, CI],
        ] {
            let access = run(pairs).unwrap();
            assert!(access.writer.is_none() && !access.credential.can_write());
        }
        assert!(run(&[AZURE, WRITES, READS, ASKED]).unwrap().note.unwrap().contains("trusted CI"));
    }

    #[test]
    fn a_branch_without_protection_reads_when_only_protected_ones_write() {
        let github = |protected| [("GITHUB_ACTIONS", "true"), ("GITHUB_EVENT_NAME", "push"), ("GITHUB_REF_TYPE", "branch"), ("GITHUB_REF_PROTECTED", protected)];
        let only_protected = [R2, KEY[0], KEY[1], READ_KEY[0], READ_KEY[1], ("TT_CACHE_WRITE", "protected")];
        assert!(run(&[&only_protected[..], &github("true")].concat()).unwrap().writer.is_some());
        let access = run(&[&only_protected[..], &github("false")].concat()).unwrap();
        assert!(access.writer.is_none() && !access.credential.can_write());
        let note = access.note.unwrap();
        assert!(note.contains("TT_CACHE_WRITE=protected ignored") && note.contains("protected branch"), "{note}");
    }

    #[test]
    fn one_command_reads_with_any_key_and_writes_like_the_service() {
        let one = |pairs: &[_]| for_one_command(&Env::of(&[&[NO_FILE], pairs].concat()), OffsetDateTime::now_utc());
        assert!(one(&[AZURE, WRITES, ASKED, CI]).unwrap().2.is_ok());
        for (pairs, why) in [
            (&[AZURE, WRITES, CI][..], "TT_CACHE_WRITE is not 1"),
            (&[AZURE, WRITES, ASKED], "trusted CI"),
            (&[AZURE, READS, ASKED, CI], "read-only"),
        ] {
            let error = one(pairs).unwrap().2.unwrap_err();
            assert!(error.contains(why), "{error}");
        }
        assert!(one(&[AZURE, ("TT_CACHE_STORAGE_KEY_SECRET", "sp=rl&se=2020-01-01&sig=x")]).err().unwrap().contains("expired"));
    }

    #[test]
    fn no_cache_rather_than_a_wrong_one() {
        let expired = ("TT_CACHE_STORAGE_READ_KEY_EXPIRES", "2020-01-01T00:00:00Z");
        for (pairs, why) in [
            (&[AZURE, WRITES][..], "no read-only key"),
            (&[AZURE, WRITES, ("TT_CACHE_STORAGE_READ_KEY_SECRET", "sp=rw&sig=x")], "no read-only key"),
            (&[R2, KEY[0], KEY[1]], "no read-only key"),
            (&[AZURE], "no storage key"),
            (&[R2, KEY[1], ASKED, CI], "no storage key"),
            (&[WRITES, READS], "set TT_CACHE_STORAGE_URL"),
            (&[AZURE, ("TT_CACHE_STORAGE_READ_KEY_SECRET", "sp=rl&se=2020-01-01&sig=x")], "expired"),
            (&[R2, READ_KEY[0], READ_KEY[1], expired], "expired"),
            (&[AZURE, READS, ("TT_CACHE_STORAGE_PROVIDER", "gcs")], "TT_CACHE_STORAGE_PROVIDER"),
        ] {
            let error = run(pairs).err().unwrap();
            assert!(error.contains(why), "{error}");
        }
    }

    #[test]
    fn a_settings_file_counts_for_its_own_storage_only() {
        let path = std::env::temp_dir().join(format!("tt-cache-settings-{}", std::process::id()));
        fs::write(&path, format!("{}={}\n{}={}\n", AZURE.0, AZURE.1, READS.0, READS.1)).unwrap();
        let file = ("TT_CACHE_STORAGE_FILE", path.to_str().unwrap());
        let from_file = run(&[file]).map(|access| access.target);
        let same_storage = run(&[file, AZURE, WRITES, ASKED]).map(|access| access.credential.can_write());
        let other_storage = run(&[file, ("TT_CACHE_STORAGE_URL", "https://other.blob.core.windows.net/cache")]).err();
        fs::remove_file(&path).unwrap();
        assert_eq!(from_file, Ok(Target::azure("https://acc.blob.core.windows.net", "cache").unwrap()));
        assert_eq!(same_storage, Ok(false));
        assert!(other_storage.unwrap().contains("no storage key"));
    }
}
