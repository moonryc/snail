//! Read-only source identity foundation for trusted offline SQLite templates.
//! Snapshot construction lives separately; this module establishes no worker read grant.

use sha2::{Digest, Sha256};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// The source is bounded before reading and during each streaming pass.
pub const MAX_TEMPLATE_BYTES: u64 = 64 * 1024 * 1024;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FileIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn identity(meta: &Metadata) -> Result<FileIdentity, &'static str> {
    use std::os::unix::fs::MetadataExt;
    if !meta.file_type().is_file() || meta.nlink() != 1 || meta.len() > MAX_TEMPLATE_BYTES {
        return Err("SQLite template must be a bounded regular file with one link");
    }
    Ok(FileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        ctime: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone)]
pub struct SourceIdentity {
    pub(super) path: PathBuf,
    pub(super) canonical: PathBuf,
    pub(super) file: FileIdentity,
    pub(super) digest: [u8; 32],
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[derive(Clone)]
pub struct SourceIdentity;

fn reject_sidecars(path: &Path) -> Result<(), &'static str> {
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        match fs::symlink_metadata(name) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            _ => return Err("SQLite template has sidecars or cannot be checked"),
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn check_path(
    path: &Path,
    canonical: &Path,
    expected: &FileIdentity,
) -> Result<(), &'static str> {
    reject_sidecars(path)?;
    if fs::canonicalize(path).map_err(|_| "cannot resolve SQLite template")? != canonical
        || identity(&fs::symlink_metadata(path).map_err(|_| "cannot inspect SQLite template")?)?
            != *expected
    {
        return Err("SQLite template identity changed");
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn hash_stream(file: &mut File) -> Result<[u8; 32], &'static str> {
    file.seek(SeekFrom::Start(0))
        .map_err(|_| "cannot seek SQLite template")?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|_| "cannot read SQLite template")?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or("SQLite template exceeds copy limit")?;
        if total > MAX_TEMPLATE_BYTES {
            return Err("SQLite template exceeds copy limit");
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

impl SourceIdentity {
    /// Hash twice on the same read-only descriptor and reject identity changes.
    /// This does not prove that a live database has no users; callers must
    /// require the documented trusted, offline standalone-template contract.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn capture(path: &Path) -> Result<Self, &'static str> {
        use std::os::unix::fs::OpenOptionsExt;
        reject_sidecars(path)?;
        let before =
            identity(&fs::symlink_metadata(path).map_err(|_| "cannot inspect SQLite template")?)?;
        let canonical = fs::canonicalize(path).map_err(|_| "cannot resolve SQLite template")?;
        #[cfg(target_os = "linux")]
        const FLAGS: i32 = 0x800 | 0x20000; // O_NONBLOCK | O_NOFOLLOW
        #[cfg(target_os = "macos")]
        const FLAGS: i32 = 0x4 | 0x100; // O_NONBLOCK | O_NOFOLLOW
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(FLAGS)
            .open(path)
            .map_err(|_| "cannot open SQLite template")?;
        if identity(
            &file
                .metadata()
                .map_err(|_| "cannot inspect SQLite template")?,
        )? != before
        {
            return Err("SQLite template identity changed");
        }
        check_path(path, &canonical, &before)?;
        let first = hash_stream(&mut file)?;
        if identity(
            &file
                .metadata()
                .map_err(|_| "cannot inspect SQLite template")?,
        )? != before
        {
            return Err("SQLite template identity changed");
        }
        check_path(path, &canonical, &before)?;
        let second = hash_stream(&mut file)?;
        if first != second
            || identity(
                &file
                    .metadata()
                    .map_err(|_| "cannot inspect SQLite template")?,
            )? != before
        {
            return Err("SQLite template identity changed");
        }
        check_path(path, &canonical, &before)?;
        Ok(Self {
            path: path.to_path_buf(),
            canonical,
            file: before,
            digest: first,
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn capture(_path: &Path) -> Result<Self, &'static str> {
        Err("SQLite template identity unsupported on this platform")
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn validate(&self) -> Result<(), &'static str> {
        let now = Self::capture(&self.path)?;
        if self.canonical != now.canonical || self.file != now.file || self.digest != now.digest {
            return Err("SQLite template identity changed");
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn validate(&self) -> Result<(), &'static str> {
        Err("SQLite template identity unsupported on this platform")
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    #[test]
    fn identity_rechecks_content_and_sidecars() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fixture.db");
        fs::write(&path, b"standalone fixture").unwrap();
        let captured = SourceIdentity::capture(&path).unwrap();
        assert!(captured.validate().is_ok());
        fs::write(temp.path().join("fixture.db-wal"), b"").unwrap();
        assert!(captured.validate().is_err());
        fs::remove_file(temp.path().join("fixture.db-wal")).unwrap();
        fs::write(&path, b"changed fixture").unwrap();
        assert!(captured.validate().is_err());
    }
}
