//! The value of -e and -f is taken as it is, even when it starts with a
//! dash, as with grep: `argrep -e -x FILE` searches for "-x".

use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_argrep");

fn argrep(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(dir)
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("failed to run argrep")
}

fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn tree() -> TempDir {
    let d = TempDir::new().unwrap();
    fs::write(d.path().join("f.txt"), "a -x b\nplain\n--flag here\n-v\n").unwrap();
    fs::write(d.path().join("-pats.txt"), "-x\n").unwrap();
    d
}

#[test]
fn e_takes_a_pattern_that_starts_with_a_dash() {
    let d = tree();
    let p = d.path();
    assert_eq!(ok(argrep(p, &["-e", "-x", "f.txt"])), "f.txt:a -x b\n");
    assert_eq!(
        ok(argrep(p, &["--regexp", "-x", "f.txt"])),
        "f.txt:a -x b\n"
    );
    assert_eq!(
        ok(argrep(p, &["-e", "--flag", "f.txt"])),
        "f.txt:--flag here\n"
    );
    assert_eq!(
        ok(argrep(p, &["-e", "-x", "-e", "plain", "f.txt"])),
        "f.txt:a -x b\nf.txt:plain\n"
    );
}

#[test]
fn options_after_the_pattern_are_still_options() {
    // -v is the pattern, -n an option.
    let d = tree();
    assert_eq!(
        ok(argrep(d.path(), &["-e", "-v", "-n", "f.txt"])),
        "f.txt:4:-v\n"
    );
}

#[test]
fn f_takes_a_file_name_that_starts_with_a_dash() {
    let d = tree();
    assert_eq!(
        ok(argrep(d.path(), &["-f", "-pats.txt", "f.txt"])),
        "f.txt:a -x b\n"
    );
    // `-f -` is still standard input.
    let out = Command::new(BIN)
        .current_dir(d.path())
        .args(["-f", "-", "f.txt"])
        .env("NO_COLOR", "1")
        .stdin(fs::File::open(d.path().join("-pats.txt")).unwrap())
        .output()
        .unwrap();
    assert_eq!(ok(out), "f.txt:a -x b\n");
}

#[test]
fn a_missing_value_is_still_an_error() {
    let d = tree();
    let out = argrep(d.path(), &["f.txt", "-e"]);
    assert_eq!(out.status.code(), Some(2));
}
