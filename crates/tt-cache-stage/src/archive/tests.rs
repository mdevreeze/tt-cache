use std::io::Write;

use super::*;
use crate::{hash, policy::Policy};

pub const PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----";

fn packed(method: CompressionMethod, members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut data = Vec::new();
    let mut archive = rawzip::ZipArchiveWriter::new(&mut data);
    for (name, content) in members {
        let (mut entry, config) = archive.new_file(name).compression_method(method).start().unwrap();
        let descriptor = if method == CompressionMethod::STORE {
            let mut writer = config.wrap(&mut entry);
            writer.write_all(content).unwrap();
            writer.finish().unwrap().1
        } else {
            let mut writer = config.wrap(flate2::write::DeflateEncoder::new(&mut entry, flate2::Compression::default()));
            writer.write_all(content).unwrap();
            let (encoder, descriptor) = writer.finish().unwrap();
            encoder.finish().unwrap();
            descriptor
        };
        entry.finish(descriptor).unwrap();
    }
    archive.finish().unwrap();
    data
}

pub fn zip(members: &[(&str, &[u8])]) -> Vec<u8> {
    packed(CompressionMethod::STORE, members)
}

fn gzip(name: Option<&str>, data: &[u8]) -> Vec<u8> {
    let builder = name.into_iter().fold(flate2::GzBuilder::new(), |builder, name| builder.filename(name));
    let mut writer = builder.write(Vec::new(), flate2::Compression::default());
    writer.write_all(data).unwrap();
    writer.finish().unwrap()
}

fn tar(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    for (name, content) in members {
        let mut header = tar::Header::new_ustar();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        archive.append_data(&mut header, name, *content).unwrap();
    }
    archive.into_inner().unwrap()
}

fn look(limits: Limits, name: &str, data: &[u8]) -> (Result<(), String>, Seen) {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(data).unwrap();
    let (leaks, mut seen) = (Leaks { policy: Policy::get(), limits, public: Vec::new(), root: None }, Seen::default());
    (leaks.check(name, &mut file, &mut seen), seen)
}

/// Why it is refused, or nothing.
fn why(name: &str, data: &[u8]) -> String {
    look(Limits::default(), name, data).0.err().unwrap_or_default()
}

#[test]
fn a_zip_under_any_name() {
    let settings = format!("{{\"k\": \"{}{}\"}}", PEM.replace('\n', "\\n"), " pad".repeat(200));
    let bad = packed(CompressionMethod::DEFLATE, &[("assets/appsettings.json", settings.as_bytes())]);
    let good = packed(CompressionMethod::DEFLATE, &[("classes.dex", b"dex"), ("res/a.xml", b"<a/>")]);
    assert!(!crate::leaks::has_mark(&bad), "compressed: the file itself does not show it");
    for name in ["app.apk", "app.aab", "x.nupkg", "x.jar", "x.msix", "blob.bin"] {
        assert_ne!(why(name, &bad), "", "{name}");
        assert_eq!(why(name, &good), "", "{name}");
    }
    assert!(why("outer.zip", &zip(&[("lib/inner.apk", &bad)])).contains("outer.zip!lib/inner.apk!assets/appsettings.json"));
    assert_ne!(why("a.data", &zip(&[("b.data", &bad)])), "", "known by its first bytes");
}

#[test]
fn names_in_archives() {
    let inner = zip(&[("pkg/.env", b"X=1")]);
    assert!(why("out/a.whl", &zip(&[("lib/inner.zip", &inner)])).contains("inner.zip!pkg/.env"));
    assert!(why("a.tar", &tar(&[("x/server.key", b"1")])).contains("a.tar!x/server.key"));
    assert!(why("a.tgz", &gzip(None, &tar(&[("x/.env", b"1")]))).contains("a.tgz!x/.env"));
    assert!(why("a.data.gz", &gzip(None, &tar(&[("x/.env", b"1")]))).contains("x/.env"), "a tar by its content");
    assert_eq!(why("a.tgz", &gzip(None, &tar(&[("x/a.js", b"1")]))), "");
    assert!(why("a.nupkg", &zip(&[(".npmrc", b"username=me")])).contains("a.nupkg!.npmrc"));
}

#[test]
fn compressed_files() {
    for (name, want) in [("a.json.gz", "secret content policy"), ("a.bin", "secret content policy")] {
        assert!(why(name, &gzip(None, PEM.as_bytes())).contains(want), "{name}");
    }
    let noise = gzip(None, b"\x01\x02\x03");
    assert!(why("out/server.key.gz", &noise).contains("server.key"));
    assert_eq!(why("out/app.js.gz", &noise), "");
    let mut xz = liblzma::write::XzEncoder::new(Vec::new(), 1);
    xz.write_all(b"x").unwrap();
    let xz = xz.finish().unwrap();
    assert!(why("o.zip", &zip(&[("certs/server.pem.xz", &xz)])).contains("server.pem"));
    assert_eq!(why("a.txt.xz", &xz), "");
    let mut bz2 = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    bz2.write_all(PEM.as_bytes()).unwrap();
    assert_ne!(why("a.txt.bz2", &bz2.finish().unwrap()), "");
}

