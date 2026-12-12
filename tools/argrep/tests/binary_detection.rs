//! A file is binary if a NUL byte appears anywhere in what is read, not
//! only in the first 1024 bytes. Found later, the file still ends as if it
//! had been seen as binary from the start (no lines, no count, no -L
//! entry) as long as none of its output has been printed yet, which holds
//! for a file found in a directory with less than about 1 MiB of output.
//! Output already printed (a single named file, a very large output) is
//! kept, and a note says the rest wasn't searched.

use flate2::{Compression, write::GzEncoder};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_argrep");
/// Below the block size: the block search is off, every line is read.
const LINE_BY_LINE: &[&str] = &["--max-line-size", "100KB"];

fn argrep(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(dir)
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("failed to run argrep")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Text with "needle" in the first line, then more text than the first
/// look covers, then `tail` (which holds the NUL byte).
fn late_binary(tail: &[u8]) -> Vec<u8> {
    let mut bytes = b"needle at the start\n".to_vec();
    for i in 0..2000 {
        bytes.extend_from_slice(format!("plain text line {i}\n").as_bytes());
    }
    bytes.extend_from_slice(tail);
    bytes
}

/// `dir/text.txt` (a real match) and `dir/late.bin`.
fn tree(late: &[u8]) -> TempDir {
    let d = TempDir::new().unwrap();
    fs::create_dir(d.path().join("dir")).unwrap();
    fs::write(d.path().join("dir/text.txt"), "needle in text\n").unwrap();
    fs::write(d.path().join("dir/late.bin"), late).unwrap();
    d
}

#[test]
fn a_late_nul_makes_the_file_binary_in_every_mode() {
    // The NUL on a line of its own (found where lines are skipped by the
    // block search), and on a line that matches (found when it is read).
    for tail in [
        &b"\x00\x01\x02\n"[..],
        b"needle \x00 binary\nneedle again\n",
    ] {
        let d = tree(&late_binary(tail));
        for fast in [&[][..], LINE_BY_LINE] {
            let run = |args: &[&str]| argrep(d.path(), &[fast, args, &["dir"]].concat());
            assert_eq!(stdout(&run(&["needle"])), "dir/text.txt:needle in text\n");
            assert_eq!(
                stdout(&run(&["-n", "-C1", "needle"])),
                "dir/text.txt:1:needle in text\n"
            );
            assert_eq!(stdout(&run(&["-c", "needle"])), "dir/text.txt:1\n");
            assert_eq!(stdout(&run(&["-L", "absent"])), "dir/text.txt\n");
            assert!(!stdout(&run(&["-v", "absent"])).contains("late.bin"));
            let json = stdout(&run(&["--json", "needle"]));
            assert!(!json.contains("late.bin"), "{json}");
            assert!(json.contains(r#""matched_lines":1,"#), "{json}");
            // Nothing printed, so nothing to explain.
            assert!(stderr(&run(&["needle"])).is_empty());
        }
    }
}

#[test]
fn a_late_nul_in_decompressed_text_makes_it_binary() {
    let d = TempDir::new().unwrap();
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&late_binary(b"\x00\n")).unwrap();
    fs::create_dir(d.path().join("dir")).unwrap();
    fs::write(d.path().join("dir/log.gz"), gz.finish().unwrap()).unwrap();
    let out = argrep(d.path(), &["-z", "-c", "needle", "dir"]);
    // Nothing matched: a binary file is skipped, not an error.
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "");
}

#[test]
fn a_single_file_keeps_what_was_printed_and_says_so() {
    // Named on its own, a file streams: matches before the NUL may be
    // printed already. They stay, and the rest is not searched.
    let d = TempDir::new().unwrap();
    let mut bytes: Vec<u8> = (0..1000)
        .flat_map(|i| format!("needle {i}\n").into_bytes())
        .collect();
    bytes.extend_from_slice(b"\x00\nneedle after the nul\n");
    fs::write(d.path().join("big.bin"), bytes).unwrap();
    let out = argrep(d.path(), &["-n", "needle", "big.bin"]);
    let text = stdout(&out);
    assert!(!text.is_empty(), "expected the lines before the NUL");
    assert!(!text.contains("after the nul"), "{text}");
    assert!(
        stderr(&out)
            .contains("big.bin: binary data at line 1001; the rest of the file was not searched"),
        "{}",
        stderr(&out)
    );

    // Few enough matches that none were printed yet: nothing at all.
    fs::write(d.path().join("small.bin"), late_binary(b"\x00\n")).unwrap();
    let out = argrep(d.path(), &["needle", "small.bin"]);
    assert_eq!(stdout(&out), "");
    assert!(stderr(&out).is_empty(), "{}", stderr(&out));
}

#[test]
fn a_file_with_a_lot_of_output_keeps_what_was_printed() {
    // Over 1 MiB of matching lines is printed as it is found (see
    // ResultSink), so a NUL after it can only stop the search there.
    let mut bytes: Vec<u8> = (0..20_000)
        .flat_map(|i| format!("needle {i} {}\n", "x".repeat(60)).into_bytes())
        .collect();
    bytes.extend_from_slice(b"\x00\n");
    let d = tree(&bytes);
    let out = argrep(d.path(), &["-c", "-n", "needle", "dir"]);
    // -c is printed at the end: nothing of the binary file.
    assert_eq!(stdout(&out), "dir/text.txt:1\n");
    let out = argrep(d.path(), &["needle", "dir"]);
    assert!(stdout(&out).contains("dir/late.bin:needle 0 "));
    assert!(
        stderr(&out).contains("dir/late.bin: binary data at line 20001"),
        "{}",
        stderr(&out)
    );
}
