use std::{env, process::Command};

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn main() {
    // Cargo's package version is independent of the GitHub release tags.
    let mut version = format!("{}-dev", env!("CARGO_PKG_VERSION"));
    let mut commit = "unknown".to_owned();
    if git(&["rev-parse", "--show-prefix"]).as_deref() == Some("") {
        for source in ["src", "build.rs", "Cargo.toml", "Cargo.lock"] {
            println!("cargo:rerun-if-changed={source}");
        }
        for name in ["HEAD", "packed-refs", "refs/tags", "refs/heads"] {
            if let Some(path) = git(&["rev-parse", "--git-path", name])
                && std::path::Path::new(&path).exists()
            {
                println!("cargo:rerun-if-changed={path}");
            }
        }
        if let Some(tag) = git(&["describe", "--tags", "--exact-match", "--match", "v[0-9]*"]) {
            version = tag.trim_start_matches('v').to_owned();
        }
        if let Some(sha) = git(&["rev-parse", "--short=12", "HEAD"]) {
            commit = sha;
            if git(&[
                "status",
                "--porcelain",
                "--",
                "src",
                "build.rs",
                "Cargo.toml",
                "Cargo.lock",
            ])
            .is_some_and(|s| !s.is_empty())
            {
                commit.push_str(".dirty");
            }
        }
    }
    let profile = env::var("PROFILE").unwrap();
    println!("cargo:rustc-env=DESKTOP_OPERATION_VERSION={version}+{commit}.{profile}");
}
