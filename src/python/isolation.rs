//! Exact runtime read inventory and the macOS boundary installed before Python
//! source initialization. There is no unprotected execution path.
use super::Metadata;
use crate::error::{Error, ExitCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, c_char, c_int};
use std::io::Read;
use std::path::{Path, PathBuf};
pub(super) fn read_bounded(path: &Path) -> Result<Vec<u8>, Error> {
    let file =
        std::fs::File::open(path).map_err(|e| Error::internal("read Python inventory file", e))?;
    let mut data = Vec::new();
    file.take(64 * 1024 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(|e| Error::internal("read Python inventory file", e))?;
    if data.len() > 64 * 1024 * 1024 {
        return Err(Error::new(
            ExitCode::Unsupported,
            "Python inventory file exceeds 64 MiB",
        ));
    }
    Ok(data)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Inventory {
    pub files: BTreeMap<PathBuf, String>,
    pub directories: BTreeSet<PathBuf>,
    pub executable_files: BTreeSet<PathBuf>,
}
impl Inventory {
    pub(crate) fn runtime(metadata: &Metadata) -> Result<Self, Error> {
        let mut inventory = Self {
            files: BTreeMap::new(),
            directories: BTreeSet::new(),
            executable_files: metadata
                .native
                .values()
                .cloned()
                .chain([metadata.library.clone()])
                .collect(),
        };
        for (path, expected) in &metadata.file_hashes {
            let path = path
                .canonicalize()
                .map_err(|error| Error::internal("resolve Python runtime inventory", error))?;
            if let Some(previous) = inventory.files.insert(path, expected.clone())
                && previous != *expected
            {
                return Err(Error::invalid("ambiguous Python runtime file identity"));
            }
        }
        for name in [
            "_collections_abc.py",
            "abc.py",
            "io.py",
            "os.py",
            "stat.py",
            "genericpath.py",
            "posixpath.py",
            "ntpath.py",
            "codecs.py",
        ] {
            let path = metadata.stdlib.join(name);
            if path.is_file() {
                inventory.add_file(&path)?;
            }
        }
        let encodings = metadata.stdlib.join("encodings");
        for entry in std::fs::read_dir(&encodings)
            .map_err(|e| Error::internal("read Python bootstrap inventory", e))?
        {
            let entry = entry.map_err(|e| Error::internal("read Python bootstrap entry", e))?;
            if entry.path().extension().is_some_and(|ext| ext == "py") {
                inventory.add_file(&entry.path())?;
            }
        }
        inventory.directories.insert(metadata.stdlib.clone());
        inventory
            .directories
            .insert(metadata.stdlib.join("lib-dynload"));
        for file in inventory.files.keys() {
            if let Some(parent) = file.parent() {
                inventory.directories.insert(parent.into());
            }
        }
        Ok(inventory)
    }
    pub(crate) fn add_file(&mut self, path: &Path) -> Result<(), Error> {
        let path = std::fs::canonicalize(path)
            .map_err(|e| Error::internal("resolve Python read inventory", e))?;
        let info = std::fs::metadata(&path)
            .map_err(|e| Error::internal("inspect Python read inventory", e))?;
        if !info.is_file() || info.len() > 64 * 1024 * 1024 || self.files.len() >= 4096 {
            return Err(Error::new(
                ExitCode::Unsupported,
                "Python read inventory exceeds its file bounds",
            ));
        }
        let data = read_bounded(&path)?;
        if data.len() as u64 != info.len() {
            return Err(Error::invalid(
                "Python inventory file changed during admission",
            ));
        }
        self.files
            .insert(path, format!("{:x}", Sha256::digest(data)));
        Ok(())
    }
    pub(crate) fn validate(&self) -> Result<(), Error> {
        for (path, expected) in &self.files {
            let info = std::fs::metadata(path)
                .map_err(|_| Error::invalid("Python read inventory changed since admission"))?;
            if !info.is_file() || info.len() > 64 * 1024 * 1024 {
                return Err(Error::invalid(
                    "Python read inventory changed since admission",
                ));
            }
            let actual = read_bounded(path)?;
            if format!("{:x}", Sha256::digest(actual)) != *expected {
                return Err(Error::invalid(
                    "Python read inventory changed since admission",
                ));
            }
        }
        Ok(())
    }
    pub(crate) fn profile(&self, adapter: &Path) -> String {
        let literal = |path: &Path| format!("(literal {})", json!(path.to_string_lossy()));
        let mut result = String::from(
            "(version 1)\n(deny default)\n(deny network*)\n(deny process-exec)\n(deny process-fork)\n(deny signal)\n(allow sysctl-read)\n(allow process-info* (target self))\n(allow file-read* (literal \"/\") (literal \"/dev/null\") (subpath \"/System/Library\") (subpath \"/usr/lib\") (subpath \"/usr/share/zoneinfo\") (subpath \"/private/var/db/timezone\")",
        );
        result.push_str(&format!(" {}", literal(adapter)));
        for path in self.files.keys().chain(&self.directories) {
            result.push_str(&format!(" {}", literal(path)));
        }
        result.push_str(
            ")\n(allow file-map-executable (subpath \"/System/Library\") (subpath \"/usr/lib\")",
        );
        for path in self
            .executable_files
            .iter()
            .chain([adapter.to_path_buf()].iter())
        {
            result.push_str(&format!(" {}", literal(path)));
        }
        result.push_str(")\n(allow file-read-metadata");
        let ancestors: BTreeSet<_> = self
            .files
            .keys()
            .chain(&self.directories)
            .flat_map(|p| p.ancestors())
            .chain(adapter.ancestors())
            .collect();
        for ancestor in ancestors {
            result.push_str(&format!(" {}", literal(ancestor)));
        }
        result.push_str(")\n");
        result
    }
}
#[link(name = "sandbox")]
unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(error: *mut c_char);
}
#[repr(C)]
struct Limit {
    current: u64,
    maximum: u64,
}
unsafe extern "C" {
    fn getrlimit(resource: c_int, limit: *mut Limit) -> c_int;
    fn setrlimit(resource: c_int, limit: *const Limit) -> c_int;
}
pub(crate) fn install(profile: &str, cpu_seconds: u64) -> Result<(), Error> {
    let fail = |message: String| Error::new(ExitCode::RuntimeUnavailable, message);
    let mut limit = Limit {
        current: 0,
        maximum: 0,
    };
    // RLIMIT_CPU is zero on macOS. Never raise an inherited limit.
    if unsafe { getrlimit(0, &mut limit) } != 0 {
        return Err(fail("cannot inspect Python CPU limit".into()));
    }
    limit.current = limit.current.min(cpu_seconds);
    limit.maximum = limit.maximum.min(cpu_seconds);
    if unsafe { setrlimit(0, &limit) } != 0 {
        return Err(fail("cannot install Python CPU limit".into()));
    }
    let profile =
        CString::new(profile).map_err(|_| fail("invalid Python isolation profile".into()))?;
    let mut error = std::ptr::null_mut();
    let status = unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) };
    let detail = if error.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    };
    if !error.is_null() {
        unsafe {
            sandbox_free_error(error);
        }
    }
    if status != 0 {
        return Err(fail(format!(
            "cannot install Python OS isolation: {detail}"
        )));
    }
    Ok(())
}
