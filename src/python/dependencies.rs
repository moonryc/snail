//! Metadata-only discovery and sealed source/resource snapshots.
use super::isolation::Inventory;
use super::{Import, Metadata};
use crate::error::{Error, ExitCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

const MAX_FILES: usize = 4096;
const MAX_BYTES: usize = 64 * 1024 * 1024;
const STANDARD_ROOTS: &[&str] = &[
    "math",
    "bisect",
    "heapq",
    "struct",
    "json",
    "unicodedata",
    "itertools",
    "functools",
    "collections",
    "re",
    "statistics",
    "operator",
    "sys",
];
fn unsupported(message: impl Into<String>) -> Error {
    Error::new(ExitCode::Unsupported, message)
}
fn missing(name: &str, paths: &[PathBuf]) -> Error {
    Error::new(
        ExitCode::RuntimeUnavailable,
        format!(
            "Python package {name} not found (looked in: {})",
            paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )
}
fn normalized(name: &str) -> Option<String> {
    if name.is_empty()
        || name.len() > 214
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name.as_bytes()[name.len() - 1].is_ascii_alphanumeric()
    {
        return None;
    }
    let mut result = String::new();
    let mut separator = false;
    for byte in name.bytes() {
        if b"-_.".contains(&byte) {
            separator = true;
        } else {
            if separator {
                result.push('-');
                separator = false;
            }
            result.push(byte.to_ascii_lowercase() as char);
        }
    }
    Some(result)
}
fn identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch == '_' || ch.is_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_alphanumeric())
}
fn module_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 1024 && name.split('.').all(identifier)
}
fn contained(root: &Path, relative: &Path) -> Result<PathBuf, Error> {
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(unsupported(
            "Python resource path is not contained in its distribution",
        ));
    }
    let mut path = root.to_path_buf();
    for part in relative.components() {
        path.push(part);
        if std::fs::symlink_metadata(&path)
            .map_err(|error| Error::internal("inspect Python distribution path", error))?
            .file_type()
            .is_symlink()
        {
            return Err(unsupported("Python distribution links are not supported"));
        }
    }
    Ok(path)
}
fn record_fields(line: &str) -> Result<Vec<String>, Error> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut chars = line.chars().peekable();
    let mut quoted = false;
    let mut ended = false;
    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                    ended = true;
                }
            } else {
                field.push(ch);
            }
        } else if ch == ',' {
            fields.push(std::mem::take(&mut field));
            ended = false;
        } else if ch == '"' && field.is_empty() && !ended {
            quoted = true;
        } else if ended || ch == '"' {
            return Err(unsupported("invalid installed Python RECORD"));
        } else {
            field.push(ch);
        }
        if fields.len() > 2 || field.len() > 4096 {
            return Err(unsupported(
                "installed Python RECORD exceeds its field bounds",
            ));
        }
    }
    if quoted {
        return Err(unsupported("invalid installed Python RECORD"));
    }
    fields.push(field);
    if fields.len() != 3 {
        return Err(unsupported("invalid installed Python RECORD"));
    }
    Ok(fields)
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Distribution {
    pub name: String,
    pub version: String,
    pub metadata: BTreeMap<PathBuf, String>,
    pub modules: Vec<String>,
}
struct Installed {
    report: Distribution,
    site: PathBuf,
    files: BTreeSet<PathBuf>,
    requirements: Vec<String>,
}
#[derive(Clone)]
struct Source {
    path: PathBuf,
    relative: PathBuf,
    stdlib: bool,
    package: bool,
    imports: Vec<Import>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Prepared {
    pub paths: Vec<PathBuf>,
    pub internal: Vec<String>,
    pub stdlib: Vec<String>,
    pub public: Vec<String>,
}
#[derive(Clone, Debug)]
pub(crate) struct Admitted {
    internal: BTreeSet<String>,
    stdlib: BTreeSet<String>,
    public: BTreeSet<String>,
}

pub(crate) struct Graph<'a> {
    metadata: &'a Metadata,
    deadline: Instant,
    distributions: BTreeMap<String, Installed>,
    owners: BTreeMap<String, String>,
    sources: BTreeMap<String, Source>,
    native: BTreeSet<String>,
    originals: BTreeMap<PathBuf, String>,
    bytes: usize,
}
impl<'a> Graph<'a> {
    pub(crate) fn new(
        metadata: &'a Metadata,
        packages: &[String],
        deadline: Instant,
    ) -> Result<Self, Error> {
        let mut graph = Self {
            metadata,
            deadline,
            distributions: BTreeMap::new(),
            owners: BTreeMap::new(),
            sources: BTreeMap::new(),
            native: BTreeSet::new(),
            originals: BTreeMap::new(),
            bytes: 0,
        };
        for package in packages {
            graph.install(package)?;
        }
        Ok(graph)
    }
    fn check(&self) -> Result<(), Error> {
        if Instant::now() >= self.deadline {
            Err(unsupported(
                "Python dependency preparation reached the shared deadline",
            ))
        } else {
            Ok(())
        }
    }
    fn read(&mut self, path: &Path) -> Result<Vec<u8>, Error> {
        self.check()?;
        let path = std::fs::canonicalize(path)
            .map_err(|error| Error::internal("resolve Python dependency", error))?;
        let data = super::isolation::read_bounded(&path)?;
        let hash = format!("{:x}", Sha256::digest(&data));
        if let Some(previous) = self.originals.get(&path) {
            if previous != &hash {
                return Err(Error::invalid("Python dependency changed during admission"));
            }
        } else {
            self.bytes = self
                .bytes
                .checked_add(data.len())
                .ok_or_else(|| unsupported("Python dependency inventory exceeds its byte bound"))?;
            if self.bytes > MAX_BYTES || self.originals.len() >= MAX_FILES {
                return Err(unsupported(
                    "Python dependency inventory exceeds its bounds",
                ));
            }
            self.originals.insert(path, hash);
        }
        Ok(data)
    }
    fn text(&mut self, path: &Path) -> Result<String, Error> {
        String::from_utf8(self.read(path)?)
            .map_err(|_| unsupported("Python dependency text requires UTF-8"))
    }
    fn install(&mut self, requested: &str) -> Result<(), Error> {
        self.check()?;
        let key = normalized(requested)
            .ok_or_else(|| Error::invalid("invalid Python distribution name"))?;
        if self.distributions.contains_key(&key) {
            return Ok(());
        }
        if self.distributions.len() >= 32 {
            return Err(unsupported(
                "Python distribution closure exceeds 32 packages",
            ));
        }
        let mut found = None;
        let sites = self.metadata.site_packages.clone();
        for site in &sites {
            if !site.is_dir() {
                continue;
            }
            let site = std::fs::canonicalize(site)
                .map_err(|error| Error::internal("resolve Python site directory", error))?;
            let mut count = 0;
            for entry in std::fs::read_dir(&site)
                .map_err(|error| Error::internal("read Python distribution directory", error))?
            {
                self.check()?;
                count += 1;
                if count > MAX_FILES {
                    return Err(unsupported(
                        "Python distribution directory exceeds its entry bound",
                    ));
                }
                let entry = entry
                    .map_err(|error| Error::internal("read Python distribution entry", error))?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                let Some(stem) = name.strip_suffix(".dist-info") else {
                    continue;
                };
                let Some((prefix, _)) = stem.rsplit_once('-') else {
                    continue;
                };
                if normalized(prefix).as_ref() != Some(&key) {
                    continue;
                }
                let directory = contained(&site, Path::new(name))?;
                let metadata_path = contained(&site, &Path::new(name).join("METADATA"))?;
                let text = self.text(&metadata_path)?;
                let mut package = None;
                let mut version = None;
                let mut requirements = Vec::new();
                for line in text.lines().take_while(|line| !line.is_empty()) {
                    if let Some(value) = line.strip_prefix("Name: ") {
                        if package.replace(value.to_string()).is_some() {
                            return Err(unsupported("duplicate Python distribution name metadata"));
                        }
                    }
                    if let Some(value) = line.strip_prefix("Version: ") {
                        if version.replace(value.to_string()).is_some() {
                            return Err(unsupported(
                                "duplicate Python distribution version metadata",
                            ));
                        }
                    }
                    if let Some(value) = line.strip_prefix("Requires-Dist: ") {
                        let name = value
                            .split(|ch: char| !(ch.is_ascii_alphanumeric() || "-_.".contains(ch)))
                            .next()
                            .unwrap_or("");
                        if let Some(name) = normalized(name) {
                            requirements.push(name);
                        }
                    }
                }
                if package.as_deref().and_then(normalized).as_ref() != Some(&key) {
                    continue;
                }
                let version = version
                    .filter(|version| !version.is_empty() && version.len() <= 256)
                    .ok_or_else(|| {
                        unsupported("Python distribution version metadata is missing")
                    })?;
                if found.is_some() {
                    return Err(unsupported(
                        "ambiguous installed Python distribution metadata",
                    ));
                }
                found = Some((
                    site.clone(),
                    directory,
                    package.unwrap(),
                    version,
                    requirements,
                ));
            }
            if found.is_some() {
                break;
            }
        }
        let (site, directory, name, version, requirements) =
            found.ok_or_else(|| missing(requested, &self.metadata.site_packages))?;
        let mut metadata = BTreeMap::new();
        let mut files = BTreeSet::new();
        let mut roots = BTreeSet::new();
        for name in ["METADATA", "RECORD", "top_level.txt", "direct_url.json"] {
            let path = directory.join(name);
            if path.symlink_metadata().is_ok() {
                let path = contained(
                    &site,
                    path.strip_prefix(&site)
                        .expect("distribution metadata is contained"),
                )?;
                self.read(&path)?;
                let canonical = std::fs::canonicalize(&path).map_err(|error| {
                    Error::internal("resolve Python distribution metadata", error)
                })?;
                metadata.insert(canonical.clone(), self.originals[&canonical].clone());
            }
        }
        let direct_url = directory.join("direct_url.json");
        if direct_url.is_file() {
            let text = self.text(&direct_url)?;
            let value: serde_json::Value = serde_json::from_str(&text)
                .map_err(|_| unsupported("invalid Python direct URL metadata"))?;
            if value["dir_info"]["editable"] == true {
                return Err(unsupported(
                    "editable Python distributions are not supported",
                ));
            }
        }
        let record = directory.join("RECORD");
        if !record.is_file() {
            return Err(unsupported(
                "Python distribution requires an installed RECORD",
            ));
        }
        let text = self.text(&record)?;
        for (index, line) in text.lines().enumerate() {
            if index >= MAX_FILES {
                return Err(unsupported("installed Python RECORD exceeds its row bound"));
            }
            let fields = record_fields(line)?;
            let relative = PathBuf::from(&fields[0]);
            if relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            {
                continue;
            }
            let Some(first) = relative.components().next() else {
                continue;
            };
            let first = first.as_os_str().to_string_lossy();
            if first.ends_with(".dist-info") || first.ends_with(".data") {
                continue;
            }
            let root = first.strip_suffix(".py").unwrap_or(&first);
            if !identifier(root) {
                continue;
            }
            if matches!(
                relative.extension().and_then(|ext| ext.to_str()),
                Some("so" | "dylib" | "dll" | "pyd")
            ) {
                return Err(unsupported(
                    "native Python site-package extensions are not supported",
                ));
            }
            if relative
                .extension()
                .is_some_and(|ext| ext == "pyc" || ext == "pyo")
                || relative
                    .components()
                    .any(|part| part.as_os_str() == "__pycache__")
            {
                continue;
            }
            let path = contained(&site, &relative)?;
            if !path.is_file() {
                return Err(unsupported("installed Python RECORD names a non-file"));
            }
            if relative.extension().is_some_and(|ext| ext == "py") {
                roots.insert(root.to_string());
            }
            self.read(&path)?;
            files.insert(relative);
        }
        if roots.is_empty() {
            return Err(unsupported(
                "Python distribution has no recorded source modules",
            ));
        }
        for root in &roots {
            if STANDARD_ROOTS.contains(&root.as_str())
                || self.metadata.builtin_modules.contains(root)
                || self.metadata.stdlib.join(format!("{root}.py")).is_file()
                || self
                    .metadata
                    .stdlib
                    .join(root)
                    .join("__init__.py")
                    .is_file()
            {
                return Err(unsupported(
                    "Python distribution import root conflicts with the standard library",
                ));
            }
            if self.owners.insert(root.clone(), key.clone()).is_some() {
                return Err(unsupported("ambiguous Python distribution import root"));
            }
        }
        self.distributions.insert(
            key,
            Installed {
                report: Distribution {
                    name,
                    version,
                    metadata,
                    modules: roots.into_iter().collect(),
                },
                site,
                files,
                requirements,
            },
        );
        Ok(())
    }
    pub(crate) fn roots(&self) -> Vec<String> {
        self.owners.keys().cloned().collect()
    }
}