#[test]
fn the_name_in_a_gzip_header() {
    assert!(why("backup.gz", &gzip(Some("server.key"), b"1")).contains("gzip header name"));
    assert!(why("blob.bin", &gzip(Some("C:\\keys\\.env"), b"1")).contains("gzip header name"));
    assert_eq!(why("app.js.gz", &gzip(Some("app.js"), b"console.log(1)")), "");
}

#[test]
fn what_cannot_be_opened() {
    for name in ["x.7z", "x.msi", "x.rar", "x.br"] {
        assert!(why(name, &[0; 64]).contains("cannot open"), "{name}");
    }
    assert!(why("o.zip", &zip(&[("pkg.7z", b"x")])).contains("cannot open"));
    assert!(why("a.7z.gz", &gzip(None, b"x")).contains("cannot open"));
    for (name, data) in [("a.zip", b"no zip".to_vec()), ("a.tar", b"no tar".repeat(200)), ("a.gz", b"no gzip".to_vec()), ("a.xz", b"no xz".to_vec())]
    {
        assert!(why(name, &data).contains("cannot be inspected"), "{name}");
    }
    let cut = zip(&[("a", &[b'x'; 1000]), ("b", b"y")]);
    assert_ne!(why("a.zip", &cut[..cut.len() - 30]), "");
}

#[test]
fn the_name_that_is_not_in_the_list_of_the_zip() {
    let mut data = zip(&[("fine.txt", b"x")]);
    data[30..38].copy_from_slice(b"a/b/.env");
    assert!(why("a.zip", &data).contains("cannot be inspected"), "two names for one file");
}

#[test]
fn limits() {
    let mut deep = zip(&[("ok.txt", b"fine")]);
    for level in 0..5 {
        deep = zip(&[(&format!("l{level}.zip"), &deep)]);
    }
    assert!(why("d.zip", &deep).contains("deeper than 4"));
    let small = Limits { bytes: 10, ..Limits::default() };
    let (big, fits) = (zip(&[("big.txt", &[b'y'; 100])]), zip(&[("a.txt", b"hello")]));
    assert!(look(small, "b.zip", &big).0.unwrap_err().contains("MiB uncompressed"));
    assert!(look(small, "b.gz", &gzip(None, &[b'y'; 100])).0.unwrap_err().contains("MiB uncompressed"));
    look(small, "a.zip", &fits).0.unwrap();
}

/// A checksum that somebody has looked at. Not a file of the same name: the package store of a user can hold anything.
#[test]
fn an_allowed_package() {
    let data = b"7z\xbc\xaf'\x1c reviewed";
    let digest = hash::of_bytes(data);
    let policy =
        include_str!("../../../../tt-gen/policy.json").replace("\"opaque_allow\": {", &format!("\"opaque_allow\": {{\"{digest}\": \"test\","));
    let policy: &Policy = Box::leak(Box::new(serde_json::from_str(&policy).unwrap()));
    let look = |name: &str, data: &[u8]| {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(data).unwrap();
        let mut seen = Seen::default();
        let result = Leaks { policy, limits: Limits::default(), public: Vec::new(), root: None }.check(name, &mut file, &mut seen);
        result.map(|()| seen.opaque.into_iter().map(|opaque| (opaque.path, opaque.sha256)).collect::<Vec<_>>())
    };
    let (allowed, sha) = (zip(&[("lib/a.7z", data)]), digest.to_string());
    assert_eq!(look("bin/x.7z", data).unwrap(), [("bin/x.7z".to_owned(), sha.clone())]);
    assert_eq!(look("o.zip", &zip(&[("in.zip", &allowed)])).unwrap(), [("o.zip!in.zip!lib/a.7z".to_owned(), sha)]);
    assert!(look("bin/x.7z", b"another").is_err());
    for (name, data) in
        [(".ssh/a.7z", data.to_vec()), ("app.apk", zip(&[(".ssh/id_rsa.7z", data)])), ("o.zip", zip(&[("in.zip", &zip(&[(".aws/x.7z", data)]))]))]
    {
        assert!(look(name, &data).unwrap_err().contains("name policy"), "{name}");
    }
}

#[test]
fn a_copy_of_a_public_env_file() {
    let source = |env: &[u8]| gzip(None, &tar(&[("pkg-1/tests/.env", env), ("pkg-1/a.py", b"")]));
    let check = |data: &[u8]| {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(data).unwrap();
        let public = vec![(5, hash::of(&mut &b"FOO=1"[..]).unwrap())];
        Leaks { policy: Policy::get(), limits: Limits::default(), public, root: None }.check("pkg-1.tar.gz", &mut file, &mut Seen::default())
    };
    assert_eq!(check(&source(b"FOO=1")), Ok(()));
    assert!(check(&source(b"FOO=2")).unwrap_err().contains("matches the secret name policy"));
    assert!(why("pkg-1.tar.gz", &source(b"FOO=1")).contains("matches the secret name policy"), "not declared");
}
