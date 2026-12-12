//! argrep's exit status is grep's: 0 if a line was selected, 1 if none was,
//! 2 if an error occurred. So `if argrep TODO src; then` works as with grep.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_argrep");

/// The exit status of argrep in `dir`, with `stdin` as its input.
fn status(dir: &Path, args: &[&str], stdin: Option<&str>) -> i32 {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let out = match stdin {
        None => cmd.stdin(Stdio::null()).status().unwrap(),
        Some(text) => {
            let mut child = cmd.stdin(Stdio::piped()).spawn().unwrap();
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
            child.wait().unwrap()
        }
    };
    out.code().expect("killed by a signal")
}

/// `d/a.txt` with a TODO, `d/b.txt` without, and an empty directory.
fn tree() -> TempDir {
    let t = TempDir::new().unwrap();
    fs::create_dir_all(t.path().join("d")).unwrap();
    fs::create_dir_all(t.path().join("empty")).unwrap();
    fs::write(t.path().join("d/a.txt"), "TODO one\nplain\n").unwrap();
    fs::write(t.path().join("d/b.txt"), "plain\n").unwrap();
    t
}

#[test]
fn zero_if_a_line_matched_one_if_none_did() {
    let t = tree();
    let p = t.path();
    for (args, expected) in [
        (&["TODO", "d"][..], 0),
        (&["ZZZ", "d"], 1),
        (&["-n", "-C1", "TODO", "d"], 0),
        (&["-o", "TOD", "d"], 0),
        (&["-w", "TOD", "d"], 1),
        (&["--json", "TODO", "d"], 0),
        (&["--json", "ZZZ", "d"], 1),
        (&["-r", "X", "TODO", "d"], 0),
    ] {
        assert_eq!(status(p, args, None), expected, "{args:?}");
    }
}

#[test]
fn every_mode_follows_grep() {
    let t = tree();
    let p = t.path();
    for (args, expected) in [
        // -c: a count above 0 somewhere.
        (&["-c", "TODO", "d"][..], 0),
        (&["-c", "ZZZ", "d"], 1),
        // -v: a line not matching.
        (&["-v", "ZZZ", "d"], 0),
        (&["-v", ".", "d"], 1),
        // -l, and -L as in GNU grep 3.5+: a line matched somewhere.
        (&["-l", "TODO", "d"], 0),
        (&["-l", "ZZZ", "d"], 1),
        (&["-L", "plain", "d"], 0),
        (&["-L", "ZZZ", "d"], 1),
        // -q: the same as without it.
        (&["-q", "TODO", "d"], 0),
        (&["-q", "ZZZ", "d"], 1),
        // --files: a file listed.
        (&["--files", "d"], 0),
        (&["--files", "empty"], 1),
    ] {
        assert_eq!(status(p, args, None), expected, "{args:?}");
    }
}

#[test]
fn standard_input_too() {
    let t = tree();
    let p = t.path();
    assert_eq!(status(p, &["TODO"], Some("TODO x\n")), 0);
    assert_eq!(status(p, &["ZZZ"], Some("TODO x\n")), 1);
    assert_eq!(status(p, &["-c", "ZZZ"], Some("TODO x\n")), 1);
    assert_eq!(status(p, &["-v", "TODO"], Some("TODO x\n")), 1);
}

#[test]
fn two_for_errors_even_with_matches() {
    let t = tree();
    let p = t.path();
    for args in [
        &["TODO", "d", "missing"][..],
        &["ZZZ", "missing"],
        &["-q", "TODO", "d", "missing"],
        &["[", "d"],
        &["-q", "[", "d"],
        &["TODO", "d", "--include", "["],
        &["-f", "no-such-file", "d"],
        &["TODO", "d", "-j", "0"],
    ] {
        assert_eq!(status(p, args, None), 2, "{args:?}");
    }
}

#[test]
fn skipped_files_are_not_errors() {
    let t = tree();
    let p = t.path();
    fs::write(p.join("d/bin.dat"), b"TODO\x00binary").unwrap();
    // A binary file is skipped: nothing matched, but no error either.
    assert_eq!(status(p, &["binary", "d"], None), 1);
    assert_eq!(
        status(p, &["TODO", "d/a.txt", "--max-filesize", "1"], None),
        1
    );
}
