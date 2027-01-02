//! The Turborepo door, over a real connection and with storage in memory.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use reqwest::{Client, Method, StatusCode};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};
use tt_cache_model::{Digest, ObjectName, Secret, TurboHash, WritesFrom};
use tt_cache_service::{Counts, Event, Patience, Settings, Shared, serve};
use tt_cache_storage::{CiRun, Credential, Limits, Sas, Storage, Stored, Target, Writer};

const TOKEN: &str = "run-token";
const HASH: &str = "00c0ffee";

struct Service {
    url: String,
    shared: Arc<Shared>,
    events: Arc<Mutex<Vec<Event>>>,
    spool: TempDir,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<std::io::Result<()>>,
}

fn writer() -> Writer {
    let ci = CiRun { azure_pipelines: Some("True".into()), ..CiRun::default() };
    Writer::for_trusted_ci(Some(WritesFrom::AnyBranch), &ci, &Credential::Sas(Sas::parse("sp=racwl&sig=x").unwrap())).unwrap()
}

impl Service {
    async fn start(storage: Storage, writer: Option<Writer>) -> Self {
        let (events, spool) = (Arc::new(Mutex::new(Vec::new())), TempDir::new().unwrap());
        let (turbo_token, dotnet_token, sccache_token) = (Secret::new(TOKEN), Secret::new("dotnet"), Secret::new("sccache"));
        let settings = Settings {
            turbo_token,
            dotnet_token,
            sccache_token,
            writer,
            spool_dir: spool.path().to_owned(),
            max_upload: 1 << 20,
            patience: Patience::default(),
        };
        let log = events.clone();
        let shared = Arc::new(Shared::new(settings, storage, move |event| log.lock().unwrap().push(event)));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v8/artifacts", listener.local_addr().unwrap());
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(serve(listener, shared.clone(), async {
            let _ = stopped.await;
        }));
        Self { url, shared, events, spool, stop: Some(stop), task }
    }

    async fn ask(&self, method: Method, path: &str, body: Vec<u8>) -> (StatusCode, Result<Vec<u8>, reqwest::Error>) {
        let answer = Client::new().request(method, format!("{}/{path}", self.url)).bearer_auth(TOKEN).body(body).send().await.unwrap();
        (answer.status(), answer.bytes().await.map(|b| b.to_vec()))
    }

    async fn status(&self, method: Method, path: &str) -> u16 {
        self.ask(method, path, Vec::new()).await.0.as_u16()
    }

    fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }
}

/// Storage that holds `bytes` with the size and checksum that `stored` claims.
async fn storage_with(bytes: &[u8], stored: Stored) -> Storage {
    let (storage, dir) = (Storage::in_memory(), TempDir::new().unwrap());
    let file = dir.path().join("object");
    std::fs::write(&file, bytes).unwrap();
    storage.put(&writer(), &ObjectName::turbo(&TurboHash::parse(HASH).unwrap()), &file, &stored).await.unwrap();
    storage
}

#[tokio::test]
async fn a_writer_stores_what_a_later_run_reads() {
    let service = Service::start(Storage::in_memory(), Some(writer())).await;
    let artifact: Vec<u8> = (0..300_000_u32).flat_map(|i| i.to_le_bytes()).take(700_000).collect();
    assert_eq!(service.status(Method::GET, HASH).await, 404);
    assert_eq!(service.ask(Method::PUT, &format!("{HASH}?slug=turbo"), artifact.clone()).await.0, 200);
    assert_eq!(service.ask(Method::HEAD, HASH, Vec::new()).await.0, 200);
    let (status, body) = service.ask(Method::GET, &format!("{HASH}?slug=turbo"), Vec::new()).await;
    assert_eq!((status.as_u16(), body.unwrap() == artifact), (200, true));
    assert_eq!(service.shared.counts(), Counts { hits: 1, misses: 1, uploads: 1, failures: 0 });
    assert_eq!(std::fs::read_dir(service.spool.path()).unwrap().count(), 0, "nothing stays in the spool");
}

#[tokio::test]
async fn an_empty_artifact_is_an_artifact() {
    let service = Service::start(Storage::in_memory(), Some(writer())).await;
    assert_eq!(service.status(Method::PUT, HASH).await, 200);
    let (status, body) = service.ask(Method::GET, HASH, Vec::new()).await;
    assert_eq!((status.as_u16(), body.unwrap().len()), (200, 0));
}

