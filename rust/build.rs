use std::path::Path;
use std::process::Command;
use std::{env, io};

fn main() -> io::Result<()> {
    // Naming any file turns off cargo's default of watching the whole package.
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(deej_release)");

    let build_type = var("DEEJ_BUILD_TYPE").unwrap_or_default();
    if build_type == "release" {
        println!("cargo::rustc-cfg=deej_release");
    }
    let commit = var("DEEJ_GIT_COMMIT")
        .or_else(|| git(&["rev-list", "-1", "--abbrev-commit", "HEAD"]))
        .unwrap_or_default();
    let version = var("DEEJ_VERSION_TAG")
        .or_else(|| git(&["describe", "--tags", "--always"]))
        .unwrap_or_default();
    println!("cargo::rustc-env=DEEJ_BUILD_TYPE={build_type}");
    println!("cargo::rustc-env=DEEJ_GIT_COMMIT={commit}");
    println!("cargo::rustc-env=DEEJ_VERSION_TAG={version}");

    // The HEAD reflog grows on every commit, checkout and reset. A missing file would make cargo
    // rerun this script on every build, so only name what exists.
    for name in ["HEAD", "logs/HEAD", "packed-refs", "refs/tags"] {
        if let Some(path) = git(&["rev-parse", "--git-path", name]) {
            if Path::new(&path).exists() {
                println!("cargo::rerun-if-changed={path}");
            }
        }
    }

    windows_resources()
}

/// An environment variable, with empty treated as unset.
fn var(name: &str) -> Option<String> {
    println!("cargo::rerun-if-env-changed={name}");
    env::var(name).ok().filter(|value| !value.is_empty())
}

/// Output of a git command, or `None` without git or outside a repository.
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// Icon, version info and the manifest (common controls v6 and per-monitor DPI awareness) for deej.exe.
/// Limited to that binary, so test executables keep the linker's defaults.
/// Needs rc.exe, so checking the Windows target from another system goes without.
fn windows_resources() -> io::Result<()> {
    println!("cargo::rerun-if-changed=assets/logo.ico");
    println!("cargo::rerun-if-changed=assets/deej.manifest");
    if !cfg!(windows) || env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return Ok(());
    }
    winresource::WindowsResource::new()
        .set_icon("assets/logo.ico")
        .set_manifest_file("assets/deej.manifest")
        .compile_for("deej")
}
