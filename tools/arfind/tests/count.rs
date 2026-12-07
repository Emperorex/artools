//! `--count` prints how many entries a listing would show. It counts
//! without building the results (see `parallel_count`), so it is checked
//! here against the listing itself, with filters, several roots, a root
//! that is a match itself, and a missing root.

use arfind::{SearchConfig, SearchStats, parallel_count, parallel_find};
use glob::Pattern;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, Mutex},
};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_arfind");

fn arfind(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(dir)
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("failed to run arfind")
}

/// Directories several levels deep, files of a few sizes and names, a
/// hidden file, an ignored directory and a symlink.
fn tree() -> TempDir {
    let d = TempDir::new().unwrap();
    for a in 0..6 {
        for b in 0..5 {
            let dir = d.path().join(format!("a{a}/b{b}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("x.rs"), "fn main() {}\n").unwrap();
            fs::write(dir.join("big.log"), vec![b'x'; 2000 * (b + 1)]).unwrap();
            fs::write(dir.join("empty.txt"), "").unwrap();
        }
    }
    fs::write(d.path().join(".hidden"), "h").unwrap();
    fs::create_dir_all(d.path().join("node_modules/pkg")).unwrap();
    fs::write(d.path().join("node_modules/pkg/i.js"), "").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("a0", d.path().join("link")).unwrap();
    d
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn the_count_is_the_number_of_lines_listed() {
    let d = tree();
    for filters in [
        &[][..],
        &["-t", "f"],
        &["-t", "d"],
        &["-t", "l"],
        &["--name", "*.rs"],
        &["--size", "+5KB"],
        &["--empty"],
        &["--max-depth", "1"],
        &["--max-depth", "0"],
        &["-H", "--no-ignore"],
        &["--exclude", "a1/**"],
        &["--exclude-dir", "b2"],
        &["--extension", "log", "--newer-than", "1d"],
    ] {
        for roots in [
            &["."][..],
            &["a0", "a3/b1"],
            &["a2/b0/x.rs"],
            &["a1", "missing"],
        ] {
            let args = [filters, roots].concat();
            let listed = arfind(d.path(), &args);
            let counted = arfind(d.path(), &[&args[..], &["--count"]].concat());
            assert_eq!(counted.status.code(), listed.status.code(), "{args:?}");
            assert_eq!(
                stdout(&counted),
                format!("{}\n", stdout(&listed).lines().count()),
                "{args:?}"
            );
        }
    }
}

#[test]
fn every_worker_count_gives_the_same_total() {
    let d = tree();
    let expected = stdout(&arfind(d.path(), &["-j", "1", "--count"]));
    for jobs in ["2", "4", "16"] {
        assert_eq!(
            stdout(&arfind(d.path(), &["-j", jobs, "--count"])),
            expected
        );
    }
}

#[test]
fn the_library_count_matches_the_library_listing() {
    let d = tree();
    let root: PathBuf = d.path().to_path_buf();
    let config = || Arc::new(SearchConfig::new(Pattern::new("*").unwrap()));

    let found = Arc::new(Mutex::new(0usize));
    let sink = Arc::clone(&found);
    let stats = SearchStats::new();
    parallel_find([root.clone()], 4, config(), stats, move |_| {
        *sink.lock().unwrap() += 1
    });
    let listed = *found.lock().unwrap();

    let stats = SearchStats::new();
    let counted = parallel_count([root], 4, config(), stats.clone());
    assert_eq!(counted, listed);
    // The shared statistics are kept up to date too (--debug shows them).
    assert_eq!(
        stats
            .matched_count
            .load(std::sync::atomic::Ordering::Relaxed),
        counted
    );
}
