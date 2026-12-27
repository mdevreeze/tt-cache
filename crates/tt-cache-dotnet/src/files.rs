//! Files that a build of another process reads at any moment.

use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use tempfile::NamedTempFile;
use tt_cache_stage::hash;

pub fn checksum(file: &Path) -> io::Result<String> {
    Ok(hash::of(&mut File::open(file)?)?.to_string())
}

/// The file is there with this content, or not at all.
pub fn write(file: &Path, content: &[u8]) -> io::Result<()> {
    let mut new = NamedTempFile::new_in(file.parent().unwrap_or(Path::new(".")))?;
    new.write_all(content)?;
    new.persist(file)?;
    Ok(())
}

/// Writes `<name>.<checksum>.targets`.
pub fn write_named(folder: &Path, name: &str, text: &str) -> io::Result<PathBuf> {
    let file = folder.join(format!("{name}.{}.targets", short(text.as_bytes(), 12)));
    write(&file, text.as_bytes())?;
    Ok(file)
}

/// The first digits of the checksum.
pub fn short(data: &[u8], digits: usize) -> String {
    hash::of_bytes(data).as_str()[..digits].to_owned()
}

/// Our files are new in every run, and MSBuild looks at the newest file that a project imports. They say nothing about the compile, so they become older than
/// anything that a build made. Otherwise every project would be out of date in every build of a developer.
pub fn make_old(file: &Path) -> io::Result<()> {
    let year_2000 = UNIX_EPOCH + Duration::from_secs(946_684_800);
    File::options().write(true).open(file)?.set_modified(year_2000)
}

/// A copy for this run alone, which the build loads. Then it does not matter what happens to the shared file during the build. `None` when the file is not the
/// one with this checksum any more.
pub fn private_copy(file: &Path, folder: &Path, checksum: &str) -> io::Result<Option<PathBuf>> {
    let part = |part: Option<&std::ffi::OsStr>| part.unwrap_or_default().to_string_lossy().into_owned();
    let copy = folder.join(format!("{}.{}.{}", part(file.file_stem()), &checksum[..16], part(file.extension())));
    if self::checksum(&copy).is_ok_and(|found| found == checksum) {
        return Ok(Some(copy));
    }
    let data = fs::read(file)?;
    if hash::of_bytes(&data).as_str() != checksum {
        return Ok(None);
    }
    write(&copy, &data)?;
    Ok(Some(copy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_bytes_that_were_checked_are_copied() {
        let dir = tempfile::tempdir().unwrap();
        let (file, folder) = (dir.path().join("lib.so"), dir.path().join("state"));
        fs::create_dir(&folder).unwrap();
        fs::write(&file, "good").unwrap();
        let good = checksum(&file).unwrap();
        fs::write(&file, "another").unwrap();
        assert_eq!(private_copy(&file, &folder, &good).unwrap(), None);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0, "nothing is left behind");
        fs::write(&file, "good").unwrap();
        let copy = private_copy(&file, &folder, &good).unwrap().unwrap();
        assert_eq!(copy, folder.join(format!("lib.{}.so", &good[..16])));
        fs::write(&file, "another").unwrap();
        assert_eq!(private_copy(&file, &folder, &good).unwrap().as_ref(), Some(&copy), "the copy is still good");
        fs::write(&copy, "damaged").unwrap();
        assert_eq!(private_copy(&file, &folder, &good).unwrap(), None);
        fs::remove_file(&file).unwrap();
        assert!(private_copy(&file, &folder, &good).is_err());
    }
}
