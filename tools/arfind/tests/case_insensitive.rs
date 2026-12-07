//! `-i` ignores case for every letter, not only ASCII, as `find -iname`
//! does in a UTF-8 locale: `-i --name 'äp*'` finds `Äpfel.txt`.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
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

/// The files found, sorted, as names.
fn found(dir: &Path, args: &[&str]) -> Vec<String> {
    let out = arfind(dir, &[&["t", "-t", "f"], args].concat());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut v: Vec<String> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| l.trim_start_matches("t/").to_string())
        .collect();
    v.sort();
    v
}

fn tree() -> TempDir {
    let d = TempDir::new().unwrap();
    fs::create_dir(d.path().join("t")).unwrap();
    for name in [
        "Äpfel.txt",
        "äpfel2.txt",
        "ÉCOLE.md",
        "straße.txt",
        "ΟΔΟΣ.txt",
        "Readme.MD",
        "İstanbul.txt",
    ] {
        fs::write(d.path().join("t").join(name), "").unwrap();
    }
    d
}

#[test]
fn letters_outside_ascii_match_in_any_case() {
    let d = tree();
    let p = d.path();
    assert_eq!(
        found(p, &["-i", "--name", "äp*"]),
        ["Äpfel.txt", "äpfel2.txt"]
    );
    assert_eq!(
        found(p, &["-i", "--name", "ÄP*"]),
        ["Äpfel.txt", "äpfel2.txt"]
    );
    assert_eq!(found(p, &["-i", "--name", "é*"]), ["ÉCOLE.md"]);
    assert_eq!(
        found(p, &["-i", "--name", "[ä]*"]),
        ["Äpfel.txt", "äpfel2.txt"]
    );
    assert_eq!(found(p, &["-i", "--name", "STRAßE.TXT"]), ["straße.txt"]);
    // Final sigma: ΟΔΟΣ lowercases to οδος, still found with σ.
    assert_eq!(found(p, &["-i", "--name", "οδοσ*"]), ["ΟΔΟΣ.txt"]);
    assert_eq!(found(p, &["-i", "--name", "ΟΔΟ?.txt"]), ["ΟΔΟΣ.txt"]);
    // ASCII as before.
    assert_eq!(
        found(p, &["-i", "--name", "*.md"]),
        ["Readme.MD", "ÉCOLE.md"]
    );
}

#[test]
fn a_question_mark_still_stands_for_one_letter() {
    // İ lowercases to two characters (i and a dot above); it is kept as
    // one, so `?` matches it.
    let d = tree();
    assert_eq!(
        found(d.path(), &["-i", "--name", "?stanbul.txt"]),
        ["İstanbul.txt"]
    );
}

#[test]
fn without_i_case_still_matters() {
    let d = tree();
    assert_eq!(found(d.path(), &["--name", "äp*"]), ["äpfel2.txt"]);
    assert_eq!(found(d.path(), &["--name", "é*"]), Vec::<String>::new());
}

#[test]
fn a_root_is_matched_the_same_way() {
    // The root itself is a candidate too, matched by its name as typed.
    let d = tree();
    fs::create_dir(d.path().join("Übung")).unwrap();
    let out = arfind(d.path(), &["Übung", "-i", "--name", "übung"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "Übung\n");
}

#[test]
fn the_library_folds_like_find() {
    use arfind::fold_case;
    assert_eq!(fold_case("ÄPFEL"), "äpfel");
    assert_eq!(fold_case("ΟΔΟΣ"), "οδοσ");
    assert_eq!(fold_case("οδος"), "οδοσ");
    assert_eq!(fold_case("İ"), "İ");
    assert!(matches!(
        fold_case("ASCII"),
        std::borrow::Cow::Borrowed("ASCII")
    ));
}