#[tokio::test]
async fn without_a_writer_every_upload_is_refused() {
    let service = Service::start(Storage::in_memory(), None).await;
    assert_eq!(service.ask(Method::PUT, HASH, b"x".to_vec()).await.0, 403);
    assert_eq!(service.status(Method::GET, HASH).await, 404);
}

#[tokio::test]
async fn only_the_run_itself_gets_in() {
    let service = Service::start(Storage::in_memory(), Some(writer())).await;
    for token in [None, Some("wrong"), Some("")] {
        for (method, path) in [(Method::GET, "status"), (Method::GET, HASH), (Method::PUT, HASH), (Method::POST, "events")] {
            let mut request = Client::new().request(method.clone(), format!("{}/{path}", service.url));
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            assert_eq!(request.send().await.unwrap().status(), 401, "{method} {path} {token:?}");
        }
    }
}

#[tokio::test]
async fn only_artifact_names_are_looked_up() {
    let service = Service::start(Storage::in_memory(), Some(writer())).await;
    assert_eq!(service.status(Method::GET, "status").await, 200);
    assert_eq!(service.status(Method::POST, "events").await, 200);
    for path in ["xyz", "..%2Findex", "a/b", ""] {
        assert_eq!(service.status(Method::GET, path).await, 404, "{path}");
        assert_ne!(service.status(Method::PUT, path).await, 200, "{path}");
    }
}

#[tokio::test]
async fn an_upload_over_the_limit_is_refused() {
    let service = Service::start(Storage::in_memory(), Some(writer())).await;
    assert_eq!(service.ask(Method::PUT, HASH, vec![0; (1 << 20) + 1]).await.0, 413);
    assert_eq!(service.status(Method::GET, HASH).await, 404);
}

#[tokio::test]
async fn a_damaged_object_never_arrives_whole() {
    let good = Digest::parse(&"0".repeat(64)).unwrap();
    for stored in [Stored { size: 5, digest: Some(good) }, Stored { size: 9, digest: None }] {
        let service = Service::start(storage_with(b"hello", stored.clone()).await, None).await;
        // a small object is found out before the answer starts, a large one while it is under way
        let whole = async { Client::new().get(format!("{}/{HASH}", service.url)).bearer_auth(TOKEN).send().await?.bytes().await };
        assert!(whole.await.is_err(), "{stored:?}");
        assert_eq!(service.events(), [Event::Corrupt { name: format!("turbo/{HASH}") }]);
    }
}

#[tokio::test]
async fn an_object_of_an_older_version_has_no_checksum_and_still_counts() {
    let service = Service::start(storage_with(b"hello", Stored { size: 5, digest: None }).await, None).await;
    assert_eq!(service.ask(Method::GET, HASH, Vec::new()).await.1.unwrap(), b"hello");
}

#[tokio::test]
async fn after_two_failures_the_storage_is_left_alone() {
    // a port that nothing listens on
    let port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let target = Target::azure(&format!("http://127.0.0.1:{port}"), "cache").unwrap();
    let credential = Credential::Sas(Sas::parse("sp=racwl&sig=hush").unwrap());
    let service = Service::start(Storage::remote(target, credential, Limits::default()).unwrap(), Some(writer())).await;
    for expected in [502, 502, 404, 404] {
        assert_eq!(service.status(Method::GET, HASH).await, expected);
    }
    assert_eq!(service.status(Method::PUT, HASH).await, 503);
    let events = service.events();
    assert_eq!((events.len(), events.last()), (3, Some(&Event::StorageDown)));
    assert!(!format!("{events:?}").contains("hush"), "no credential in the log");
}

#[tokio::test]
async fn the_watch_notices_an_outage_that_no_tool_reported() {
    let port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let target = Target::azure(&format!("http://127.0.0.1:{port}"), "cache").unwrap();
    let storage = Storage::remote(target, Credential::Sas(Sas::parse("sp=rl&sig=x").unwrap()), Limits::default()).unwrap();
    let service = Service::start(storage, None).await;
    service.shared.watch(Duration::from_millis(10)).await;
    assert_eq!(service.events(), [Event::StorageDown]);
    assert_eq!(service.status(Method::GET, HASH).await, 404);
}

#[tokio::test]
async fn stops_when_told() {
    let mut service = Service::start(Storage::in_memory(), None).await;
    service.stop.take().unwrap().send(()).unwrap();
    service.task.await.unwrap().unwrap();
}
