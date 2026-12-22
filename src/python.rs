//! Selected-environment metadata and source admission. Submitted source is only
//! parsed here; execution belongs to the native, isolated adapter.
use crate::error::{Error, ExitCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[cfg(snail_python_native)]
pub(crate) mod canonical;
#[cfg(snail_python_native)]
pub(crate) mod dependencies;
#[cfg(snail_python_native)]
pub(crate) mod doctor;
// Shared by the Python worker and the macOS SQLite worker.
#[cfg(any(snail_python_native, target_os = "macos", test))]
pub(crate) mod input_policy;
#[cfg(any(snail_python_native, target_os = "macos", test))]
pub(crate) mod inputs;
#[cfg(snail_python_native)]
pub(crate) mod isolation;
#[cfg(snail_python_native)]
pub(crate) mod native;
#[cfg(snail_python_native)]
pub(crate) mod worker;

const ANALYSIS: &str = include_str!("python_analysis.py");
const METADATA: &str = r#"
import sys, sysconfig, os, json
selected = sys.argv[1]
config = os.path.join(os.path.dirname(os.path.dirname(selected)), 'pyvenv.cfg')
venv = os.path.dirname(config) if os.path.isfile(config) else None
root = venv or sys.prefix
libdir = sysconfig.get_config_var('LIBDIR')
name = sysconfig.get_config_var('LDLIBRARY')
candidates = [os.path.join(libdir, name)] if libdir and name else []
candidates += [os.path.join(sys.base_prefix, 'Python')]
library = next((os.path.realpath(p) for p in candidates if os.path.isfile(p)), None)
stdlib = sysconfig.get_path('stdlib')
dynload = os.path.join(stdlib, 'lib-dynload')
native = {}
if os.path.isdir(dynload):
    for file in os.listdir(dynload):
        name = file.split('.')[0]
        if name in ('math', '_bisect', '_heapq', '_struct', '_json', 'unicodedata') and file.endswith('.so'):
            native[name] = os.path.realpath(os.path.join(dynload, file))
site = [os.path.join(root, 'lib', 'python3.12', 'site-packages')]
configuration = None
if venv:
    with open(config, encoding='utf-8', newline='') as file:
        configuration = file.read(65537)
    if len(configuration.encode('utf-8')) > 65536:
        raise ValueError('environment configuration exceeds 64 KiB')
settings = {}
for row in (configuration or '').splitlines():
    if '=' in row:
        key, value = row.split('=', 1)
        settings[key.strip().lower()] = value.strip().lower()
if settings.get('include-system-site-packages') == 'true':
    site.append(os.path.join(sys.base_prefix, 'lib', 'python3.12', 'site-packages'))
json.dump(dict(executable=os.path.realpath(sys.executable), version='.'.join(map(str, sys.version_info[:3])),
    implementation=sys.implementation.name, abi=sysconfig.get_config_var('SOABI'),
    shared=bool(sysconfig.get_config_var('Py_ENABLE_SHARED') or sysconfig.get_config_var('PYTHONFRAMEWORK')),
    debug=bool(sysconfig.get_config_var('Py_DEBUG')),
    free_threaded=bool(sysconfig.get_config_var('Py_GIL_DISABLED')),
    trace_refs=bool(sysconfig.get_config_var('Py_TRACE_REFS')),
    pointer_bits=8*sysconfig.get_config_var('SIZEOF_VOID_P'), library=library,
    environment_root=root, base_root=sys.base_prefix, stdlib=stdlib,
    include=sysconfig.get_path('include'), native=native, builtin_modules=sorted(sys.builtin_module_names), site_packages=site,
    configuration=configuration), sys.stdout, ensure_ascii=True)
"#;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    pub interpreter: PathBuf,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Metadata {
    pub selected: PathBuf,
    pub resolved: PathBuf,
    pub version: String,
    pub implementation: String,
    pub abi: String,
    pub library: PathBuf,
    pub environment_root: PathBuf,
    pub base_root: PathBuf,
    pub stdlib: PathBuf,
    pub include: PathBuf,
    pub site_packages: Vec<PathBuf>,
    pub native: BTreeMap<String, PathBuf>,
    pub builtin_modules: Vec<String>,
    pub configuration: Option<String>,
    pub file_hashes: BTreeMap<PathBuf, String>,
}
#[cfg(snail_python_native)]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuntimeSettings {
    pub gc_enabled: bool,
    pub gc_thresholds: [i64; 3],
    pub gc_frozen_objects: u64,
    pub recursion_limit: u32,
    pub thread_switch_interval_seconds: f64,
    pub live_os_threads: u64,
    pub monitoring_active_tool_ids: Vec<u8>,
    pub monitoring_events: [u64; 6],
}
#[cfg(snail_python_native)]
impl RuntimeSettings {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if !self.gc_enabled
            || self.recursion_limit == 0
            || self.live_os_threads == 0
            || !self.monitoring_active_tool_ids.is_empty()
            || self.monitoring_events.iter().any(|mask| *mask != 0)
            || !self.thread_switch_interval_seconds.is_finite()
            || self.thread_switch_interval_seconds <= 0.0
        {
            return Err(Error::new(
                ExitCode::Unsupported,
                "invalid Python interpreter settings",
            ));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Import {
    pub module: String,
    pub names: Vec<String>,
    pub level: u32,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Declaration {
    pub code: String,
    pub entry: String,
    pub ast: String,
    pub indent: String,
    pub receiver: Option<String>,
    pub decorators: Vec<String>,
    pub imports: Vec<Import>,
    pub receiver_prefix: Option<String>,
    pub receiver_comma: bool,
}
/// Internal process dispatch, called before CLI parsing and usage collection.
#[doc(hidden)]
pub fn worker_dispatch() -> Option<u8> {
    let mut args = std::env::args_os();
    args.next();
    let command = args.next();
    let doctor = command.as_deref() == Some(std::ffi::OsStr::new("__snail-python-doctor"));
    if !doctor && command.as_deref() != Some(std::ffi::OsStr::new("__snail-python-worker")) {
        return None;
    }
    #[cfg(snail_python_native)]
    let result = if doctor {
        match (args.next(), args.next(), args.next()) {
            (Some(plan), Some(root), None) => doctor::run_child(plan.into(), root.into()),
            _ => Err(Error::invalid("invalid Python doctor invocation")),
        }
    } else {
        match (args.next(), args.next()) {
            (Some(path), None) => worker::run(path.into()),
            _ => Err(Error::invalid("invalid Python worker invocation")),
        }
    };
    #[cfg(not(snail_python_native))]
    let result: Result<(), Error> = Err(unavailable("this build has no native Python adapter"));
    match result {
        Ok(()) => Some(0),
        Err(error) => {
            let response = json!({"ready":false,"unsupported":error.code==ExitCode::Unsupported,"unavailable":error.code==ExitCode::RuntimeUnavailable,"invalid":error.code==ExitCode::InvalidManifest,"error":error.to_string()});
            let _ = writeln!(std::io::stdout().lock(), "{response}");
            Some(error.code as u8)
        }
    }
}
fn unavailable(message: impl Into<String>) -> Error {
    Error::new(ExitCode::RuntimeUnavailable, message)
}
fn resolve(program: &Path, base: &Path) -> Result<PathBuf, Error> {
    if program.is_absolute() {
        return Ok(program.to_path_buf());
    }
    if program.components().count() > 1 {
        return Ok(base.join(program));
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|root| root.join(program))
        .find(|file| file.is_file())
        .ok_or_else(|| unavailable("selected Python interpreter not found on PATH"))
}
/// A bounded, metadata-only subprocess, with no installed package imports.
fn probe(
    program: &Path,
    script: &str,
    args: &[&std::ffi::OsStr],
    input: &Value,
) -> Result<Value, Error> {
    let mut command = Command::new(program);
    command
        .args(["-I", "-S", "-B", "-c", script])
        .args(args)
        .env_clear()
        .env("LANG", "C.UTF-8")
        .env("TZ", "UTC")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|_| unavailable("cannot start selected Python metadata probe"))?;
    let pid = child.id();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let input =
        serde_json::to_vec(input).map_err(|e| Error::internal("encode Python analysis", e))?;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let write = stdin.write_all(&input);
        drop(stdin);
        let mut bytes = Vec::new();
        let read = stdout.take(1024 * 1024 + 1).read_to_end(&mut bytes);
        let status = child.wait();
        let result = if write.is_ok()
            && read.is_ok()
            && status.is_ok_and(|s| s.success())
            && bytes.len() <= 1024 * 1024
        {
            serde_json::from_slice(&bytes).map_err(|_| "invalid Python metadata response")
        } else {
            Err("Python metadata probe failed or exceeded its output limit")
        };
        let _ = tx.send(result);
    });
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(result) => result.map_err(unavailable),
        Err(_) => {
            #[cfg(unix)]
            {
                unsafe extern "C" {
                    fn kill(pid: i32, signal: i32) -> i32;
                }
                if let Ok(pid) = i32::try_from(pid) {
                    // SAFETY: this is the owned child's newly created group.
                    unsafe {
                        kill(-pid, 9);
                    }
                }
            }
            Err(unavailable(
                "Python metadata probe exceeded its wall deadline",
            ))
        }
    }
}
fn identity(path: &Path) -> Result<String, Error> {
    let file = std::fs::File::open(path)
        .map_err(|_| unavailable("cannot read selected Python runtime file"))?;
    if !file
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() <= 64 * 1024 * 1024)
    {
        return Err(unavailable(
            "Python runtime file is not a bounded regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(64 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unavailable("cannot hash selected Python runtime file"))?;
    if bytes.len() > 64 * 1024 * 1024 {
        return Err(unavailable("Python runtime file exceeds 64 MiB"));
    }
    Ok(format!("{:x}", Sha256::digest(bytes)))
}
impl Metadata {
    pub fn discover(program: &Path, base: &Path) -> Result<Self, Error> {
        let selected = resolve(program, base)?;
        let selected = if selected.is_absolute() {
            selected
        } else {
            std::env::current_dir()
                .map_err(|e| Error::internal("resolve Python executable", e))?
                .join(selected)
        };
        let resolved = std::fs::canonicalize(&selected)
            .map_err(|_| unavailable("selected Python interpreter does not exist"))?;
        let raw = probe(&selected, METADATA, &[selected.as_os_str()], &Value::Null)?;
        if raw["executable"]
            .as_str()
            .and_then(|path| std::fs::canonicalize(path).ok())
            .as_ref()
            != Some(&resolved)
        {
            return Err(unavailable(
                "selected Python launcher is not the CPython binary; select its executable directly",
            ));
        }
        if raw["implementation"] != "cpython"
            || raw["version"]
                .as_str()
                .is_none_or(|v| !v.starts_with("3.12."))
            || raw["debug"] != false
            || raw["free_threaded"] != false
            || raw["trace_refs"] != false
            || raw["pointer_bits"] != 64
        {
            return Err(unavailable(
                "Python requires a release, GIL-enabled 64-bit CPython 3.12 build",
            ));
        }
        if raw["shared"] != true || !raw["library"].is_string() {
            return Err(unavailable(
                "selected build has no compatible shared libpython; use a shared CPython install (python.org framework, Homebrew or conda)",
            ));
        }
        let path = |name: &str| {
            raw[name]
                .as_str()
                .map(PathBuf::from)
                .ok_or_else(|| unavailable("incomplete Python runtime metadata"))
        };
        let mut metadata = Self {
            selected,
            resolved,
            version: raw["version"].as_str().unwrap().into(),
            implementation: "cpython".into(),
            abi: raw["abi"]
                .as_str()
                .ok_or_else(|| unavailable("missing Python ABI"))?
                .into(),
            library: path("library")?,
            environment_root: path("environment_root")?,
            base_root: path("base_root")?,
            stdlib: path("stdlib")?,
            include: path("include")?,
            native: serde_json::from_value(raw["native"].clone())
                .map_err(|e| Error::internal("decode Python native inventory", e))?,
            builtin_modules: serde_json::from_value(raw["builtin_modules"].clone())
                .map_err(|e| Error::internal("decode Python builtin inventory", e))?,
            site_packages: serde_json::from_value(raw["site_packages"].clone())
                .map_err(|e| Error::internal("decode Python environment", e))?,
            configuration: raw["configuration"].as_str().map(str::to_owned),
            file_hashes: BTreeMap::new(),
        };
        if metadata.builtin_modules.len() > 4096
            || metadata.builtin_modules.iter().any(|name| {
                name.is_empty()
                    || name.len() > 256
                    || !name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            })
        {
            return Err(unavailable("invalid Python builtin inventory"));
        }
        for file in [&metadata.resolved, &metadata.library]
            .into_iter()
            .chain(metadata.native.values())
        {
            metadata.file_hashes.insert(file.clone(), identity(file)?);
        }
        let config = metadata.environment_root.join("pyvenv.cfg");
        if let Some(configuration) = &metadata.configuration {
            let observed = identity(&config)?;
            if observed != format!("{:x}", Sha256::digest(configuration.as_bytes())) {
                return Err(Error::new(
                    ExitCode::InvalidManifest,
                    "Python environment configuration changed during admission",
                ));
            }
            metadata.file_hashes.insert(config, observed);
        }
        Ok(metadata)
    }
    pub(crate) fn validate_selection(&self) -> Result<(), Error> {
        if std::fs::canonicalize(&self.selected).ok().as_ref() != Some(&self.resolved)
            || self.environment_root.join("pyvenv.cfg").is_file() != self.configuration.is_some()
        {
            return Err(Error::new(
                ExitCode::InvalidManifest,
                "selected Python environment changed since admission",
            ));
        }
        Ok(())
    }
    pub fn validate_identity(&self) -> Result<(), Error> {
        self.validate_selection()?;
        for (path, hash) in &self.file_hashes {
            if identity(path)? != *hash {
                return Err(Error::new(
                    ExitCode::InvalidManifest,
                    "Python runtime file changed since admission",
                ));
            }
        }
        Ok(())
    }
    pub fn analyze(
        &self,
        source: &str,
        entry: Option<&str>,
        packages: &[String],
    ) -> Result<Declaration, Error> {
        self.analyze_request(json!({"source":source,"entry":entry,"packages":packages}))
    }
    #[cfg(any(snail_python_native, test))]
    pub(crate) fn analyze_dependency(
        &self,
        source: &str,
        trusted_stdlib: bool,
    ) -> Result<Vec<Import>, Error> {
        let answer = probe(
            &self.selected,
            ANALYSIS,
            &[],
            &json!({"module_source":source,"trusted_stdlib":trusted_stdlib}),
        )?;
        if answer["ok"] != true {
            return Err(Error::new(
                ExitCode::Unsupported,
                answer["error"]
                    .as_str()
                    .unwrap_or("Python dependency source is unsupported"),
            ));
        }
        let imports: Vec<Import> = serde_json::from_value(answer["imports"].clone())
            .map_err(|error| Error::internal("decode Python dependency imports", error))?;
        if imports.len() > 4096
            || imports.iter().any(|request| {
                request.module.len() > 1024 || request.names.len() > 4096 || request.level > 256
            })
        {
            return Err(Error::new(
                ExitCode::Unsupported,
                "Python dependency import limits exceeded",
            ));
        }
        Ok(imports)
    }
    pub(crate) fn scaffold(
        &self,
        source: &str,
        file: Option<(&str, usize, usize)>,
    ) -> Result<(Declaration, Vec<Value>), Error> {
        self.validate_identity()?;
        let mut request = json!({"source":source,"range_only":true,"scaffold":true});
        if let Some((full, start, end)) = file {
            request["file"] = full.into();
            request["start"] = start.into();
            request["end"] = end.into();
        }
        let mut answer = probe(&self.selected, ANALYSIS, &[], &request)?;
        Self::range_result(&answer)?;
        let types:Vec<Value>=serde_json::from_value(answer["input_types"].take()).map_err(|_|Error::new(ExitCode::Usage,"Python init requires fixed positional arguments with simple inert string annotations; specify the input schema manually for other signatures"))?;
        answer.as_object_mut().unwrap().remove("ok");
        let declaration = serde_json::from_value(answer)
            .map_err(|error| Error::internal("decode Python scaffold", error))?;
        Ok((declaration, types))
    }
    pub(crate) fn analyze_code_file(
        &self,
        source: &str,
        file: &str,
        start: usize,
        end: usize,
        entry: Option<&str>,
    ) -> Result<Declaration, Error> {
        self.validate_identity()?;
        let mut answer = probe(
            &self.selected,
            ANALYSIS,
            &[],
            &json!({"source":source,"file":file,"start":start,"end":end,"entry":entry,"range_only":true}),
        )?;
        Self::range_result(&answer)?;
        answer.as_object_mut().unwrap().remove("ok");
        serde_json::from_value(answer)
            .map_err(|error| Error::internal("decode Python source range", error))
    }
    pub(crate) fn restore_code_file(
        &self,
        declaration: &Declaration,
        candidate: &str,
    ) -> Result<String, Error> {
        self.validate_identity()?;
        let answer = probe(
            &self.selected,
            ANALYSIS,
            &[],
            &json!({"source":candidate,"restore":declaration}),
        )?;
        Self::range_result(&answer)?;
        answer["source"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::invalid("invalid Python source replacement"))
    }
    fn range_result(answer: &Value) -> Result<(), Error> {
        if answer["ok"] == true {
            return Ok(());
        }
        Err(Error::new(
            if answer["invalid"] == true {
                ExitCode::InvalidManifest
            } else {
                ExitCode::Unsupported
            },
            answer["error"]
                .as_str()
                .unwrap_or("Python source range is unsupported"),
        ))
    }
    pub fn analyze_range(
        &self,
        file: &str,
        start: usize,
        end: usize,
        entry: Option<&str>,
        packages: &[String],
    ) -> Result<Declaration, Error> {
        self.analyze_request(json!({"source":"", "file":file,"start":start,"end":end,"entry":entry,"packages":packages}))
    }
    fn analyze_request(&self, request: Value) -> Result<Declaration, Error> {
        let mut answer = probe(&self.selected, ANALYSIS, &[], &request)?;
        if answer["ok"] != true {
            return Err(Error::new(
                ExitCode::Unsupported,
                answer["error"]
                    .as_str()
                    .unwrap_or("Python declaration not supported"),
            ));
        }
        answer.as_object_mut().unwrap().remove("ok");
        serde_json::from_value(answer).map_err(|e| Error::internal("decode Python declaration", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn runtime() -> Metadata {
        let selected = std::env::var_os("SNAIL_TEST_PYTHON").unwrap_or_else(|| "python3.12".into());
        Metadata::discover(Path::new(&selected), &std::env::current_dir().unwrap()).unwrap()
    }
    #[test]
    fn surrounding_imports_and_helpers_have_an_actionable_diagnostic() {
        let metadata = runtime();
        for source in [
            "import math\ndef f(xs):\n    return xs\n",
            "def helper(xs):\n    return xs\ndef f(xs):\n    return helper(xs)\n",
        ] {
            let error = metadata.analyze(source, Some("f"), &[]).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("imports/helpers must be inside the function"),
                "{error}"
            );
        }
    }
    #[test]
    fn selected_shared_python_metadata_and_pure_declaration() {
        let runtime = runtime();
        runtime.validate_identity().unwrap();
        let declaration = runtime
            .analyze("def f(xs):\n    return sorted(xs)\n", Some("f"), &[])
            .unwrap();
        assert_eq!(declaration.entry, "f");
        assert!(declaration.receiver.is_none());
    }
    #[test]
    fn dependency_analysis_preserves_relative_module_requests_without_execution() {
        let runtime = runtime();
        let imports = runtime
            .analyze_dependency(
                "from .values import total\ndef f(xs):\n    return total(xs)\n",
                false,
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(imports).unwrap(),
            json!([{"module":"values","names":["total"],"level":1}])
        );
        runtime
            .analyze_dependency("def f(xs):\n    return isinstance(xs, list)\n", false)
            .unwrap();
        runtime
            .analyze_dependency(
                "raise RuntimeError('initialization is not discovery')\n",
                false,
            )
            .unwrap();
        assert!(runtime.analyze_dependency("import gc\n", false).is_err());
        assert!(
            runtime
                .analyze_dependency("def f(xs):\n    return eval(xs)\n", false)
                .is_err()
        );
        runtime.analyze_dependency("import os\n", true).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn selected_venv_configuration_spacing_and_last_value_are_observed() {
        use std::os::unix::fs::symlink;
        let runtime = runtime();
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let executable = bin.join("python");
        symlink(&runtime.resolved, &executable).unwrap();
        let config = root.path().join("pyvenv.cfg");
        let home = runtime.resolved.parent().unwrap().display().to_string();
        std::fs::write(
            &config,
            format!("home = {home}\ninclude-system-site-packages=true\n"),
        )
        .unwrap();
        let included = Metadata::discover(&executable, root.path()).unwrap();
        assert_eq!(included.environment_root, root.path());
        assert_eq!(included.resolved, runtime.resolved);
        assert_eq!(included.site_packages.len(), 2);
        std::fs::write(&config,format!("home = {home}\ninclude-system-site-packages = true\ninclude-system-site-packages = false\n")).unwrap();
        assert_eq!(
            included.validate_identity().unwrap_err().code,
            ExitCode::InvalidManifest
        );
        let excluded = Metadata::discover(&executable, root.path()).unwrap();
        assert_eq!(excluded.environment_root, root.path());
        assert_eq!(excluded.site_packages.len(), 1);
        excluded.validate_identity().unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn metadata_requires_the_selected_executable_to_be_the_resolved_interpreter() {
        use std::os::unix::fs::PermissionsExt;
        let runtime = runtime();
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let wrapper = bin.join("selected-python");
        let executable = runtime.resolved.to_str().unwrap().replace('\'', "'\\''");
        std::fs::write(&wrapper, format!("#!/bin/sh\nexec '{executable}' \"$@\"\n")).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let result = Metadata::discover(&wrapper, root.path());
        assert!(
            result.is_err(),
            "a launcher must not be reported as the CPython binary"
        );
        let error = result.unwrap_err();
        assert_eq!(error.code, ExitCode::RuntimeUnavailable);
        assert!(error.message.contains("directly"));
    }
    #[test]
    fn python_admission_records_imports_and_the_complete_unused_receiver() {
        let runtime = runtime();
        let declaration = runtime
            .analyze(
                "def f(xs):\n    from math import floor\n    return [floor(x) for x in xs]\n",
                Some("f"),
                &[],
            )
            .unwrap();
        let data = serde_json::to_value(declaration).unwrap();
        assert_eq!(
            data["imports"],
            json!([{"module":"math","names":["floor"],"level":0}])
        );
        runtime
            .analyze(
                "def f(xs):\n    from sys import version_info\n    return version_info[0]\n",
                Some("f"),
                &[],
            )
            .unwrap();
        let source =
            "class C:\n    def f(self: 'receiver' = None, xs: 'data' = ()):\n        return xs\n";
        let declaration = runtime.analyze_range(source, 2, 3, Some("f"), &[]).unwrap();
        let data = serde_json::to_value(declaration).unwrap();
        assert_eq!(data["receiver_prefix"], "self: 'receiver' = None,");
        assert_eq!(data["receiver_comma"], true);
        assert_eq!(data["code"], "def f( xs: 'data' = ()):\n    return xs\n");
    }
    #[test]
    fn python_admission_names_deferred_capabilities_and_defaults() {
        let runtime = runtime();
        for (source, reason) in [
            (
                "def f(xs):\n    import sys\n    sys.settrace(lambda *_: None)\n    return xs\n",
                "settrace",
            ),
            (
                "def f(xs):\n    from sys import setprofile as hook\n    hook(None)\n    return xs\n",
                "setprofile",
            ),
            (
                "def f(xs):\n    from sys import unknown_metric\n    return xs\n",
                "module attribute unknown_metric",
            ),
            ("def f(xs=[]):\n    return xs\n", "defaults"),
            ("@cache\ndef f(xs):\n    return xs\n", "decorator"),
            (
                "def f(xs):\n    class C:\n        def __del__(self):\n            xs.reverse()\n    return xs\n",
                "__del__",
            ),
        ] {
            assert!(
                runtime
                    .analyze(source, Some("f"), &[])
                    .unwrap_err()
                    .message
                    .contains(reason)
            );
        }
    }
    #[test]
    fn python_method_reindentation_preserves_multiline_string_constants() {
        let runtime = runtime();
        let file = "class C:\n    @staticmethod\n    def f(xs):\n        text = '''first\n  unchanged\n        last'''\n        return text\n";
        let declaration = runtime.analyze_range(file, 2, 7, Some("f"), &[]).unwrap();
        assert!(declaration.code.contains("  unchanged\n        last'''"));
        assert_eq!(declaration.decorators, ["staticmethod"]);
        let again = runtime.analyze(&declaration.code, Some("f"), &[]).unwrap();
        assert_eq!(declaration.ast, again.ast);
    }
    #[test]
    fn python_ast_proof_preserves_fstrings_and_receiver_defaults() {
        let runtime = runtime();
        let file = "class C:\n    def f(self=(1, 2), xs=()):\n        return f'''first\n  {xs!r}\n        last'''\n";
        let declaration = runtime.analyze_range(file, 2, 5, Some("f"), &[]).unwrap();
        let control = runtime
            .analyze(
                "def f(xs=()):\n    return f'''first\n  {xs!r}\n        last'''\n",
                Some("f"),
                &[],
            )
            .unwrap();
        assert_eq!(declaration.ast, control.ast);
    }
    #[test]
    fn python_source_context_cannot_shadow_builtins_or_rebind_entry() {
        let runtime = runtime();
        for (file, start, end) in [
            ("len = sorted\ndef f(xs):\n    return len(xs)\n", 2, 3),
            ("def f(xs):\n    return f is sorted\nf = sorted\n", 1, 2),
            (
                "class C:\n    staticmethod = list\n    @staticmethod\n    def f(xs):\n        return xs\n",
                3,
                5,
            ),
        ] {
            assert!(
                runtime
                    .analyze_range(file, start, end, Some("f"), &[])
                    .is_err()
            );
        }
    }
    #[test]
    fn python_unused_receiver_and_exact_single_method_ranges() {
        let runtime = runtime();
        let file = "class C:\n    def f(self, /, xs):\n        return xs[:]\n    def other(self):\n        return 0\n";
        let declaration = runtime.analyze_range(file, 2, 3, Some("f"), &[]).unwrap();
        assert_eq!(declaration.receiver.as_deref(), Some("self"));
        assert!(runtime.analyze_range(file, 2, 5, Some("f"), &[]).is_err());
        assert!(
            runtime
                .analyze_range(
                    "class C:\n    def f(self, xs):\n        return self.value\n",
                    2,
                    3,
                    Some("f"),
                    &[]
                )
                .is_err()
        );
    }
    #[test]
    fn source_encoding_declarations_must_agree_with_utf8_snapshots() {
        let metadata = runtime();
        let source = "# coding: latin-1\ndef f(xs):\n    return 'caf\u{e9}'\n";
        let error = metadata
            .analyze_range(source, 2, 3, Some("f"), &[])
            .expect_err("non-UTF8 source encoding was admitted");
        assert_eq!(error.code, ExitCode::Unsupported);
        assert!(error.to_string().contains("UTF-8"));
        let error = metadata
            .analyze_dependency(source, false)
            .expect_err("non-UTF8 dependency encoding was admitted");
        assert_eq!(error.code, ExitCode::Unsupported);
        assert!(error.to_string().contains("UTF-8"));
        for source in [
            "# coding: utf-8\ndef f(xs):\n    return 'caf\u{e9}'\n",
            "\u{feff}def f(xs):\n    return 'caf\u{e9}'\n",
        ] {
            let start = if source.starts_with('#') { 2 } else { 1 };
            let declaration = metadata
                .analyze_range(source, start, source.lines().count(), Some("f"), &[])
                .unwrap();
            assert!(declaration.code.contains("caf\u{e9}"));
            assert!(
                metadata
                    .analyze_dependency(source, false)
                    .unwrap()
                    .is_empty()
            );
        }
    }
    #[test]
    fn monitoring_and_thread_instrumentation_aliases_are_not_admitted() {
        let metadata = runtime();
        for body in [
            "import sys\n    sys.monitoring.get_tool(0)",
            "import sys as runtime\n    runtime.monitoring.get_tool(0)",
            "from sys import monitoring as tools",
            "import sys.monitoring as tools",
            "from sys.monitoring import get_tool as lookup",
            "import threading as threads\n    threads.settrace(None)",
            "from threading import setprofile as profile",
            "from threading import Timer as timer",
            "import _thread as threads",
        ] {
            let source = format!("def f(xs):\n    {body}\n    return xs\n");
            assert_eq!(
                metadata
                    .analyze(
                        &source,
                        Some("f"),
                        &["sys".into(), "threading".into(), "_thread".into()]
                    )
                    .expect_err(body)
                    .code,
                ExitCode::Unsupported
            );
            assert_eq!(
                metadata
                    .analyze_dependency(&source, false)
                    .expect_err(body)
                    .code,
                ExitCode::Unsupported
            );
        }
    }
}
