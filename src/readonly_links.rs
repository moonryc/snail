//! Dependency links for caller-trusted repository tools, not candidate capabilities.
use crate::error::Error;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Default)]
pub(crate) struct Links(BTreeMap<PathBuf, PathBuf>);
impl Links {
    pub fn new(repo: &Path, configured: &[PathBuf], sources: &[PathBuf]) -> Result<Self, Error> {
        validate_paths(configured)?;
        let repo = fs::canonicalize(repo)
            .map_err(|_| Error::invalid("cannot resolve dependency repository"))?;
        let mut links = Self::default();
        for relative in std::iter::once(Path::new("node_modules"))
            .chain(configured.iter().map(PathBuf::as_path))
        {
            let path = repo.join(relative);
            if !path.exists()
                && relative == Path::new("node_modules")
                && !configured.iter().any(|p| p == relative)
            {
                continue;
            }
            let target = fs::canonicalize(&path).map_err(|_| {
                Error::invalid("link_readonly must name existing dependency directories")
            })?;
            if !target.is_dir() || !target.starts_with(&repo) || target == repo {
                return Err(Error::invalid(
                    "link_readonly must name dependency directories inside the repo",
                ));
            }
            for source in sources {
                let source = fs::canonicalize(source)
                    .map_err(|_| Error::invalid("cannot resolve code_file for dependency links"))?;
                let parent = source.parent().unwrap();
                if target.starts_with(parent)
                    || source.starts_with(&target)
                    || path.starts_with(parent)
                {
                    return Err(Error::invalid(
                        "link_readonly directory overlaps the code_file directory tree or contains the code_file",
                    ));
                }
            }
            links.0.insert(relative.to_owned(), target);
        }
        let paths = links.0.keys().collect::<Vec<_>>();
        for (i, a) in paths.iter().enumerate() {
            if paths[i + 1..]
                .iter()
                .any(|b| a.starts_with(b) || b.starts_with(a))
            {
                return Err(Error::invalid("link_readonly directories must not overlap"));
            }
        }
        Ok(links)
    }
    pub fn contains(&self, relative: &Path) -> bool {
        self.0.keys().any(|p| relative.starts_with(p))
    }
    pub fn install(&self, copy: &Path) -> Result<(), Error> {
        for (relative, target) in &self.0 {
            let destination = copy.join(relative);
            fs::create_dir_all(destination.parent().unwrap())
                .map_err(|_| Error::invalid("cannot create dependency link parent"))?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, destination)
                .map_err(|_| Error::invalid("cannot create read-only dependency link"))?;
            #[cfg(not(unix))]
            return Err(Error::invalid("dependency links require Unix"));
        }
        Ok(())
    }
    pub fn write_denials(&self) -> String {
        self.0
            .values()
            .map(|p| {
                format!(
                    "(deny file-write* (subpath {}))\n",
                    serde_json::json!(p.to_string_lossy())
                )
            })
            .collect()
    }
}

pub(crate) fn validate_paths(paths: &[PathBuf]) -> Result<(), Error> {
    if paths.len() > 32
        || paths.iter().any(|p| {
            p.as_os_str().is_empty()
                || p.is_absolute()
                || p.components()
                    .any(|c| !matches!(c, Component::Normal(v) if v != ".git"))
        })
    {
        return Err(Error::invalid(
            "link_readonly accepts at most 32 repo-relative directories without traversal or .git",
        ));
    }
    Ok(())
}
