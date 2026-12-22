use std::path::PathBuf;
use std::process::Command;

fn main() {
    // libsqlite3-sys permits a system-library override and custom SQLite C
    // options. The SQLite backend promises a pinned bundled build instead.
    for name in [
        "LIBSQLITE3_SYS_USE_PKG_CONFIG",
        "LIBSQLITE3_FLAGS",
        "SQLITE_MAX_VARIABLE_NUMBER",
        "SQLITE_MAX_EXPR_DEPTH",
        "SQLITE_MAX_COLUMN",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
        if let Some(value) = std::env::var_os(name) {
            assert!(
                name == "LIBSQLITE3_SYS_USE_PKG_CONFIG" && value == "0",
                "SQLite build overrides are unsupported: unset {name}"
            );
        }
    }
    println!("cargo:rustc-check-cfg=cfg(snail_python_native)");
    println!("cargo:rerun-if-changed=src/python_adapter.c");
    println!("cargo:rerun-if-env-changed=SNAIL_BUILD_PYTHON");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos")
        || std::env::var("HOST").ok() != std::env::var("TARGET").ok()
    {
        return;
    }
    let explicit = std::env::var_os("SNAIL_BUILD_PYTHON");
    let program = explicit.clone().unwrap_or_else(|| "python3.12".into());
    let probe = Command::new(program)
        .args(["-I", "-S", "-B", "-c", "import sys,sysconfig; assert sys.version_info[:2] == (3,12); print(sysconfig.get_path('include')); print('.'.join(map(str,sys.version_info[:3])))"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output();
    let output = match probe {
        Ok(output) if output.status.success() => output.stdout,
        _ if explicit.is_none() => return,
        _ => panic!("SNAIL_BUILD_PYTHON must select CPython 3.12 with development headers"),
    };
    let text = String::from_utf8(output).expect("Python build metadata must be UTF-8");
    let mut lines = text.lines();
    let include = PathBuf::from(lines.next().expect("Python include directory"));
    let version = lines.next().expect("Python build version");
    if !include.join("Python.h").is_file() {
        if explicit.is_some() {
            panic!("selected CPython 3.12 development headers are missing");
        }
        return;
    }
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let output = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("python_adapter.dylib");
    let status = Command::new("clang")
        .current_dir(&root)
        .args([
            "-std=c11",
            "-O2",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fvisibility=hidden",
            "-dynamiclib",
            "-undefined",
            "dynamic_lookup",
        ])
        .arg(format!("-ffile-prefix-map={}=.", root.display()))
        .arg("-Wl,-install_name,@rpath/python_adapter.dylib")
        .arg("-I")
        .arg(&include)
        .arg("src/python_adapter.c")
        .arg("-o")
        .arg(output)
        .status()
        .expect("clang is required to build Python execution support");
    assert!(status.success(), "native Python adapter compilation failed");
    println!("cargo:rustc-env=SNAIL_PYTHON_BUILD_VERSION={version}");
    println!("cargo:rustc-cfg=snail_python_native");
    for directory in [&include, &include.join("cpython")] {
        if let Ok(entries) = std::fs::read_dir(directory) {
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "h") {
                    println!("cargo:rerun-if-changed={}", entry.path().display());
                }
            }
        }
    }
}
