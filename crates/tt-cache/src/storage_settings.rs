//! The `TT_CACHE_STORAGE_*` settings, the same for every provider. `tt-cache/lib.sh` reads them for the scripts: change both.

use std::fs;

use tt_cache_storage::{AccessKey, Credential, Sas, Target};

use crate::env::Env;

pub struct StorageSettings {
    pub target: Target,
    /// The key that may write, or the read-only one when that is all there is.
    pub key: Option<Credential>,
    pub read_key: Option<Credential>,
}

impl StorageSettings {
    /// `Err` says why there is no shared storage.
    pub fn read(env: &Env) -> Result<Self, String> {
        let file = file(env);
        let any = |name: &str| one_line(env, name).or_else(|| one_line(&file, name));
        let url = any("TT_CACHE_STORAGE_URL").ok_or("set TT_CACHE_STORAGE_URL to enable the remote cache")?;
        let target = Target::parse(&url, any("TT_CACHE_STORAGE_PROVIDER").as_deref(), any("TT_CACHE_STORAGE_REGION").as_deref())
            .map_err(|why| format!("wrong storage settings: {why}"))?;
        // a key comes whole from one place, so that half of one never meets half of another
        let key = |prefix: &str, read_only: bool| {
            let secret = format!("{prefix}_SECRET");
            let from = if one_line(env, &secret).is_some() { env } else { &file };
            one_line(from, &secret).map(|secret| credential(&target, from, prefix, &secret, read_only))
        };
        let read_key = key("TT_CACHE_STORAGE_READ_KEY", true);
        let key = key("TT_CACHE_STORAGE_KEY", false).or_else(|| read_key.clone());
        Ok(Self { key: key.flatten(), read_key: read_key.flatten(), target })
    }
}

fn credential(target: &Target, from: &Env, prefix: &str, secret: &str, read_only: bool) -> Option<Credential> {
    match target {
        Target::Azure { .. } => Sas::parse(secret).map(Credential::Sas),
        Target::S3 { .. } => {
            let more = |name: &str| one_line(from, &format!("{prefix}_{name}"));
            AccessKey::new(&more("ID")?, secret, more("TOKEN").as_deref(), more("EXPIRES").as_deref(), read_only).map(Credential::AccessKey)
        }
    }
}

/// The settings that `tt-cache/login.sh` stores, or that a job writes itself. They belong to the storage they name: when the environment names
/// another one, the file does not count, and its key goes nowhere.
fn file(env: &Env) -> Env {
    let path = env.path("TT_CACHE_STORAGE_FILE").unwrap_or_else(|| env.config_file("storage"));
    let file = Env::from_lines(&fs::read_to_string(path).unwrap_or_default());
    let url = |env: &Env| one_line(env, "TT_CACHE_STORAGE_URL").map(|url| url.trim_end_matches('/').to_owned());
    match (url(env), url(&file)) {
        (Some(ours), Some(theirs)) if ours != theirs => Env::default(),
        _ => file,
    }
}

/// A pasted value often brings a line break.
fn one_line(env: &Env, name: &str) -> Option<String> {
    let value: String = env.get(name)?.chars().filter(|c| !c.is_whitespace()).collect();
    (!value.is_empty()).then_some(value)
}
