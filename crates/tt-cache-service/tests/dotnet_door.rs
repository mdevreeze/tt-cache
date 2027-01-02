//! The .NET door, over a real connection and with storage in memory.

use std::sync::Arc;

use reqwest::{Client, Method};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tt_cache_model::{Digest, ObjectName, Secret, WritesFrom};
use tt_cache_service::{Patience, Settings, Shared, serve};
use tt_cache_storage::{CiRun, Credential, Sas, Storage, Stored, Writer};

#[tokio::test]
async fn build_processes_read_and_never_write() {
    let ci = CiRun { azure_pipelines: Some("True".into()), ..CiRun::default() };
    let writer = Writer::for_trusted_ci(Some(WritesFrom::AnyBranch), &ci, &Credential::Sas(Sas::parse("sp=racwl&sig=x").unwrap())).unwrap();
    let (key, storage, dir) = (Digest::from_bytes([0xab; 32]), Storage::in_memory(), TempDir::new().unwrap());
    let file = dir.path().join("entry");
    std::fs::write(&file, "entry").unwrap();
    storage.put(&writer, &ObjectName::dotnet(&key), &file, &Stored { size: 5, digest: None }).await.unwrap();

    let (turbo_token, dotnet_token, sccache_token) = (Secret::new("turbo"), Secret::new("dotnet"), Secret::new("sccache"));
    let settings = Settings {
        turbo_token,
        dotnet_token,
        sccache_token,
        writer: Some(writer),
        spool_dir: dir.path().to_owned(),
        max_upload: 1 << 20,
        patience: Patience::default(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(serve(listener, Arc::new(Shared::new(settings, storage, |_| {})), std::future::pending()));

    let ask = async |method: Method, path: &str, token: &str| {
        let answer = Client::new().request(method, format!("{url}/{path}")).bearer_auth(token).body("x").send().await.unwrap();
        (answer.status().as_u16(), answer.text().await.unwrap())
    };
    let entry = format!("dotnet/{key}");
    assert_eq!(ask(Method::GET, &entry, "dotnet").await, (200, "entry".to_owned()));
    assert_eq!(ask(Method::PUT, &entry, "dotnet").await.0, 405);
    assert_eq!(ask(Method::GET, &format!("dotnet/{}", "0".repeat(64)), "dotnet").await.0, 404);
    assert_eq!(ask(Method::GET, "dotnet/..%2Fturbo%2F00", "dotnet").await.0, 404);
    // a token opens one door
    assert_eq!(ask(Method::GET, &entry, "turbo").await.0, 401);
    assert_eq!(ask(Method::PUT, "v8/artifacts/00", "dotnet").await.0, 401);
}
