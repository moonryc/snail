//! Owned, bounded template-copy foundation. Not connected to execution.
//!
//! The source must be caller-trusted and offline. Descriptor-relative leaf
//! operations reduce path ambiguity, but cannot make identity-check/unlink
//! atomic against a same-UID actor replacing directory entries. On an observed
//! identity mismatch, leave evidence and report failure rather than deleting.

use std::ffi::{CStr, CString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use super::source::{self, MAX_TEMPLATE_BYTES, SourceIdentity};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
const FILE_NAME: &CStr = c"snapshot.db";

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Inode {
    dev: u64,
    ino: u64,
}
fn inode(meta: &Metadata) -> Inode {
    Inode {
        dev: meta.dev(),
        ino: meta.ino(),
    }
}

fn openat(dir: RawFd, name: &CStr, flags: i32, mode: libc::mode_t) -> Result<File, &'static str> {
    // SAFETY: the descriptor and NUL-terminated name remain live for the call;
    // a successful return owns a fresh descriptor converted exactly once.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags, mode as libc::c_uint) };
    if fd < 0 {
        return Err("cannot open owned SQLite snapshot entry");
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

// libc inode widths vary across Unix ABIs; widen without truncating.
fn unsigned_inode<T: Into<u64>>(number: T) -> u64 {
    number.into()
}

fn entry_inode(dir: RawFd, name: &CStr) -> Result<Option<Inode>, &'static str> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: stat points to valid writable storage and name is NUL terminated.
    let rc = unsafe {
        libc::fstatat(
            dir,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return if std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err("cannot inspect owned SQLite entry")
        };
    }
    let stat = unsafe { stat.assume_init() };
    Ok(Some(Inode {
        dev: stat.st_dev as u64,
        ino: unsigned_inode(stat.st_ino),
    }))
}

fn unlinkat(dir: RawFd, name: &CStr, flags: i32) -> Result<(), &'static str> {
    // SAFETY: dir is live and name is NUL terminated.
    if unsafe { libc::unlinkat(dir, name.as_ptr(), flags) } != 0 {
        return Err("cannot remove owned SQLite snapshot entry");
    }
    Ok(())
}

fn resolved_reserved(path: &Path) -> Result<PathBuf, &'static str> {
    match fs::symlink_metadata(path) {
        Ok(_) => return fs::canonicalize(path).map_err(|_| "cannot resolve reserved path"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(_) => return Err("cannot inspect reserved path"),
    }
    let name = path.file_name().ok_or("invalid reserved path")?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(fs::canonicalize(parent)
        .map_err(|_| "cannot resolve reserved path parent")?
        .join(name))
}

/// Owns one private snapshot directory. Explicit `cleanup` is mandatory so
/// failure can be reported; `Drop` makes only a best-effort fallback.
pub struct OwnedSnapshot {
    parent: File,
    directory: File,
    directory_name: CString,
    directory_inode: Inode,
    snapshot_inode: Option<Inode>,
    snapshot_identity: Option<source::FileIdentity>,
    digest: [u8; 32],
    path: PathBuf,
    cleaned: bool,
}

