//! Which folders come back, and what is left of one that cannot be used. With storage in memory.

use std::{fs, path::Path};

use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tt_cache_layers::{NotRestored, NotSaved, Restored, Room, restore, save};
use tt_cache_model::{Digest, LayersName, ObjectName, WritesFrom};
use tt_cache_storage::{CiRun, Credential, Sas, Storage, Stored, Writer};

const ROOM: Room = Room { max_bytes: 1 << 20, reserve: 0 };
const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

fn writer() -> Writer {
    let ci = CiRun { azure_pipelines: Some("True".into()), ..CiRun::default() };
    Writer::for_trusted_ci(Some(WritesFrom::AnyBranch), &ci, &Credential::Sas(Sas::parse("sp=racwl&sig=x").unwrap())).unwrap()
}

fn name(text: &str) -> LayersName {
    LayersName::parse(text).unwrap()
}

fn digest(bytes: &[u8]) -> Digest {
    Digest::from_bytes(Sha256::digest(bytes).into())
}

/// Writes a blob and returns how a list names it.
fn blob(layout: &Path, kind: &str, bytes: &[u8]) -> String {
    let (dir, digest) = (layout.join("blobs/sha256"), digest(bytes));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(digest.as_str()), bytes).unwrap();
    format!(r#"{{"mediaType":"{kind}","digest":"sha256:{digest}","size":{}}}"#, bytes.len())
}

/// Two layers, one of them named twice, and a configuration: four blobs with the manifest.
fn layout() -> TempDir {
    let dir = TempDir::new().unwrap();
    let (one, two, config) = (blob(dir.path(), "layer", b"one"), blob(dir.path(), "layer", b"second"), blob(dir.path(), "config", b"{}"));
    let manifest = blob(dir.path(), MANIFEST, format!(r#"{{"layers":[{one},{two},{one}],"config":{config}}}"#).as_bytes());
    fs::write(dir.path().join("index.json"), format!(r#"{{"manifests":[{manifest}]}}"#)).unwrap();
    dir
}

async fn saved(layout: &Path) -> Storage {
    let storage = Storage::in_memory();
    save(&storage, &writer(), &name("a"), layout, ROOM.max_bytes, &CancellationToken::new()).await.unwrap();
    storage
}

async fn restored(storage: &Storage, room: Room) -> (TempDir, Result<Restored, NotRestored>) {
    let to = TempDir::new().unwrap();
    let result = restore(storage, &name("a"), to.path(), room, &CancellationToken::new()).await;
    assert_eq!(to.path().join("index.json").exists(), result.is_ok(), "an index only with all of its blobs");
    (to, result)
}

#[tokio::test]
async fn a_folder_comes_back_as_it_was() {
    let from = layout();
    let storage = saved(from.path()).await;
    let (to, result) = restored(&storage, ROOM).await;
    assert_eq!(result.unwrap().blobs, 4);
    let files = |dir: &Path| {
        let blobs = fs::read_dir(dir.join("blobs/sha256")).unwrap().map(|entry| entry.unwrap().path());
        let mut files: Vec<_> = blobs.map(|file| (file.file_name().unwrap().to_owned(), fs::read(file).unwrap())).collect();
        files.push(("index.json".into(), fs::read(dir.join("index.json")).unwrap()));
        files.sort();
        files
    };
    assert_eq!(files(to.path()), files(from.path()));
}

#[tokio::test]
async fn a_layer_is_uploaded_once() {
    let (from, stop) = (layout(), CancellationToken::new());
    let storage = saved(from.path()).await;
    let again = save(&storage, &writer(), &name("b"), from.path(), ROOM.max_bytes, &stop).await.unwrap();
    assert_eq!((again.blobs, again.uploaded_blobs, again.uploaded_bytes), (4, 0, 0));
}

#[tokio::test]
async fn a_damaged_blob_is_refused_and_then_repaired() {
    let (from, other) = (layout(), TempDir::new().unwrap());
    let storage = saved(from.path()).await;
    let file = other.path().join("x");
    for damaged in ["two", "longer than it was"] {
        fs::write(&file, damaged).unwrap();
        let stored = Stored { size: damaged.len() as u64, digest: Some(digest(damaged.as_bytes())) };
        storage.put(&writer(), &ObjectName::layer(&digest(b"one")), &file, &stored).await.unwrap();
        assert!(matches!(restored(&storage, ROOM).await.1, Err(NotRestored::Damaged(_))), "{damaged}");
    }
    let repair = save(&storage, &writer(), &name("a"), from.path(), ROOM.max_bytes, &CancellationToken::new()).await.unwrap();
    assert_eq!(repair.uploaded_blobs, 1);
    restored(&storage, ROOM).await.1.unwrap();
}

#[tokio::test]
async fn a_restore_leaves_room_for_the_build() {
    let storage = saved(layout().path()).await;
    assert!(matches!(restored(&storage, Room { reserve: u64::MAX, ..ROOM }).await.1, Err(NotRestored::NoRoom { .. })));
    assert!(matches!(restored(&storage, Room { max_bytes: 10, ..ROOM }).await.1, Err(NotRestored::TooLarge(_))));
    assert!(matches!(restored(&Storage::in_memory(), ROOM).await.1, Err(NotRestored::Miss)));
}

#[tokio::test]
async fn a_folder_in_use_is_left_alone() {
    let (from, stop) = (layout(), CancellationToken::new());
    let storage = saved(from.path()).await;
    assert!(matches!(restore(&storage, &name("a"), from.path(), ROOM, &stop).await, Err(NotRestored::NotEmpty)));
    assert!(from.path().join("index.json").exists());
}

#[tokio::test]
async fn half_a_folder_is_not_saved() {
    let (from, storage, stop) = (layout(), Storage::in_memory(), CancellationToken::new());
    fs::write(from.path().join("blobs/sha256").join(digest(b"second").as_str()), "sec").unwrap();
    let result = save(&storage, &writer(), &name("a"), from.path(), ROOM.max_bytes, &stop).await;
    assert!(matches!(result, Err(NotSaved::Incomplete(_))));
    assert_eq!(storage.head(&ObjectName::layers_index(&name("a"))).await, Ok(None));
    let empty = TempDir::new().unwrap();
    assert!(matches!(save(&storage, &writer(), &name("a"), empty.path(), ROOM.max_bytes, &stop).await, Err(NotSaved::NoIndex)));
}
