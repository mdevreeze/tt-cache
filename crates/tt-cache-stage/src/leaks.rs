use std::{
    fs::File,
    io::{self, Read, Seek},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use memchr::memmem;
use regex::bytes::Regex;
use serde::{Deserialize, Serialize};
use tt_cache_model::Digest;

use crate::{
    archive::{self, Limits},
    hash,
    policy::Policy,
};

/// Looks for what must not be stored: secrets, also in archives, and the path of the checkout.
pub struct Leaks {
    pub policy: &'static Policy,
    pub limits: Limits,
    /// The files that `[[public_env]]` names, by size and checksum. A copy of one in an archive is no secret, whatever its name.
    pub public: Vec<(u64, Digest)>,
    /// Only when outputs are stored.
    pub root: Option<RootMarks>,
}

/// What was seen in an output that may be stored.
#[derive(Default)]
pub struct Seen {
    pub names_root: bool,
    /// Packages that could not be opened, and that the policy allows.
    pub opaque: Vec<Opaque>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Opaque {
    pub path: String,
    pub sha256: String,
}

/// Every pattern of the policy for outputs needs one of these. To look for them is much faster.
const MARKS: [&[u8]; 3] = [b"_auth", b"npm_", b"PRIVATE KEY"];
/// A match can be split over two parts of a file.
const OVERLAP: usize = 4096;

pub fn has_mark(data: &[u8]) -> bool {
    MARKS.iter().any(|mark| memmem::find(data, mark).is_some())
}

impl Leaks {
    /// Why the output must never be stored.
    pub fn check(&self, path: &str, file: &mut File, seen: &mut Seen) -> Result<(), String> {
        let cannot_read = |error: io::Error| format!("{path} cannot be read ({error})");
        if self.policy.is_secret(path) {
            return Err(format!("{path} matches the secret name policy"));
        }
        file.rewind().map_err(cannot_read)?;
        if self.has_secret(file, self.policy.content_rule(path), seen).map_err(cannot_read)? {
            return Err(format!("{path} contains credentials (auth token, npm token, private key or an .npmrc login)"));
        }
        archive::check(self, path, file, seen)
    }

    /// Reads all of it.
    pub fn has_secret(&self, data: &mut dyn Read, rule: Option<&Regex>, seen: &mut Seen) -> io::Result<bool> {
        let (mut buffer, mut kept) = (vec![0; OVERLAP + (1 << 20)], 0);
        loop {
            let mut end = kept;
            while end < buffer.len() {
                match data.read(&mut buffer[end..]) {
                    Ok(0) => break,
                    Ok(n) => end += n,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            let part = &buffer[..end];
            seen.names_root = seen.names_root || self.root.as_ref().is_some_and(|root| root.is_in(part));
            if has_mark(part) && self.policy.output_content.iter().any(|pattern| pattern.0.is_match(part))
                || rule.is_some_and(|rule| rule.is_match(part))
            {
                return Ok(true);
            }
            if end < buffer.len() {
                return Ok(false);
            }
            buffer.copy_within(end - OVERLAP.., 0);
            kept = OVERLAP;
        }
    }

    pub fn is_public(&self, data: &[u8]) -> io::Result<bool> {
        let size = data.len() as u64;
        Ok(self.public.iter().any(|(known, _)| *known == size) && self.public.contains(&(size, hash::of(&mut &*data)?)))
    }

    /// Notes a package that cannot be opened, when somebody has looked at it.
    pub fn allows_opaque(&self, path: &str, data: &mut dyn Read, seen: &mut Seen) -> io::Result<bool> {
        let digest: Digest = hash::of(data)?;
        let allowed = self.policy.allows_opaque(&digest);
        if allowed {
            seen.opaque.push(Opaque { path: path.to_owned(), sha256: digest.to_string() });
        }
        Ok(allowed)
    }
}

/// An output can name the folder of the checkout that built it, as a source map does. No cache key knows that folder, so such an output is not used
/// in another one. A path that is escaped, or put together at run time, is not found.
pub struct RootMarks {
    plain: Vec<u8>,
    /// UTF-16 and base64. A short path could be in base64 by chance.
    encoded: Vec<Vec<u8>>,
}

impl RootMarks {
    pub fn of(root: &str) -> Self {
        let plain = root.as_bytes().to_vec();
        let mut encoded = vec![root.encode_utf16().flat_map(u16::to_le_bytes).collect()];
        if plain.len() >= 9 {
            // base64 takes groups of 3 bytes, and the path can start at each place in one
            encoded.extend((0..3).map(|skip| STANDARD.encode(plain[skip..].as_chunks::<3>().0.as_flattened()).into_bytes()));
        }
        Self { plain, encoded }
    }

    fn is_in(&self, data: &[u8]) -> bool {
        // /ci/app is not named by /ci/app2 or /ci/app.old
        let ends = |at: usize| !data.get(at + self.plain.len()).is_some_and(|next| next.is_ascii_alphanumeric() || b"_.-".contains(next));
        memmem::find_iter(data, &self.plain).any(ends) || self.encoded.iter().any(|mark| memmem::find(data, mark).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_of_the_checkout() {
        let marks = RootMarks::of("/home/ci/app");
        let base64 = |text: &str| STANDARD.encode(text).into_bytes();
        let utf16: Vec<u8> = "x/home/ci/app/y".encode_utf16().flat_map(u16::to_le_bytes).collect();
        for named in [
            b"at /home/ci/app/src/x.js".to_vec(),
            b"/home/ci/app".to_vec(),
            utf16,
            base64("/home/ci/app/a"),
            base64("a/home/ci/app/a"),
            base64("ab/home/ci/app/"),
        ] {
            assert!(marks.is_in(&named), "{}", named.escape_ascii());
        }
        for other in ["/home/ci/app2/x", "/home/ci/app.old", "/home/ci/ap", "/home/ci/app-x"] {
            assert!(!marks.is_in(other.as_bytes()), "{other}");
        }
        assert!(marks.is_in(b"/home/ci/app2 and /home/ci/app"));
        assert!(!RootMarks::of("/a").is_in(&base64("/a/b")), "too short to be more than chance");
    }

    #[test]
    fn a_secret_over_two_parts() {
        let leaks = Leaks { policy: Policy::get(), limits: Limits::default(), public: Vec::new(), root: None };
        let token = format!("npm_{}", "a1B2c3D4e5F6".repeat(3));
        for start in [0, (1 << 20) - 10, (1 << 20) + OVERLAP - 10, 3 << 20] {
            let mut data = vec![b' '; start];
            data.extend(token.as_bytes());
            data.extend([b' '; 5000]);
            assert!(leaks.has_secret(&mut &data[..], None, &mut Seen::default()).unwrap(), "{start}");
            data[start] = b'N';
            assert!(!leaks.has_secret(&mut &data[..], None, &mut Seen::default()).unwrap(), "{start}");
        }
    }
}