impl OwnedSnapshot {
    /// Create a unique private directory beneath an already-owned workdir.
    /// `reserved` must include every input, report, and cache path.
    pub fn create(
        source: &SourceIdentity,
        workdir: &Path,
        reserved: &[PathBuf],
    ) -> Result<Self, &'static str> {
        source.validate()?;
        let root = fs::canonicalize(workdir).map_err(|_| "cannot resolve SQLite workdir")?;
        let parent = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&root)
            .map_err(|_| "cannot open SQLite workdir")?;
        let mut made = None;
        for _ in 0..64 {
            let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let name = CString::new(format!(".snail-sqlite-{}-{id}", std::process::id()))
                .map_err(|_| "invalid SQLite snapshot directory")?;
            // SAFETY: parent descriptor and name remain live; mode is private.
            if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } == 0 {
                made = Some(name);
                break;
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists {
                return Err("cannot create owned SQLite directory");
            }
        }
        let name = made.ok_or("cannot reserve unique SQLite directory")?;
        // If opening a newly created name fails, ownership cannot be proved;
        // do not unlink it by path. The caller must report the cleanup failure.
        let directory = openat(
            parent.as_raw_fd(),
            &name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )
        .map_err(|_| "cannot open owned SQLite directory; cleanup required")?;
        let directory_inode = inode(
            &directory
                .metadata()
                .map_err(|_| "cannot inspect owned SQLite directory; cleanup required")?,
        );
        if entry_inode(parent.as_raw_fd(), &name)? != Some(directory_inode) {
            return Err("SQLite directory identity changed; cleanup required");
        }
        let dir_path = root.join(name.to_str().map_err(|_| "invalid SQLite directory name")?);
        let mut snapshot = Self {
            parent,
            directory,
            directory_name: name,
            directory_inode,
            snapshot_inode: None,
            snapshot_identity: None,
            digest: source.digest,
            path: dir_path.join("snapshot.db"),
            cleaned: false,
        };
        let setup = (|| {
            let source_path = &source.canonical;
            for path in reserved.iter().chain(std::iter::once(source_path)) {
                let protected = resolved_reserved(path)?;
                if protected.starts_with(&dir_path) || dir_path.starts_with(&protected) {
                    return Err("SQLite snapshot collides with a reserved path");
                }
            }
            source::check_path(&source.path, &source.canonical, &source.file)?;
            let mut input = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&source.path)
                .map_err(|_| "cannot open SQLite source")?;
            if source::identity(
                &input
                    .metadata()
                    .map_err(|_| "cannot inspect SQLite source")?,
            )? != source.file
            {
                return Err("SQLite template identity changed");
            }
            let mut output = openat(
                snapshot.directory.as_raw_fd(),
                FILE_NAME,
                libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_RDWR,
                0o600,
            )?;
            snapshot.snapshot_inode = Some(inode(
                &output
                    .metadata()
                    .map_err(|_| "cannot inspect SQLite copy")?,
            ));
            let mut digest = Sha256::new();
            let mut bytes = 0u64;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let n = input
                    .read(&mut buffer)
                    .map_err(|_| "cannot read SQLite source")?;
                if n == 0 {
                    break;
                }
                bytes = bytes
                    .checked_add(n as u64)
                    .ok_or("SQLite template exceeds copy limit")?;
                if bytes > MAX_TEMPLATE_BYTES {
                    return Err("SQLite template exceeds copy limit");
                }
                digest.update(&buffer[..n]);
                output
                    .write_all(&buffer[..n])
                    .map_err(|_| "cannot write SQLite copy")?;
            }
            let copied: [u8; 32] = digest.finalize().into();
            if copied != source.digest
                || source::identity(
                    &input
                        .metadata()
                        .map_err(|_| "cannot inspect SQLite source")?,
                )? != source.file
            {
                return Err("SQLite template identity changed during copy");
            }
            output.flush().map_err(|_| "cannot flush SQLite copy")?;
            output
                .seek(SeekFrom::Start(0))
                .map_err(|_| "cannot seek SQLite copy")?;
            if source::hash_stream(&mut output)? != source.digest {
                return Err("SQLite copy hash mismatch");
            }
            // SAFETY: output is our newly created regular file descriptor.
            if unsafe { libc::fchmod(output.as_raw_fd(), 0o400) } != 0 {
                return Err("cannot make SQLite copy read-only");
            }
            snapshot.snapshot_identity = Some(source::identity(
                &output
                    .metadata()
                    .map_err(|_| "cannot inspect SQLite copy")?,
            )?);
            snapshot.validate()?;
            source.validate()?;
            Ok(())
        })();
        if let Err(error) = setup {
            if snapshot.cleanup_inner().is_err() {
                return Err("SQLite snapshot setup failed; cleanup required");
            }
            return Err(error);
        }
        Ok(snapshot)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Export identity for a non-owning worker view of this exact copy.
    /// This record carries no schema facts or worker execution permission.
    pub(crate) fn worker_descriptor(&self) -> Result<SnapshotDescriptor, &'static str> {
        self.validate()?;
        let copy = SourceIdentity::capture(&self.path)?;
        if copy.digest != self.digest || self.snapshot_identity.as_ref() != Some(&copy.file) {
            return Err("SQLite copy identity changed");
        }
        self.validate()?;
        Ok(SnapshotDescriptor {
            path: copy.path,
            canonical: copy.canonical,
            file: copy.file,
            digest: copy.digest,
            directory: self.directory_inode,
        })
    }

    /// Recheck the owned directory, copy identity and copy content before use.
    /// Same-UID entry replacement is not made atomic by this validation.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.cleaned
            || entry_inode(self.parent.as_raw_fd(), &self.directory_name)?
                != Some(self.directory_inode)
        {
            return Err("SQLite directory identity changed");
        }
        for sidecar in [
            c"snapshot.db-journal",
            c"snapshot.db-wal",
            c"snapshot.db-shm",
        ] {
            if entry_inode(self.directory.as_raw_fd(), sidecar)?.is_some() {
                return Err("unexpected SQLite sidecar");
            }
        }
        if entry_inode(self.directory.as_raw_fd(), FILE_NAME)? != self.snapshot_inode
            || self.snapshot_inode.is_none()
        {
            return Err("SQLite copy identity changed");
        }
        let mut file = openat(
            self.directory.as_raw_fd(),
            FILE_NAME,
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )?;
        let actual = source::identity(&file.metadata().map_err(|_| "cannot inspect SQLite copy")?)?;
        if self.snapshot_identity.as_ref() != Some(&actual)
            || source::hash_stream(&mut file)? != self.digest
        {
            return Err("SQLite copy identity changed");
        }
        if source::identity(&file.metadata().map_err(|_| "cannot inspect SQLite copy")?)? != actual
            || entry_inode(self.directory.as_raw_fd(), FILE_NAME)? != self.snapshot_inode
            || entry_inode(self.parent.as_raw_fd(), &self.directory_name)?
                != Some(self.directory_inode)
        {
            return Err("SQLite copy identity changed");
        }
        Ok(())
    }

    fn cleanup_inner(&mut self) -> Result<(), &'static str> {
        if self.cleaned {
            return Ok(());
        }
        if entry_inode(self.parent.as_raw_fd(), &self.directory_name)? != Some(self.directory_inode)
        {
            return Err("SQLite directory identity changed; cleanup required");
        }
        for sidecar in [
            c"snapshot.db-journal",
            c"snapshot.db-wal",
            c"snapshot.db-shm",
        ] {
            // No writes are allowed to the snapshot directory by the worker.
            // An unexpected sidecar is not proven owned; leave it in place.
            if entry_inode(self.directory.as_raw_fd(), sidecar)?.is_some() {
                return Err("unexpected SQLite sidecar; cleanup required");
            }
        }
        if let Some(expected) = self.snapshot_inode {
            match entry_inode(self.directory.as_raw_fd(), FILE_NAME)? {
                Some(actual) if actual == expected => {
                    unlinkat(self.directory.as_raw_fd(), FILE_NAME, 0)?
                }
                None => (),
                _ => return Err("SQLite copy identity changed; cleanup required"),
            }
            self.snapshot_inode = None;
        }
        unlinkat(
            self.parent.as_raw_fd(),
            &self.directory_name,
            libc::AT_REMOVEDIR,
        )?;
        self.cleaned = true;
        Ok(())
    }
    pub fn cleanup(mut self) -> Result<(), &'static str> {
        self.cleanup_inner()
    }
}