impl Graph<'_> {
    fn locate(
        &mut self,
        name: &str,
        from_package: bool,
    ) -> Result<Option<(PathBuf, PathBuf, bool, bool)>, Error> {
        self.check()?;
        if !module_name(name) {
            return Err(unsupported("Python module name exceeds its admitted form"));
        }
        if matches!(
            name.split('.').next().unwrap(),
            "gc" | "atexit"
                | "signal"
                | "_signal"
                | "ctypes"
                | "_ctypes"
                | "mmap"
                | "fcntl"
                | "resource"
                | "socket"
                | "_socket"
                | "_posixsubprocess"
                | "_multiprocessing"
                | "multiprocessing"
                | "subprocess"
        ) {
            return Err(unsupported(format!(
                "Python dependency {name} is prohibited"
            )));
        }
        if self
            .metadata
            .builtin_modules
            .iter()
            .any(|value| value == name)
            || self.metadata.native.contains_key(name)
        {
            self.native.insert(name.into());
            return Ok(None);
        }
        let root = name.split('.').next().unwrap();
        if !self.owners.contains_key(root)
            && !self.metadata.stdlib.join(format!("{root}.py")).is_file()
            && !self
                .metadata
                .stdlib
                .join(root)
                .join("__init__.py")
                .is_file()
        {
            let requirements = self
                .distributions
                .values()
                .flat_map(|distribution| distribution.requirements.iter().cloned())
                .collect::<BTreeSet<_>>();
            for requirement in requirements {
                if self.distributions.contains_key(&requirement) {
                    continue;
                }
                match self.install(&requirement) {
                    Ok(()) => (),
                    Err(error) if error.code == ExitCode::RuntimeUnavailable => continue,
                    Err(error) => return Err(error),
                }
                if self.owners.contains_key(root) {
                    break;
                }
            }
        }
        let relative = PathBuf::from(name.replace('.', "/"));
        let choices = [
            (relative.join("__init__.py"), true),
            (relative.with_extension("py"), false),
        ];
        if let Some(owner) = self.owners.get(root) {
            let distribution = &self.distributions[owner];
            for (relative, package) in choices {
                if distribution.files.contains(&relative) {
                    let path = contained(&distribution.site, &relative)?;
                    return Ok(Some((path, relative, false, package)));
                }
            }
            return Err(missing(name, &self.metadata.site_packages));
        }
        if from_package && !STANDARD_ROOTS.contains(&root) && root != "__future__" {
            return Err(unsupported(format!(
                "Python package dependency {root} is outside the admitted standard-library surface"
            )));
        }
        let library = std::fs::canonicalize(&self.metadata.stdlib)
            .map_err(|error| Error::internal("resolve Python standard library", error))?;
        for (relative, package) in choices {
            let path = library.join(&relative);
            if path.is_file() {
                let path = contained(&library, &relative)?;
                return Ok(Some((path, relative, true, package)));
            }
        }
        // A frozen implementation is pinned by the selected libpython identity;
        // its source is not necessarily installed.
        if matches!(
            name,
            "_frozen_importlib" | "_frozen_importlib_external" | "zipimport"
        ) {
            self.native.insert(name.into());
            return Ok(None);
        }
        Err(missing(name, &[self.metadata.stdlib.clone()]))
    }
    fn optional_child(&self, name: &str) -> bool {
        if !module_name(name) {
            return false;
        }
        let relative = PathBuf::from(name.replace('.', "/"));
        let root = name.split('.').next().unwrap();
        if let Some(owner) = self.owners.get(root) {
            let files = &self.distributions[owner].files;
            files.contains(&relative.with_extension("py"))
                || files.contains(&relative.join("__init__.py"))
        } else {
            self.metadata
                .stdlib
                .join(relative.with_extension("py"))
                .is_file()
                || self
                    .metadata
                    .stdlib
                    .join(relative)
                    .join("__init__.py")
                    .is_file()
        }
    }
    fn request_name(request: &Import, current: Option<(&str, bool)>) -> Result<String, Error> {
        if request.level == 0 {
            if !module_name(&request.module) {
                return Err(unsupported("invalid Python import request"));
            }
            return Ok(request.module.clone());
        }
        let (name, package) = current
            .ok_or_else(|| unsupported("relative Python function imports are not enabled"))?;
        let mut parts = name.split('.').collect::<Vec<_>>();
        if !package {
            parts.pop();
        }
        for _ in 1..request.level {
            if parts.pop().is_none() {
                return Err(unsupported("Python dependency imports outside its package"));
            }
        }
        if parts.is_empty() {
            return Err(unsupported("Python dependency imports outside its package"));
        }
        let mut result = parts.join(".");
        if !request.module.is_empty() {
            result.push('.');
            result.push_str(&request.module);
        }
        Ok(result)
    }
    fn visit(
        &mut self,
        name: &str,
        from_package: bool,
        visited: &mut BTreeSet<String>,
    ) -> Result<(), Error> {
        self.check()?;
        if visited.contains(name) {
            return Ok(());
        }
        if visited.len() >= MAX_FILES {
            return Err(unsupported("Python module graph exceeds 4096 nodes"));
        }
        let source = if let Some(source) = self.sources.get(name) {
            source.clone()
        } else {
            let Some((path, relative, stdlib, package)) = self.locate(name, from_package)? else {
                visited.insert(name.into());
                return Ok(());
            };
            let text = self.text(&path)?;
            let imports = self.metadata.analyze_dependency(&text, stdlib)?;
            let source = Source {
                path,
                relative,
                stdlib,
                package,
                imports,
            };
            self.sources.insert(name.into(), source.clone());
            source
        };
        visited.insert(name.into());
        if let Some((parent, _)) = name.rsplit_once('.') {
            self.visit(parent, !source.stdlib, visited)?;
        }
        for request in &source.imports {
            let dependency = Self::request_name(request, Some((name, source.package)))?;
            match self.visit(&dependency, !source.stdlib, visited) {
                Ok(()) => (),
                Err(error) if source.stdlib && error.code == ExitCode::RuntimeUnavailable => {
                    continue;
                }
                Err(error) => return Err(error),
            }
            for child in &request.names {
                let child = format!("{dependency}.{child}");
                if self.optional_child(&child) {
                    self.visit(&child, !source.stdlib, visited)?;
                }
            }
        }
        Ok(())
    }
    pub(crate) fn admit(&mut self, requests: &[Import]) -> Result<Admitted, Error> {
        let mut internal = BTreeSet::new();
        let mut public = BTreeSet::new();
        for request in requests {
            let name = Self::request_name(request, None)?;
            self.visit(&name, false, &mut internal)?;
            public.insert(name.clone());
            if let Some((root, _)) = name.split_once('.') {
                public.insert(root.into());
            }
            for child in &request.names {
                let child = format!("{name}.{child}");
                if self.optional_child(&child) {
                    self.visit(&child, false, &mut internal)?;
                    public.insert(child);
                }
            }
        }
        for name in &internal {
            if self.sources.get(name).is_some_and(|source| !source.stdlib)
                || STANDARD_ROOTS.contains(&name.split('.').next().unwrap())
            {
                public.insert(name.clone());
            }
        }
        let stdlib = internal
            .iter()
            .filter(|name| self.sources.get(*name).is_some_and(|source| source.stdlib))
            .cloned()
            .collect();
        Ok(Admitted {
            internal,
            stdlib,
            public,
        })
    }
    pub(crate) fn snapshot(
        &mut self,
        root: &Path,
        inventory: &mut Inventory,
    ) -> Result<(Vec<PathBuf>, serde_json::Value), Error> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let library = root.join("source_stdlib");
        let packages = root.join("source_packages");
        std::fs::create_dir(&library)
            .and_then(|_| std::fs::create_dir(&packages))
            .map_err(|error| Error::internal("create Python source snapshots", error))?;
        let mut copies = BTreeMap::new();
        for (name, source) in &self.sources {
            // CPython needs the complete bootstrap codec package before graph
            // initialization. Its original files are already exactly pinned
            // and readable in the runtime inventory; do not shadow it with a
            // partial source snapshot.
            if source.stdlib && (name == "encodings" || name.starts_with("encodings.")) {
                continue;
            }
            copies.insert(
                source.path.clone(),
                if source.stdlib {
                    library.join(&source.relative)
                } else {
                    packages.join(&source.relative)
                },
            );
        }
        for distribution in self.distributions.values() {
            for relative in &distribution.files {
                copies.insert(distribution.site.join(relative), packages.join(relative));
            }
        }
        for (original, target) in copies {
            self.check()?;
            let data = self.read(&original)?;
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| Error::internal("create Python snapshot directory", error))?;
            }
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o400)
                .open(&target)
                .map_err(|error| Error::internal("create Python source snapshot", error))?;
            file.write_all(&data)
                .and_then(|_| file.sync_all())
                .map_err(|error| Error::internal("write Python source snapshot", error))?;
            inventory.add_file(&target)?;
            let mut parent = target.parent();
            while let Some(directory) = parent {
                inventory.directories.insert(directory.into());
                if directory == root {
                    break;
                }
                parent = directory.parent();
            }
        }
        let info = serde_json::json!({"distributions":self.distributions.values().map(|distribution|&distribution.report).collect::<Vec<_>>(),"source_files":self.originals});
        Ok((vec![library, packages], info))
    }
}
impl Admitted {
    pub(crate) fn prepare(self, paths: &[PathBuf]) -> Prepared {
        Prepared {
            paths: paths.into(),
            internal: self.internal.into_iter().collect(),
            stdlib: self.stdlib.into_iter().collect(),
            public: self.public.into_iter().collect(),
        }
    }
}

