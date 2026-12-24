//! Works out the version shown in the app: "0.2.0" for a release (a tag built by GitHub Actions),
//! "0.2.0-dev (abc1234)" for anything else.
use std::{env, path::Path, process::Command};

fn main() {
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let label = if env::var("GITHUB_REF_TYPE").as_deref() == Ok("tag") {
        version
    } else {
        let git = Command::new("git").args(["rev-parse", "--short=7", "HEAD"]).output();
        match git.ok().filter(|o| o.status.success()).and_then(|o| String::from_utf8(o.stdout).ok()) {
            Some(commit) => format!("{version}-dev ({})", commit.trim()),
            None => format!("{version}-dev"),
        }
    };
    println!("cargo:rustc-env=EZ_YTDLP_VERSION_LABEL={label}");
    println!("cargo:rerun-if-env-changed=GITHUB_REF_TYPE");
    println!("cargo:rerun-if-changed=build.rs");
    // Git appends to this file on every commit and checkout.
    if Path::new(".git/logs/HEAD").exists() {
        println!("cargo:rerun-if-changed=.git/logs/HEAD");
    }
}