impl Drop for OwnedSnapshot {
    fn drop(&mut self) {
        let _ = self.cleanup_inner();
    }
}

/// Internal transport from the actual snapshot owner, not manifest metadata.
/// Deserializing this record is not validation or an execution capability.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotDescriptor {
    path: PathBuf,
    canonical: PathBuf,
    file: source::FileIdentity,
    digest: [u8; 32],
    directory: Inode,
}

/// Current descriptor identity and digest after fresh image validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ImageStamp {
    pub(super) digest: [u8; 32],
    pub(super) device: u64,
    pub(super) inode: u64,
    pub(super) bytes: u64,
}

/// A verified non-owning view. It holds only the private copy directory and a
/// read-only copy descriptor; dropping it closes handles but never unlinks.
/// Fresh validation is still required before installation and preparation.
/// It does not protect against an outside local writer racing a later reopen.
pub(crate) struct WorkerSnapshot {
    expected: SnapshotDescriptor,
    directory: File,
    file: File,
    // Validation owns the descriptor cursor and is confined to its worker thread.
    _not_send_or_sync: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl WorkerSnapshot {
    pub(crate) fn open_verified(expected: &SnapshotDescriptor) -> Result<Self, &'static str> {
        if !expected.path.is_absolute()
            || expected.path != expected.canonical
            || expected.path.file_name() != Some(std::ffi::OsStr::new("snapshot.db"))
            || fs::canonicalize(&expected.path).map_err(|_| "cannot resolve SQLite copy")?
                != expected.canonical
        {
            return Err("invalid SQLite worker copy path");
        }
        let directory_path = expected
            .path
            .parent()
            .ok_or("invalid SQLite copy directory")?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(directory_path)
            .map_err(|_| "cannot open SQLite copy directory")?;
        let file = openat(
            directory.as_raw_fd(),
            FILE_NAME,
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )?;
        let view = Self {
            expected: expected.clone(),
            directory,
            file,
            _not_send_or_sync: std::marker::PhantomData,
        };
        view.validate()?;
        Ok(view)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.expected.path
    }

