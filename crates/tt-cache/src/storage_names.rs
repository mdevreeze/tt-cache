//! The settings that are the same for every storage, turned into the ones of each provider. `tt-cache/storage-names.sh` does the same
//! for the scripts and explains the names: change both.

use crate::env::Env;

/// Without `TT_CACHE_STORAGE_URL` the settings stay as they are.
pub fn translate(env: Env) -> Env {
    let mut out = env.clone();
    let env = &env;
    let Some(url) = one_line(env, "TT_CACHE_STORAGE_URL") else { return out };
    let url = url.trim_end_matches('/');
    let (endpoint, bucket) = match url.rsplit_once('/') {
        Some((endpoint, bucket)) if endpoint.split_once("://").is_some_and(|(_, host)| !host.is_empty()) => (endpoint, bucket),
        _ => (url, ""),
    };
    let host = endpoint.split_once("://").map_or(endpoint, |(_, rest)| rest).split('/').next().unwrap_or_default();
    let guess = if host.ends_with(".blob.core.windows.net") { "azure" } else { "s3" };
    let backend = env.owned("TT_CACHE_BACKEND").unwrap_or_else(|| guess.to_owned());

    let key = |id: &str, secret: &str| Some((one_line(env, id).unwrap_or_default(), one_line(env, secret)?));
    let read = key("TT_CACHE_STORAGE_READ_KEY_ID", "TT_CACHE_STORAGE_READ_KEY_SECRET");
    let write = key("TT_CACHE_STORAGE_KEY_ID", "TT_CACHE_STORAGE_KEY_SECRET");
    // a reader has only the read key
    let (main, access) = if write.is_some() { (&write, "rw") } else { (&read, "ro") };

    if backend == "azure" {
        out.set("TT_CACHE_AZURE_BLOB_ENDPOINT", endpoint);
        out.set("TT_CACHE_AZURE_CONTAINER", bucket);
        for (name, key) in [("TT_CACHE_AZURE_SAS", main), ("TT_CACHE_SAS_RO", &read)] {
            if let Some((_, sas)) = key {
                out.set(name, sas);
            }
        }
    } else if backend == "s3" {
        out.set("TT_CACHE_S3_ENDPOINT", endpoint);
        out.set("TT_CACHE_S3_BUCKET", bucket);
        if let Some(region) = env.get("TT_CACHE_STORAGE_REGION") {
            out.set("TT_CACHE_S3_REGION", region);
        }
        for (name, key, access) in [("TT_CACHE_S3_CREDENTIALS", main, access), ("TT_CACHE_S3_CREDENTIALS_RO", &read, "ro")] {
            if let Some((id, secret)) = key {
                out.set(name, &format!("AWS_ACCESS_KEY_ID={id}\nAWS_SECRET_ACCESS_KEY={secret}\nTT_CACHE_S3_ACCESS={access}"));
            }
        }
    }
    out.set("TT_CACHE_BACKEND", &backend);
    out
}

/// The S3 form has a setting per line, so a value must not bring lines of its own.
fn one_line(env: &Env, name: &str) -> Option<String> {
    let value: String = env.get(name)?.chars().filter(|c| !c.is_whitespace()).collect();
    (!value.is_empty()).then_some(value)
}
