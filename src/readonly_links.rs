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
        let mut directories = configured.to_vec();
        discover(&repo, Path::new(""), configured, &mut directories, &mut 0)?;
        for relative in directories {
            let path = repo.join(&relative);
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
            links.0.insert(relative, target);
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
        if !links.0.is_empty() {
            require_platform(cfg!(target_os = "macos"))?;
            let mut count = 0;
            for relative in links.0.keys() {
                inspect_links(&repo, relative, &mut count)?;
            }
        }
        Ok(links)
    }
    pub fn targets(&self) -> impl Iterator<Item = &PathBuf> {
        self.0.values()
    }
    pub fn unchanged(&self, repo: &Path) -> bool {
        self.0.iter().all(|(p, target)| {
            fs::canonicalize(repo.join(p)).is_ok_and(|current| &current == target)
        })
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

fn discover(
    repo: &Path,
    relative: &Path,
    configured: &[PathBuf],
    found: &mut Vec<PathBuf>,
    count: &mut usize,
) -> Result<(), Error> {
    for entry in fs::read_dir(repo.join(relative))
        .map_err(|_| Error::invalid("cannot inspect dependency directories"))?
    {
        let entry = entry.map_err(|_| Error::invalid("cannot inspect dependency directories"))?;
        *count += 1;
        if *count > 100_000 || found.len() > 256 {
            return Err(Error::invalid(
                "dependency directory discovery limit exceeded",
            ));
        }
        let path = relative.join(entry.file_name());
        if configured.iter().any(|p| path.starts_with(p))
            || [".git", "target", ".next", "dist"]
                .iter()
                .any(|p| entry.file_name() == *p)
        {
            continue;
        }
        if entry.file_name() == "node_modules" {
            found.push(path);
        } else if entry
            .file_type()
            .map_err(|_| Error::invalid("cannot inspect dependency directory"))?
            .is_dir()
        {
            discover(repo, &path, configured, found, count)?;
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    #[test]
    #[cfg(target_os = "macos")]
    fn dependency_directories_are_linked_without_reading_their_contents() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(repo.join("node_modules/tool")).unwrap();
        fs::create_dir_all(repo.join("vendor")).unwrap();
        fs::write(repo.join("src/f.js"), "function f() {}\n").unwrap();
        fs::File::create(repo.join("node_modules/tool/large.dat"))
            .unwrap()
            .set_len(513 * 1024 * 1024)
            .unwrap();
        fs::write(repo.join("vendor/data.json"), "{}").unwrap();
        let links = Links::new(&repo, &["vendor".into()], &[repo.join("src/f.js")]).unwrap();
        let copy = root.path().join("copy");
        fs::create_dir(&copy).unwrap();
        links.install(&copy).unwrap();
        for relative in ["node_modules", "vendor"] {
            assert!(
                fs::symlink_metadata(copy.join(relative))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                fs::canonicalize(copy.join(relative)).unwrap(),
                fs::canonicalize(repo.join(relative)).unwrap()
            );
            assert!(links.contains(Path::new(relative)));
        }
        assert_eq!(
            fs::metadata(copy.join("node_modules/tool/large.dat"))
                .unwrap()
                .len(),
            513 * 1024 * 1024
        );
        assert!(!links.contains(Path::new("src/f.js")));
        assert!(links.unchanged(&repo));
        for source in [
            repo.join("node_modules/tool/large.dat"),
            repo.join("test.js"),
        ] {
            if !source.exists() {
                fs::write(&source, "function f() {}").unwrap();
            }
            assert!(Links::new(&repo, &[], &[source]).is_err());
        }
        for relative in ["", "..", "src/../vendor", "/vendor", ".git"] {
            assert!(validate_paths(&[relative.into()]).is_err(), "{relative}");
        }
        assert!(Links::new(&repo, &["missing".into()], &[]).is_err());
    }
}

#[cfg(all(test, target_os = "macos"))]
mod workspace_regressions {
    use super::*;
    #[test]
    fn dependency_package_links_cannot_point_back_into_repository_sources() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        fs::create_dir_all(repo.join("packages/pkg")).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/f.js"), "function f() {}\n").unwrap();
        fs::create_dir_all(repo.join("node_modules")).unwrap();
        for (relative, name, configured) in [
            ("node_modules/pkg", "pkg", vec![]),
            ("node_modules/@scope/pkg", "@scope/pkg", vec![]),
            ("node_modules/outer/node_modules/inner", "inner", vec![]),
            ("vendor/local", "local", vec![PathBuf::from("vendor")]),
        ] {
            fs::create_dir_all(repo.join(relative).parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(repo.join("packages/pkg"), repo.join(relative)).unwrap();
            let result = Links::new(&repo, &configured, &[repo.join("src/f.js")]);
            assert!(
                result.is_err(),
                "workspace package {name} must not run original source outside the copy"
            );
            let error = result.err().unwrap().to_string();
            assert!(error.contains(name), "{error}");
            fs::remove_file(repo.join(relative)).unwrap();
        }
    }
}

fn require_platform(macos: bool) -> Result<(), Error> {
    if macos {
        Ok(())
    } else {
        Err(Error::new(
            crate::error::ExitCode::RuntimeUnavailable,
            "read-only dependency links need macOS",
        ))
    }
}
fn inspect_links(repo: &Path, relative: &Path, count: &mut usize) -> Result<(), Error> {
    *count += 1;
    if *count > 1_000_000 {
        return Err(Error::invalid("dependency link inspection limit exceeded"));
    }
    let path = repo.join(relative);
    let metadata = fs::symlink_metadata(&path)
        .map_err(|_| Error::invalid("cannot inspect dependency link"))?;
    if metadata.file_type().is_symlink() {
        let target = fs::canonicalize(&path)
            .map_err(|_| Error::invalid("cannot resolve dependency link"))?;
        if let Ok(within) = target.strip_prefix(repo)
            && !within.components().any(|c| c.as_os_str() == "node_modules")
        {
            let components = relative.iter().collect::<Vec<_>>();
            let after = components
                .iter()
                .rposition(|c| *c == "node_modules")
                .map(|i| &components[i + 1..]);
            let name = match after {
                Some([scope, package, ..]) if scope.to_string_lossy().starts_with('@') => {
                    format!("{}/{}", scope.to_string_lossy(), package.to_string_lossy())
                }
                Some([name, ..]) => name.to_string_lossy().into_owned(),
                _ => relative
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            };
            return Err(Error::invalid(format!(
                "dependency package {name} resolves into the repo outside node_modules"
            )));
        }
    } else if metadata.is_dir() {
        for entry in fs::read_dir(&path)
            .map_err(|_| Error::invalid("cannot inspect dependency directory"))?
        {
            let entry = entry.map_err(|_| Error::invalid("cannot inspect dependency directory"))?;
            inspect_links(repo, &relative.join(entry.file_name()), count)?;
        }
    }
    Ok(())
}
#[cfg(test)]
mod platform_tests {
    #[test]
    fn dependency_links_require_the_supported_platform() {
        let error = super::require_platform(false).unwrap_err();
        assert_eq!(error.code, crate::error::ExitCode::RuntimeUnavailable);
        assert_eq!(error.to_string(), "read-only dependency links need macOS");
        assert!(super::require_platform(true).is_ok());
    }
}