    pub(crate) fn revalidated_stamp(&self) -> Result<ImageStamp, &'static str> {
        self.validate()?;
        let metadata = self
            .file
            .metadata()
            .map_err(|_| "cannot inspect SQLite copy descriptor")?;
        if source::identity(&metadata)? != self.expected.file {
            return Err("SQLite copy identity changed");
        }
        Ok(ImageStamp {
            digest: self.expected.digest,
            device: metadata.dev(),
            inode: metadata.ino(),
            bytes: metadata.len(),
        })
    }

    fn check_entries(&self) -> Result<(), &'static str> {
        let directory_path = self
            .path()
            .parent()
            .ok_or("invalid SQLite copy directory")?;
        let named = fs::symlink_metadata(directory_path)
            .map_err(|_| "cannot inspect SQLite copy directory")?;
        let held = self
            .directory
            .metadata()
            .map_err(|_| "cannot inspect SQLite copy directory")?;
        if !named.is_dir()
            || !held.is_dir()
            || inode(&named) != self.expected.directory
            || inode(&held) != self.expected.directory
        {
            return Err("SQLite directory identity changed");
        }
        for sidecar in [
            c"snapshot.db-journal",
            c"snapshot.db-wal",
            c"snapshot.db-shm",
        ] {
            if entry_inode(self.directory.as_raw_fd(), sidecar)?.is_some() {
                return Err("unexpected SQLite sidecar");
            }
        }
        let held_file = self
            .file
            .metadata()
            .map_err(|_| "cannot inspect SQLite copy")?;
        if source::identity(&held_file)? != self.expected.file
            || entry_inode(self.directory.as_raw_fd(), FILE_NAME)? != Some(inode(&held_file))
            || source::identity(
                &fs::symlink_metadata(self.path()).map_err(|_| "cannot inspect SQLite copy")?,
            )? != self.expected.file
        {
            return Err("SQLite copy identity changed");
        }
        Ok(())
    }

    /// Hash freshly on the pinned read-only handle, checking identities around
    /// both bounded passes. No prior validation result is reused.
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        self.check_entries()?;
        let mut reader = self
            .file
            .try_clone()
            .map_err(|_| "cannot read SQLite copy")?;
        let first = source::hash_stream(&mut reader)?;
        self.check_entries()?;
        let second = source::hash_stream(&mut reader)?;
        self.check_entries()?;
        if first != self.expected.digest || second != self.expected.digest {
            return Err("SQLite copy content changed");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn copies_owned_bytes_and_cleans_without_touching_source() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("template.db");
        let work = temp.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(&source, b"trusted fixture bytes").unwrap();
        let captured = SourceIdentity::capture(&source).unwrap();
        let snapshot =
            OwnedSnapshot::create(&captured, &work, std::slice::from_ref(&source)).unwrap();
        let copy = snapshot.path().to_path_buf();
        assert_eq!(fs::read(&copy).unwrap(), b"trusted fixture bytes");
        assert!(snapshot.validate().is_ok());
        assert!(captured.validate().is_ok());
        snapshot.cleanup().unwrap();
        assert!(!copy.exists());
        assert_eq!(fs::read(&source).unwrap(), b"trusted fixture bytes");
    }
    #[test]
    fn changed_source_and_reserved_ancestor_refuse() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("template.db");
        let work = temp.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(&source, b"first").unwrap();
        let captured = SourceIdentity::capture(&source).unwrap();
        assert!(OwnedSnapshot::create(&captured, &work, std::slice::from_ref(&work)).is_err());
        assert_eq!(fs::read_dir(&work).unwrap().count(), 0);
        fs::write(&source, b"second").unwrap();
        assert!(OwnedSnapshot::create(&captured, &work, &[]).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"second");
    }

    #[test]
    fn worker_view_does_not_own_snapshot_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("template.db");
        let work = temp.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(&source, b"trusted fixture bytes").unwrap();
        let captured = SourceIdentity::capture(&source).unwrap();
        let snapshot = OwnedSnapshot::create(&captured, &work, &[]).unwrap();
        let descriptor = snapshot.worker_descriptor().unwrap();
        let wire = serde_json::to_vec(&descriptor).unwrap();
        let descriptor: SnapshotDescriptor = serde_json::from_slice(&wire).unwrap();
        let view = WorkerSnapshot::open_verified(&descriptor).unwrap();
        view.validate().unwrap();
        assert_eq!(view.path(), snapshot.path());
        drop(view);
        assert!(snapshot.path().exists());
        snapshot.validate().unwrap();
        let copy = snapshot.path().to_path_buf();
        snapshot.cleanup().unwrap();
        assert!(!copy.exists());
        assert_eq!(fs::read(source).unwrap(), b"trusted fixture bytes");
    }

    #[test]
    fn worker_view_refuses_replacement_with_equal_bytes_and_leaves_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("template.db");
        let work = temp.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(&source, b"trusted fixture bytes").unwrap();
        let captured = SourceIdentity::capture(&source).unwrap();
        let snapshot = OwnedSnapshot::create(&captured, &work, &[]).unwrap();
        let descriptor = snapshot.worker_descriptor().unwrap();
        let copy = snapshot.path().to_path_buf();
        let saved = copy.with_extension("saved");
        fs::rename(&copy, &saved).unwrap();
        fs::write(&copy, b"trusted fixture bytes").unwrap();
        assert!(WorkerSnapshot::open_verified(&descriptor).is_err());
        assert!(snapshot.cleanup().is_err());
        assert!(copy.exists());
        assert!(saved.exists());
        assert_eq!(fs::read(source).unwrap(), b"trusted fixture bytes");
    }

    #[test]
    fn worker_view_rechecks_bytes_after_reopening() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("template.db");
        let work = temp.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(&source, b"trusted fixture bytes").unwrap();
        let captured = SourceIdentity::capture(&source).unwrap();
        let snapshot = OwnedSnapshot::create(&captured, &work, &[]).unwrap();
        let descriptor = snapshot.worker_descriptor().unwrap();
        let view = WorkerSnapshot::open_verified(&descriptor).unwrap();
        // Mutate only this test's owned fixture, outside any worker boundary.
        fs::set_permissions(snapshot.path(), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(snapshot.path(), b"changed fixture bytes").unwrap();
        assert!(view.validate().is_err());
        drop(view);
        snapshot.cleanup().unwrap();
        assert_eq!(fs::read(source).unwrap(), b"trusted fixture bytes");
    }
}
