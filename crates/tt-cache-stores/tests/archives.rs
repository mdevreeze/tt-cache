//! What goes into an archive, and which archives are refused. With storage in memory.

use std::{fs, os::unix::fs::symlink, path::Path};

use tar::{Builder, EntryType, Header};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tt_cache_model::{Digest, ObjectName, PackageTool, StoreKey, WritesFrom};
use tt_cache_storage::{CiRun, Credential, Sas, Storage, Stored, Writer};
use tt_cache_stores::{NotRestored, NotSaved, Saved, UnpackError, Whole, has_inside, pack, pack_whole, restore, save};

fn writer() -> Writer {
    let ci = CiRun { azure_pipelines: Some("True".into()), ..CiRun::default() };
    Writer::for_trusted_ci(Some(WritesFrom::AnyBranch), &ci, &Credential::Sas(Sas::parse("sp=racwl&sig=x").unwrap())).unwrap()
}

fn name(tool: PackageTool) -> ObjectName {
    ObjectName::store(tool, &StoreKey::new(&Digest::from_bytes([1; 32]), "linux", "x86_64").unwrap())
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (file, text) in files {
        fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        fs::write(root.join(file), text).unwrap();
    }
}

/// Every path under `dir`, sorted.
fn paths(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, found: &mut Vec<String>) {
        for child in fs::read_dir(dir).unwrap().map(|c| c.unwrap()) {
            found.push(child.path().strip_prefix(root).unwrap().to_str().unwrap().to_owned());
            if child.file_type().unwrap().is_dir() {
                walk(&child.path(), root, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, dir, &mut found);
    found.sort();
    found
}

/// Packs `store`, uploads it, and restores it to a new folder.
async fn round_trip(store: &Path, tool: PackageTool) -> (TempDir, Stored) {
    let (storage, stop, to) = (Storage::in_memory(), CancellationToken::new(), TempDir::new().unwrap());
    let packed = pack(store, tool, 3, &stop).await.unwrap();
    assert_eq!(save(&storage, &writer(), &name(tool), &packed, &stop).await.unwrap(), Saved::New);
    assert_eq!(save(&storage, &writer(), &name(tool), &packed, &stop).await.unwrap(), Saved::AlreadyThere);
    let done = restore(&storage, &name(tool), to.path(), &stop).await.unwrap();
    assert_eq!(done.bytes, packed.stored.size);
    (to, packed.stored)
}

#[tokio::test]
async fn a_store_comes_back_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let from = TempDir::new().unwrap();
    let long = format!("files/{}/{}", "d".repeat(120), "f".repeat(120));
    write(from.path(), &[("files/ab/one", "1"), ("files/run", "#!"), ("index/é.json", "{}"), (&long, "long")]);
    fs::set_permissions(from.path().join("files/run"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(from.path().join("files/empty")).unwrap();
    symlink("../files/ab/one", from.path().join("index/link")).unwrap();
    let (to, stored) = round_trip(from.path(), PackageTool::Pnpm).await;
    assert_eq!(paths(to.path()), paths(from.path()));
    assert_eq!(fs::read_to_string(to.path().join("index/link")).unwrap(), "1");
    assert_eq!(fs::read_to_string(to.path().join(&long)).unwrap(), "long");
    let mode = |root: &Path, file: &str| fs::metadata(root.join(file)).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(to.path(), "files/run"), mode(to.path(), "files/ab/one") & 0o111), (0o755, 0));
    let time = |root: &Path| fs::metadata(root.join("files/run")).unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert_eq!(time(to.path()), time(from.path()));
    assert_eq!(round_trip(to.path(), PackageTool::Pnpm).await.1, stored, "the same store gives the same archive");
}

#[tokio::test]
async fn only_packages_are_archived() {
    let from = TempDir::new().unwrap();
    write(
        from.path(),
        &[
            ("a/1.0.0/lib.dll", ""),
            ("a/1.0.0/NuGet.Config", "password"),
            ("a/1.0.0/.env.local", "token"),
            ("a/.ssh/known_hosts", ""),
            ("a/server.pem", "-----BEGIN PRIVATE KEY-----"),
            ("a/ca.pem", "-----BEGIN CERTIFICATE-----"),
            (".tools/x", ""),
        ],
    );
    symlink("/etc/passwd", from.path().join("a/out")).unwrap();
    let (to, _) = round_trip(from.path(), PackageTool::Nuget).await;
    assert_eq!(paths(to.path()), ["a", "a/1.0.0", "a/1.0.0/lib.dll", "a/ca.pem"]);
    let result = pack(from.path(), PackageTool::Pnpm, 3, &CancellationToken::new()).await;
    assert!(matches!(result, Err(NotSaved::Empty)), "nothing in it is pnpm's");
}

#[tokio::test]
async fn a_whole_folder_is_archived_whole_or_not_at_all() {
    let stop = CancellationToken::new();
    let result = async |file: &str, target: Option<&str>, is_public| {
        let dir = TempDir::new().unwrap();
        write(dir.path(), &[("bin/tool", "1")]);
        match target {
            Some(target) => symlink(target, dir.path().join(file)).unwrap(),
            None => write(dir.path(), &[(file, "-----BEGIN PRIVATE KEY-----")]),
        }
        pack_whole(dir.path(), Whole { is_public }, 3, &stop).await.map(|_| ()).map_err(|why| why.to_string())
    };
    for (file, target, is_public) in [("lib/.npmrc", None, true), ("a.pem", None, true), ("link", Some("bin/tool"), false), ("readme", None, false)] {
        assert_eq!(result(file, target, is_public).await, Ok(()), "{file}");
    }
    for (file, target, is_public) in [("lib/.npmrc", None, false), ("a.pem", None, false), ("link", Some("/usr/bin/python3"), true)] {
        assert!(result(file, target, is_public).await.unwrap_err().contains(file), "{file}");
    }
}

#[tokio::test]
async fn a_folder_that_has_its_own_path_in_it() {
    let (stop, dir) = (CancellationToken::new(), TempDir::new().unwrap());
    write(dir.path(), &[("a/b/one", "x"), ("a/two", "y")]);
    let path = dir.path().to_str().unwrap();
    assert!(!has_inside(dir.path(), path, &stop).await.unwrap());
    symlink(dir.path().join("a"), dir.path().join("a/link")).unwrap();
    assert!(has_inside(dir.path(), path, &stop).await.unwrap());
    fs::remove_file(dir.path().join("a/link")).unwrap();
    write(dir.path(), &[("a/b/script", &format!("#!{path}/ruby"))]);
    assert!(has_inside(dir.path(), path, &stop).await.unwrap());
}

#[tokio::test]
async fn a_folder_in_use_is_left_alone() {
    let (storage, stop, dir) = (Storage::in_memory(), CancellationToken::new(), TempDir::new().unwrap());
    write(dir.path(), &[("mine", "1")]);
    let result = restore(&storage, &name(PackageTool::Uv), dir.path(), &stop).await;
    assert!(matches!(result, Err(NotRestored::NotEmpty)));
    let result = restore(&storage, &name(PackageTool::Uv), &dir.path().join("new"), &stop).await;
    assert!(matches!(result, Err(NotRestored::Miss)));
    assert_eq!(paths(dir.path()), ["mine"]);
}

#[tokio::test]
async fn a_stop_leaves_nothing_behind() {
    let (stop, dir) = (CancellationToken::new(), TempDir::new().unwrap());
    write(dir.path(), &[("a/1", "1")]);
    stop.cancel();
    assert!(matches!(pack(dir.path(), PackageTool::Nuget, 3, &stop).await, Err(NotSaved::Stopped)));
    let result = restore(&Storage::in_memory(), &name(PackageTool::Uv), &dir.path().join("b/store"), &stop).await;
    assert!(matches!(result, Err(NotRestored::Stopped)));
    assert_eq!(paths(dir.path()), ["a", "a/1"]);
}

/// Entries as somebody with a hex editor could write them: kind, name, target of a link.
type Raw<'a> = &'a [(EntryType, &'a str, &'a str)];

async fn restore_raw(entries: Raw<'_>) -> (Result<(), NotRestored>, Vec<String>) {
    let (storage, stop, dir) = (Storage::in_memory(), CancellationToken::new(), TempDir::new().unwrap());
    let mut tar = Builder::new(Vec::new());
    for (kind, name, target) in entries {
        let mut header = Header::new_gnu();
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.as_old_mut().linkname[..target.len()].copy_from_slice(target.as_bytes());
        header.set_entry_type(*kind);
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_size(0);
        header.set_cksum();
        tar.append(&header, std::io::empty()).unwrap();
    }
    let bytes = zstd::encode_all(&tar.into_inner().unwrap()[..], 3).unwrap();
    let file = dir.path().join("archive");
    fs::write(&file, &bytes).unwrap();
    let digest = Digest::from_bytes(<sha2::Sha256 as sha2::Digest>::digest(&bytes).into());
    let stored = Stored { size: bytes.len() as u64, digest: Some(digest) };
    storage.put(&writer(), &name(PackageTool::Pnpm), &file, &stored).await.unwrap();
    fs::remove_file(file).unwrap();
    let result = restore(&storage, &name(PackageTool::Pnpm), &dir.path().join("in/store"), &stop).await;
    (result.map(|_| ()), paths(dir.path()))
}

#[tokio::test]
async fn an_archive_cannot_reach_outside_its_store() {
    use EntryType::{Char, Directory, Fifo, Link, Regular, Symlink};
    let refused: &[Raw<'_>] = &[
        &[(Regular, "../evil", "")],
        &[(Regular, "/tmp/evil", "")],
        &[(Regular, "files/../../evil", "")],
        &[(Symlink, "files/evil", "/etc")],
        &[(Symlink, "files/evil", "../..")],
        &[(Symlink, "a", "b/.."), (Symlink, "b", "c/../.."), (Directory, "c", "")],
        &[(Symlink, "a", "b"), (Symlink, "b", "a")],
        &[(Regular, "a", ""), (Link, "b", "a")],
        &[(Fifo, "a", "")],
        &[(Char, "a", "")],
    ];
    for entries in refused {
        let (result, left) = restore_raw(entries).await;
        assert!(matches!(result, Err(NotRestored::Unpack(UnpackError::Unsafe(_)))), "{entries:?} gave {result:?}");
        assert_eq!(left, ["in"], "{entries:?}");
    }
    // these lead nowhere bad, but no store has them
    let odd: &[Raw<'_>] = &[
        &[(Symlink, "up", "files"), (Directory, "files", ""), (Regular, "up/x", "")],
        &[(Regular, "a", ""), (Regular, "a", "")],
        &[(Regular, "a", ""), (Regular, "a/b", "")],
    ];
    for entries in odd {
        let (result, left) = restore_raw(entries).await;
        assert!(result.is_err(), "{entries:?}");
        assert_eq!(left, ["in"], "{entries:?}");
    }
    let fine: Raw<'_> = &[(Directory, "./", ""), (Regular, "./a/x", ""), (Symlink, "b/link", "../a/x"), (Symlink, "c", "not-there"), (Symlink, "d", "b/link")];
    let (result, left) = restore_raw(fine).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(left, ["in", "in/store", "in/store/a", "in/store/a/x", "in/store/b", "in/store/b/link", "in/store/c", "in/store/d"]);
}

#[tokio::test]
async fn a_damaged_or_unchecked_archive_is_refused() {
    let (storage, stop, dir) = (Storage::in_memory(), CancellationToken::new(), TempDir::new().unwrap());
    let file = dir.path().join("archive");
    fs::write(&file, "x").unwrap();
    for digest in [Some(Digest::from_bytes([0; 32])), None] {
        storage.put(&writer(), &name(PackageTool::Uv), &file, &Stored { size: 1, digest: digest.clone() }).await.unwrap();
        let result = restore(&storage, &name(PackageTool::Uv), &dir.path().join("store"), &stop).await;
        assert!(matches!((result, digest), (Err(NotRestored::Damaged), Some(_)) | (Err(NotRestored::Download(_)), None)));
    }
}