/// Refuse stale runtime/source identities before results leave the process.
pub(crate) fn verify_originals(info: &serde_json::Value) -> Result<(), Error> {
    for field in ["runtime_files", "source_files"] {
        let files = info[field]
            .as_object()
            .filter(|files| files.len() <= MAX_FILES)
            .ok_or_else(|| Error::invalid("invalid Python dependency identity"))?;
        for (name, expected) in files {
            let stale = || {
                Error::invalid(format!(
                    "Python dependency changed since preparation: {name}"
                ))
            };
            let expected = expected
                .as_str()
                .filter(|hash| {
                    hash.len() == 64
                        && hash
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
                .ok_or_else(stale)?;
            let path = Path::new(name);
            if !path.is_absolute() || path.canonicalize().map_err(|_| stale())? != path {
                return Err(stale());
            }
            let data = super::isolation::read_bounded(path).map_err(|_| stale())?;
            if format!("{:x}", Sha256::digest(data)) != expected {
                return Err(stale());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dependency_identity_rejects_changed_or_missing_originals() {
        struct Temporary(PathBuf);
        impl Drop for Temporary {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = Temporary(std::env::temp_dir().join(format!(
                "snail-source-identity-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
        std::fs::create_dir(&root.0).unwrap();
        let path = root.0.canonicalize().unwrap().join("values.py");
        std::fs::write(&path, "VALUE = 1\n").unwrap();
        let hash = format!("{:x}", Sha256::digest(b"VALUE = 1\n"));
        for field in ["runtime_files", "source_files"] {
            let mut info = serde_json::json!({"runtime_files":{},"source_files":{}});
            info[field] = serde_json::json!({path.to_str().unwrap():hash});
            verify_originals(&info).unwrap();
            std::fs::write(&path, "VALUE = 2\n").unwrap();
            let error = verify_originals(&info).unwrap_err();
            assert_eq!(error.code, ExitCode::InvalidManifest);
            assert!(error.to_string().contains("changed since preparation"));
            std::fs::remove_file(&path).unwrap();
            assert_eq!(
                verify_originals(&info).unwrap_err().code,
                ExitCode::InvalidManifest
            );
            std::fs::write(&path, "VALUE = 1\n").unwrap();
        }
    }
}
