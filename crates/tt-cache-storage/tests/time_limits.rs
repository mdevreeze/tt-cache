//! When a transfer counts as stuck, against a server that can be slow on purpose.

use std::time::Duration;

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tt_cache_model::{ObjectName, TurboHash, WritesFrom};
use tt_cache_storage::{CiRun, Credential, Limits, Sas, Storage, StorageError, Stored, Target, Writer};

const IDLE: Duration = Duration::from_millis(400);

/// Accepts one connection and lets `serve` answer it.
async fn storage<F: Future<Output = ()> + Send>(serve: impl FnOnce(TcpStream) -> F + Send + 'static) -> Storage {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target::azure(&format!("http://{}", listener.local_addr().unwrap()), "cache").unwrap();
    tokio::spawn(async move { serve(listener.accept().await.unwrap().0).await });
    let credential = Credential::Sas(Sas::parse("sp=racwl&sig=x").unwrap());
    Storage::remote(target, credential, Limits { idle: IDLE, ..Limits::default() }).unwrap()
}

async fn put(storage: &Storage, size: usize) -> Result<(), StorageError> {
    let ci = CiRun { azure_pipelines: Some("True".into()), ..CiRun::default() };
    let writer = Writer::for_trusted_ci(Some(WritesFrom::AnyBranch), &ci, &Credential::Sas(Sas::parse("sp=racwl&sig=x").unwrap())).unwrap();
    let file = std::env::temp_dir().join(format!("tt-cache-time-limits-{}-{size}", std::process::id()));
    std::fs::write(&file, vec![7; size]).unwrap();
    let name = ObjectName::turbo(&TurboHash::parse("ab").unwrap());
    let result = storage.put(&writer, &name, &file, &Stored { size: size as u64, digest: None }).await;
    std::fs::remove_file(file).unwrap();
    result
}

#[tokio::test]
async fn an_upload_may_take_longer_than_the_limit_as_long_as_it_moves() {
    const SIZE: usize = 24 << 20;
    let storage = storage(async |mut connection| {
        let (mut seen, mut buffer) = (0, vec![0; 1 << 20]);
        while seen < SIZE {
            seen += connection.read(&mut buffer).await.unwrap();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        connection.write_all(b"HTTP/1.1 201 Created\r\ncontent-length: 0\r\n\r\n").await.unwrap();
        tokio::time::sleep(IDLE).await;
    })
    .await;
    let start = std::time::Instant::now();
    assert_eq!(put(&storage, SIZE).await, Ok(()));
    assert!(start.elapsed() > IDLE, "the server was too fast to prove anything");
}

#[tokio::test]
async fn an_upload_that_stops_moving_is_given_up() {
    let storage = storage(async |connection| {
        tokio::time::sleep(IDLE * 20).await;
        drop(connection);
    })
    .await;
    let start = std::time::Instant::now();
    assert_eq!(put(&storage, 64 << 20).await, Err(StorageError::Unreachable("timeout")));
    assert!(start.elapsed() < IDLE * 5);
}
