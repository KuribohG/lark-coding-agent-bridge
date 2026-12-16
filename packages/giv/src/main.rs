//! `giv`: scalable snapshot-first VCS, FUSE workspace daemon, Git bridge, and Tier-2 `git` shim.
//!
//! Multi-call binary:
//! - When invoked as `git` (via symlink `git -> giv`), runs the lightweight `git` shim.
//! - Otherwise runs the `giv` CLI / `giv daemon` server.

mod admission;
mod cli;
mod daemon;
mod delta;
mod exec;
#[cfg(unix)]
mod fs;
mod gc;
mod git_bridge;
mod git_shim;
mod ignore;
mod lfs;
#[cfg(unix)]
mod longpath;
mod merge;
mod meta;
mod oid;
mod path_index;
mod pathspec;
mod sandbox;
#[cfg(unix)]
mod setbase;
mod store;
mod submodule;
mod sys;
mod tap;
mod tap_index;
#[cfg(unix)]
mod transaction;
mod workspace;

use std::env;
use std::path::Path;

fn main() {
    let raw_args: Vec<String> = env::args().collect();
    let exe_name = Path::new(raw_args.first().map(String::as_str).unwrap_or("giv"))
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("giv");

    // Multi-call entrypoint: when invoked via `git` / `git.exe` shim, act as the Tier-2 git shim!
    if exe_name.eq_ignore_ascii_case("git") || exe_name.eq_ignore_ascii_case("git.exe") {
        git_shim::run_git_shim(&raw_args[1..]);
    }

    cli::run(&raw_args[1..]);
}
