//! sccache's door, over a real connection and with storage in memory.

use std::sync::Arc;

use reqwest::{Client, Method};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tt_cache_model::{Secret, WritesFrom};
use tt_cache_service::{Patience, Settings, Shared, serve};
use tt_cache_storage::{CiRun, Credential, Sas, Storage, Writer};

struct Door {
    url: String,
    _spool: TempDir,
}

impl Door {
    async fn open(writer: Option<Writer>) -> Self {
        let spool = TempDir::new().unwrap();
        let (turbo_token, dotnet_token, sccache_token) = (Secret::new("turbo"), Secret::new("dotnet"), Secret::new("sccache"));
        let settings = Settings {
            turbo_token,
            dotnet_token,
            sccache_token,
            writer,
            spool_dir: spool.path().to_owned(),
            max_upload: 1 << 20,
            patience: Patience::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/sccache", listener.local_addr().unwrap());
        tokio::spawn(serve(listener, Arc::new(Shared::new(settings, Storage::in_memory(), |_| {})), std::future::pending()));
        Self { url, _spool: spool }
    }

    async fn ask(&self, method: Method, path: &str, token: &str) -> (u16, String) {
        let answer = Client::new().request(method, format!("{}/{path}", self.url)).bearer_auth(token).body("entry").send().await.unwrap();
        (answer.status().as_u16(), answer.text().await.unwrap())
    }
}

fn entry() -> String {
    format!("a/b/c/abc{}", "0".repeat(61))
}

#[tokio::test]
async fn a_writer_stores_what_a_later_compile_reads() {
    let ci = CiRun { azure_pipelines: Some("True".into()), ..CiRun::default() };
    let writer = Writer::for_trusted_ci(Some(WritesFrom::AnyBranch), &ci, &Credential::Sas(Sas::parse("sp=racwl&sig=x").unwrap())).unwrap();
    let door = Door::open(Some(writer)).await;
    assert_eq!(door.ask(Method::PUT, ".sccache_check", "sccache").await.0, 200);
    assert_eq!(door.ask(Method::GET, ".sccache_check", "sccache").await.0, 404, "nothing is stored for the check");
    assert_eq!(door.ask(Method::GET, &entry(), "sccache").await.0, 404);
    assert_eq!(door.ask(Method::PUT, &entry(), "sccache").await.0, 200);
    assert_eq!(door.ask(Method::GET, &entry(), "sccache").await, (200, "entry".to_owned()));
    for bad in [entry().replace("a/b/c", "a/b/d"), "a/b/c/abc".to_owned(), "a/b/c/..%2F..%2Fturbo".to_owned(), "turbo".to_owned()] {
        assert_eq!(door.ask(Method::PUT, &bad, "sccache").await.0, 404, "{bad}");
    }
    for token in ["turbo", "dotnet", ""] {
        assert_eq!(door.ask(Method::GET, &entry(), token).await.0, 401, "a token opens one door");
    }
}

#[tokio::test]
async fn a_reader_stores_nothing() {
    let door = Door::open(None).await;
    assert_eq!(door.ask(Method::PUT, ".sccache_check", "sccache").await.0, 403);
    assert_eq!(door.ask(Method::PUT, &entry(), "sccache").await.0, 403);
    assert_eq!(door.ask(Method::GET, &entry(), "sccache").await.0, 404);
}
