mod json_output;
mod man;

use arcommon::color::ErrPaint;
use arcommon::{
    filetypes::{type_globs, type_list},
    jobs::{MAX_JOBS, default_jobs},
};
use argrep::{
    DEFAULT_IGNORES, MatchOptions, SearchConfig, SearchStats, build_matcher, build_matcher_multi,
    check_replacement, display_path, parallel_grep, parse_pattern_file, parse_size,
    replace_matches, replaced_matches, sanitize_for_display,
};
use clap::Parser;
use clap::builder::TypedValueParser as _;
use colored::Colorize;
use glob::Pattern;
use json_output::{JsonPrinter, Mode as JsonMode, Totals};
use regex::Regex;
use std::{
    collections::HashSet,
    fs,
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering},
    time::Instant,
};

/// The paths to search, from the positionals clap parsed. In --files mode
/// and with -e/-f there is no QUERY, but clap always binds the first bare
/// positional to `query`, so that value is the first PATH instead
/// (`argrep --files src tests`, `argrep -e TODO src`). Otherwise `paths`
/// is already exactly the PATH arguments. Kept out of `main()` so the rule
/// is unit-testable without going through full CLI parsing.
fn paths_from_positionals(
    query_is_path: bool,
    query: &mut Option<String>,
    paths: Vec<String>,
) -> Vec<String> {
    match query.take_if(|_| query_is_path) {
        Some(first) => std::iter::once(first).chain(paths).collect(),
        None => paths,
    }
}

/// -S/--smart-case's actual decision: case-insensitive only if every
/// given pattern is entirely lowercase (no uppercase letter anywhere in
/// any of them); case-sensitive as soon as any one pattern has an
/// uppercase letter anywhere. A separate, directly-testable function
/// rather than an inline expression in main(), so this rule — including
/// how it generalizes across multiple -e patterns, which the review
/// requesting -S didn't explicitly specify — can be pinned down with its
/// own tests instead of only being exercised indirectly through the CLI.
fn smart_case_ignore_case(patterns: &[String]) -> bool {
    patterns
        .iter()
        .all(|p| !p.chars().any(|c| c.is_uppercase()))
}

/// Hard upper bound for -B/--before-context, -A/--after-context, and
/// -C/--context.
///
/// Each unit maps directly to a slot in a `VecDeque<(usize, String)>` that
/// is pre-allocated with `VecDeque::with_capacity(before_ctx)`, so an
/// unbounded `usize` value (e.g. `-C 18446744073709551615`, which is a
/// valid usize on 64-bit) lets a caller trigger an oversized allocation
/// attempt and abort/OOM the process. 100_000 lines of context is already
/// far beyond any realistic use case.
const MAX_CONTEXT_LINES: usize = 100_000;

/// Custom value parser for -B/-A/-C.
///
/// `usize` isn't one of clap's built-in ranged numeric types (only
/// u8/i8/u16/i16/u32/i32/u64/i64 support `.range()` via
/// `value_parser!(..).range(..)`), so the bound is enforced by hand here.
fn context_lines_parser(value: &str) -> Result<usize, String> {
    let value: usize = value
        .parse()
        .map_err(|_| "context must be a non-negative integer".to_string())?;

    if value > MAX_CONTEXT_LINES {
        return Err(format!(
            "context is too large; maximum is {MAX_CONTEXT_LINES}"
        ));
    }

    Ok(value)
}

/// CLI arguments for argrep
/// clap value parser for `--type` / `--type-not`: the shared check, plus a
/// pointer to `--type-list`, which shows each type's globs.
fn type_name_parser(s: &str) -> Result<String, String> {
    arcommon::filetypes::type_name_parser(s)
        .map_err(|err| format!("{err}; run `argrep --type-list` to see their globs"))
}

#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "Fast parallel text search utility (Rust version)"
)]
struct Args {
    /// The text query/pattern to search for. Not required with --files
    /// (which doesn't search content at all) or with -e/--regexp (which
    /// supplies patterns instead) — see those flags' own doc comments
    /// for how a lone positional is interpreted in either mode.
    #[arg(required_unless_present_any = ["files", "patterns", "pattern_files"])]
    query: Option<String>,

    /// Files or directories to search (repeatable). Without any, argrep
    /// searches the current directory, or stdin when it is piped; `-` reads
    /// stdin explicitly (on its own, not together with other paths).
    #[arg(value_name = "PATH")]
    paths: Vec<String>,

    /// An additional pattern to search for. Repeatable: a line matches
    /// if it matches ANY given pattern (combined via alternation, not
    /// ANDed together) — same semantics as grep's multiple -e.
    /// When -e is given at all, QUERY stops being treated as an
    /// additional pattern (the same "-e overrides the positional
    /// pattern" rule GNU grep follows); every positional is a PATH
    /// instead, same idea as --files. The value may start with a dash
    /// (`-e -x`, `-e --flag`), as with grep: it is always the pattern.
    #[arg(short = 'e', long = "regexp", allow_hyphen_values = true)]
    patterns: Vec<String>,

    /// Read patterns from FILE, one per line, like grep -f.
    /// Repeatable, and combinable with -e: a line matches if it matches
    /// ANY pattern from any source. Blank lines are skipped (unlike grep,
    /// where they match everything); CRLF endings are fine; no comment
    /// syntax. -F/-i/-S/-w/-x apply to every pattern. As with -e, QUERY is
    /// not a pattern then, so a lone positional is PATH. `-f -` reads the
    /// patterns from stdin; the data must then come from PATH. A FILE
    /// whose name starts with a dash is taken as it is (`-f -x.txt`).
    #[arg(
        short = 'f',
        long = "file",
        value_name = "FILE",
        allow_hyphen_values = true
    )]
    pattern_files: Vec<String>,

    /// Case-insensitive search only if every given pattern (QUERY, or
    /// all of -e's patterns) is entirely lowercase; case-sensitive if
    /// any pattern contains an uppercase letter. With multiple -e
    /// patterns, this looks at all of them together — a single
    /// uppercase letter in any one pattern makes the whole search
    /// case-sensitive, since the final compiled regex has one
    /// case-sensitivity setting, not a separate one per pattern.
    /// Conflicts with -i/--ignore-case: give one or the other.
    #[arg(short = 'S', long = "smart-case", conflicts_with = "ignore_case")]
    smart_case: bool,

    /// Case-insensitive search
    #[arg(short = 'i', long)]
    ignore_case: bool,

    /// Treat QUERY as a literal string instead of a regex
    #[arg(short = 'F', long = "fixed-strings")]
    fixed_strings: bool,

    /// Match only whole words, like grep -w (wraps the pattern in \b...\b)
    #[arg(short = 'w', long = "word-regexp")]
    whole_word: bool,

    /// Match only whole lines, like grep -x (wraps the pattern in ^...$)
    #[arg(short = 'x', long = "line-regexp")]
    whole_line: bool,

    /// Suppress all output; exit code alone reports whether a match was
    /// found (0 = match, 1 = no match, 2 = error). Search stops after the
    /// first match. Takes priority over -l/-c/-n if those are also set —
    /// nothing is printed either way.
    #[arg(short = 'q', long)]
    quiet: bool,

    /// Stop searching a file after NUM matching lines (must be >= 1).
    /// With -v, counts non-matching (selected) lines instead, same as
    /// grep. With -c, caps the printed count at NUM. With -A/-B/-C, any
    /// pending trailing context is still printed before stopping.
    #[arg(
        short = 'm',
        long = "max-count",
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    max_count: Option<u64>,

    /// Display line numbers in the output results
    #[arg(short = 'n', long)]
    line_number: bool,

    /// Number of worker threads
    #[arg(
        short = 'j',
        long,
        default_value_t = default_jobs(),
        value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_JOBS)).map(|v| v as usize)
    )]
    jobs: usize,

    /// Show search statistics and operational errors (per-file/per-dir
    /// error lines, plus the same summary block --stats prints)
    #[arg(short, long)]
    debug: bool,

    /// Print a clean summary of the search — files discovered/searched/
    /// skipped, directories, matches, bytes read, workers, elapsed time —
    /// without the per-file/per-dir operational error noise --debug also
    /// produces. Independent of --debug: either flag alone prints the
    /// summary block; --debug additionally prints per-item error lines.
    #[arg(long)]
    stats: bool,

    /// Invert match: print lines that do NOT contain the query
    #[arg(short = 'v', long)]
    invert: bool,

    /// Print only the matched text (one occurrence per output line)
    /// instead of the whole matching line
    #[arg(short = 'o', long = "only-matching", conflicts_with = "invert")]
    only_matching: bool,

    /// Print only filenames of files that contain a match
    #[arg(
        short = 'l',
        long = "files-with-matches",
        conflicts_with_all = ["count_per_file", "files_without_match"]
    )]
    files_with_matches: bool,

    /// Print only filenames of files that do NOT contain a match — the
    /// opposite of -l/--files-with-matches. Conflicts with -l (opposite
    /// output contracts, same reasoning as -l/-c below) and with -c (a
    /// per-line count is meaningless for files that were, by definition,
    /// never fully counted — see -L's interaction notes in the README).
    /// A file that fails to open is excluded from this output entirely,
    /// same as it's excluded from -l: an unreadable file is neither
    /// confirmed to match nor confirmed not to, so it can't honestly be
    /// reported either way (its unreadability is still surfaced via the
    /// existing io-error count/exit code). Once any match is found in a
    /// file, reading stops immediately — the file is disqualified and
    /// there is nothing further -L needs from it.
    #[arg(
        short = 'L',
        long = "files-without-match",
        conflicts_with_all = ["files_with_matches", "count_per_file"]
    )]
    files_without_match: bool,

    /// With -l, -L or --files: end each file name with a NUL byte instead
    /// of a newline, and print the name exactly as stored (no escaping,
    /// no color). For safe pipelines with names containing spaces or
    /// newlines: `argrep -l0 TODO . | xargs -0 sed -i ...`.
    #[arg(short = '0', long = "null")]
    null: bool,

    /// Print results as JSON Lines (one JSON object per line) for scripts
    /// and CI: begin/match/context/end events per file, file events for
    /// -l/-L/--files, and a final summary with schema_version. See the
    /// README for the schema. Text and paths
    /// are exact (JSON-escaped, never terminal-escaped). With -r, each
    /// submatch carries its replacement; -o adds nothing, since every
    /// match is already listed under "submatches".
    #[arg(long, conflicts_with_all = ["quiet", "null"])]
    json: bool,

    /// When to use colors: auto (only where the output goes to a terminal),
    /// always (e.g. for `less -R`), or never. Decided separately for
    /// results on stdout and messages on stderr, so `2>err.log` gets no
    /// color codes. With auto, NO_COLOR turns colors off and
    /// CLICOLOR_FORCE=1 turns them on. -0 and --json output are
    /// never colored.
    #[arg(
        long,
        alias = "colour",
        value_name = "WHEN",
        value_enum,
        default_value_t = arcommon::color::ColorChoice::Auto
    )]
    color: arcommon::color::ColorChoice,

    /// Print count of matching lines per file instead of the lines themselves
    #[arg(short = 'c', long = "count")]
    count_per_file: bool,

    /// Only search files whose names match this glob (e.g. "*.rs", "*.log")
    #[arg(long)]
    include: Option<String>,

    /// Skip files whose names match this glob (e.g. "*.min.js", "*.lock").
    /// Can be given multiple times. If a file matches both --include and
    /// --exclude, --exclude wins (see README for why this differs from
    /// GNU grep's own order-dependent precedence rule).
    #[arg(long)]
    exclude: Vec<String>,

    /// Only search files of this built-in type (e.g. "rust", "python").
    /// Can be given multiple times — a file matching ANY selected type is
    /// included. ANDed with --include when both are given: a file must
    /// satisfy every positive filter in effect, not just one of them. See
    /// the README for the full list of built-in types.
    #[arg(long = "type", value_parser = type_name_parser)]
    r#type: Vec<String>,

    /// Skip files of this built-in type — the opposite of --type. Can be
    /// given multiple times. Wins over --type/--include on overlap, same
    /// "exclude wins" precedent as --exclude over --include.
    #[arg(long = "type-not", value_parser = type_name_parser)]
    type_not: Vec<String>,

    /// List the built-in types for --type/--type-not with their globs, one
    /// per line (`rust: *.rs`), and exit. Takes no QUERY or PATH and can't
    /// be combined with other options: it lists, it doesn't search.
    #[arg(long = "type-list", exclusive = true)]
    type_list: bool,

    /// Print the manual page in roff format and exit. Used when a release
    /// is built: `argrep --generate-man > argrep.1`.
    #[arg(long = "generate-man", hide = true, exclusive = true)]
    generate_man: bool,

    /// Show NUM lines of leading context before matching lines
    #[arg(short = 'B', long = "before-context", value_parser = context_lines_parser)]
    before_context: Option<usize>,

    /// Show NUM lines of trailing context after matching lines
    #[arg(short = 'A', long = "after-context", value_parser = context_lines_parser)]
    after_context: Option<usize>,

    /// Show NUM lines of leading and trailing context around matching lines
    #[arg(short = 'C', long = "context", value_parser = context_lines_parser)]
    context: Option<usize>,

    /// Skip directories matching this name or glob (e.g. "node_modules",
    /// "build*"). Matched against the directory's basename only, not the
    /// full path. Can be given multiple times. Applied while walking the
    /// tree, before a matching directory is ever handed to a worker, so
    /// excluded subtrees cost no traversal time at all.
    #[arg(long = "exclude-dir", visible_alias = "ignore")]
    exclude_dir: Vec<String>,

    /// Do not respect .gitignore / .ignore files (search everything)
    #[arg(long = "no-ignore")]
    no_ignore: bool,

    /// Search hidden files and directories (names starting with `.`) that
    /// are skipped by default. Independent of --no-ignore: hidden-ness and
    /// gitignore rules are separate filters, so a hidden
    /// but not-gitignored file needs only --hidden, and a non-hidden but
    /// gitignored file needs only --no-ignore. To search everything —
    /// including .git's own contents — combine both:
    /// `argrep --hidden --no-ignore pattern .`
    #[arg(long = "hidden")]
    hidden: bool,

    /// Search inside gzip-compressed files (by extension: `.gz`/`.tgz`)
    /// as if they were decompressed first — no separate `zcat`/`gunzip`
    /// step needed. The main motivating case is rotated logs
    /// (`app.log.gz`), which `logrotate` compresses as gzip by default.
    /// Currently the only supported compression format; see the README
    /// for why xz/bz2/zst aren't included yet. Has no effect combined
    /// with --files, since content is never read in that mode either way.
    #[arg(short = 'z', long = "search-compressed")]
    search_compressed: bool,

    /// Skip (with a warning) any line longer than SIZE instead of
    /// buffering it whole. Accepts K/M/G suffixes (binary multiples);
    /// 0 = unlimited. Protects against memory exhaustion from huge
    /// newline-free files. A file with skipped lines counts as not fully
    /// searched: exit status reflects it and -L will not list it.
    #[arg(long = "max-line-size", value_name = "SIZE", value_parser = parse_size,
          default_value = "4M")]
    max_line_size: u64,

    /// With -z, stop reading a file after SIZE decompressed bytes (with a
    /// warning) - protection against gzip bombs. Accepts K/M/G suffixes;
    /// 0 = unlimited. No effect on uncompressed files.
    #[arg(long = "max-decompressed-size", value_name = "SIZE", value_parser = parse_size,
          default_value = "1G")]
    max_decompressed_size: u64,

    /// Skip files larger than SIZE without opening them, e.g. 10M or
    /// 50MB (K/M/G/T, optional B; 0 = unlimited, the default). The size is
    /// the file's length on disk, so with -z the compressed size. Saves
    /// the I/O of reading huge logs, dumps and minified bundles. A skipped
    /// file is not an error; an explicitly named one gets a warning on
    /// stderr. No effect with --files, which reads no content.
    #[arg(long = "max-filesize", value_name = "SIZE", value_parser = parse_size,
          default_value = "0")]
    max_filesize: u64,

    /// Write each output line as soon as it is found, even when stdout is
    /// a pipe or a file. By default output to a pipe or file is buffered,
    /// which is much faster with many matches; a terminal, and searches of
    /// stdin (e.g. `tail -f log | argrep ERROR | ...`), are always written
    /// line by line.
    #[arg(long = "line-buffered")]
    line_buffered: bool,

    /// List the files that would be searched, without searching their
    /// content — every filter still runs (.gitignore/.ignore, --hidden,
    /// --no-ignore, --include, --exclude, --type, --type-not,
    /// --exclude-dir), so this doubles as a debugging view of the
    /// traversal engine itself: `argrep --files --type rust .` shows
    /// exactly which files `argrep 'pattern' --type rust .` would open.
    /// QUERY is not needed in this mode: `argrep --files .` (not
    /// `argrep --files QUERY .`). If a single positional is given, it's
    /// treated as PATH rather than QUERY, since there's nothing for a
    /// QUERY to do here — see the README for the full rule and why two
    /// positionals together with --files is a usage error rather than a
    /// guess. Conflicts with every flag that only makes sense once
    /// content is actually being searched (-l/-L/-c/-v/-o/-n/-A/-B/-C/-m/
    /// -q); -i/-F/-w/-x are harmlessly accepted but have no effect, since
    /// they only configure how QUERY becomes a regex.
    #[arg(
        long = "files",
        conflicts_with_all = [
            "replace",
            "files_with_matches",
            "files_without_match",
            "count_per_file",
            "invert",
            "only_matching",
            "quiet",
            "line_number",
            "before_context",
            "after_context",
            "context",
            "max_count",
        ]
    )]
    files: bool,

    /// Show matching lines with every match replaced by REPLACEMENT.
    /// Only the output changes: files are never
    /// written. In REPLACEMENT, $0 is the whole match, $1.. the groups,
    /// ${name} a named group, ${1}x a group followed by text, and $$ a
    /// literal $. With -o, each match's replacement is printed on its own
    /// line. Context lines (-A/-B/-C) are shown unchanged.
    #[arg(
        short = 'r',
        long = "replace",
        value_name = "REPLACEMENT",
        allow_hyphen_values = true,
        conflicts_with_all = [
            "files_with_matches",
            "files_without_match",
            "count_per_file",
            "invert",
            "quiet",
        ]
    )]
    replace: Option<String>,
}

/// Splits `--exclude-dir`/`--ignore` entries (plus the built-in defaults,
/// unless `--no-ignore`) into exact names and glob patterns, based on
/// whether an entry contains a glob metacharacter (`*`, `?`, `[`). Plain
/// names — the common case, e.g. "node_modules" — stay on the fast
/// HashSet-lookup path; only entries that actually need glob matching
/// (e.g. "build*") get compiled into a Pattern. An explicit
/// `--exclude-dir`/`--ignore` is honored even under `--no-ignore`, since
/// that's the user asking for something specific rather than the tool's
/// automatic noise filtering.
fn build_ignore_dirs(
    no_ignore: bool,
    extra: Vec<String>,
    quiet: bool,
) -> (HashSet<String>, Vec<Pattern>) {
    arcommon::ignore::split_dir_excludes(DEFAULT_IGNORES, no_ignore, extra, true).unwrap_or_else(
        |(entry, e)| {
            fail(
                &format!("Invalid glob pattern for --exclude-dir: '{entry}': {e}"),
                if quiet { 2 } else { 1 },
            )
        },
    )
}

/// Compiles a single glob pattern, exiting with the same CLI-error
/// style/exit-code convention used elsewhere in this file (e.g. for
/// invalid regex) if it's malformed.
fn compile_glob(pattern: &str, flag_name: &str, quiet: bool) -> Pattern {
    match Pattern::new(pattern) {
        Ok(pat) => pat,
        Err(e) => {
            eprintln!(
                "{}",
                format!(
                    "error: Invalid glob pattern for {}: '{}': {}",
                    flag_name, pattern, e
                )
                .err_red()
            );
            std::process::exit(if quiet { 2 } else { 1 });
        }
    }
}

/// Prints `error: ...` in red and exits with `code`.
fn fail(message: &str, code: i32) -> ! {
    eprintln!("{}", format!("error: {}", message).err_red());
    std::process::exit(code);
}

fn main() {
    let mut args = Args::parse();
    if args.generate_man {
        arcommon::man::print(<Args as clap::CommandFactory>::command(), &man::PAGE);
        return;
    }
    // Colors are decided once, separately for stdout and stderr (see
    // arcommon::color), before anything is printed.
    arcommon::color::init(args.color);

    if args.type_list {
        arcommon::out!("{}", type_list());
        return;
    }

    // -0 only changes how file names are listed; anywhere else it would be
    // silently ignored, which a script relying on NUL separators must not
    // be left to discover by itself.
    if args.null && !(args.files_with_matches || args.files_without_match || args.files) {
        fail("-0/--null only applies to -l, -L and --files", 2);
    }
    // --json always lists each match's text and offsets under
    // "submatches", so -o has nothing to add; dropping it here also keeps
    // -A/-B/-C working, which -o would otherwise switch off.
    if args.json {
        args.only_matching = false;
    }

    // --files, -e and -f take no QUERY: the first positional is a PATH.
    let query_is_path = args.files || !args.patterns.is_empty() || !args.pattern_files.is_empty();
    args.paths = paths_from_positionals(
        query_is_path,
        &mut args.query,
        std::mem::take(&mut args.paths),
    );
    if args.paths.len() > 1 && args.paths.iter().any(|p| p == "-") {
        eprintln!(
            "{}",
            "error: - (stdin) can't be combined with other paths; search stdin \
             and the files in two runs"
                .err_red()
        );
        std::process::exit(2);
    }
    let stdin_path = args.paths.first().is_some_and(|p| p == "-");

    if args.files && stdin_path {
        eprintln!(
            "{}",
            "error: --files lists files in a directory tree; it can't \
             be combined with stdin input"
                .err_red()
        );
        std::process::exit(2);
    }

    // The actual set of patterns to search for: -e's list if any were
    // given, otherwise the single positional QUERY — which clap's
    // required_unless_present_any=["files","patterns"] guarantees is
    // present here whenever neither --files nor -e applies. Empty only
    // in --files mode, where it's never used for matching anyway.
    // -f/--file: read every pattern file now, before anything else, so a
    // missing or unreadable file fails fast. Patterns are kept with their
    // origin for error messages; -e patterns come first, then each file in
    // command-line order (this only matters for --replace group numbers).
    let config_error_code = if args.quiet { 2 } else { 1 };
    let mut file_patterns: Vec<(String, usize, String)> = Vec::new(); // (file, line, pattern)
    if !args.pattern_files.is_empty() {
        if args.pattern_files.iter().filter(|f| *f == "-").count() > 1 {
            fail("-f - (patterns from stdin) can be given only once", 2);
        }
        if args.pattern_files.iter().any(|f| f == "-") && stdin_path {
            fail(
                "stdin can't hold both the patterns (-f -) and the text to search (PATH -); \
                 give a file or directory to search",
                2,
            );
        }
        for file in &args.pattern_files {
            let contents = if file == "-" {
                let mut buf = String::new();
                io::Read::read_to_string(&mut io::stdin(), &mut buf)
                    .map(|_| buf)
                    .map_err(|e| format!("cannot read patterns from stdin: {e}"))
            } else {
                fs::read(file)
                    .map_err(|e| format!("cannot read pattern file '{file}': {e}"))
                    .and_then(|bytes| {
                        String::from_utf8(bytes)
                            .map_err(|_| format!("pattern file '{file}' is not valid UTF-8"))
                    })
            };
            match contents {
                Ok(text) => file_patterns.extend(
                    parse_pattern_file(&text)
                        .into_iter()
                        .map(|p| (file.clone(), p.line, p.pattern)),
                ),
                Err(e) => fail(&e, config_error_code),
            }
        }
        if file_patterns.is_empty() && args.patterns.is_empty() {
            let which = if args.pattern_files.len() == 1 {
                format!("'{}'", args.pattern_files[0])
            } else {
                "the pattern files".to_string()
            };
            fail(
                &format!(
                    "no patterns found in {which} (blank lines are skipped); \
                     an empty rule list would match nothing"
                ),
                config_error_code,
            );
        }
    }

    let patterns: Vec<String> = if !args.patterns.is_empty() || !file_patterns.is_empty() {
        args.patterns
            .iter()
            .cloned()
            .chain(file_patterns.iter().map(|(_, _, p)| p.clone()))
            .collect()
    } else if let Some(q) = &args.query {
        vec![q.clone()]
    } else {
        Vec::new()
    };

    // -S/--smart-case: case-insensitive only if EVERY pattern is
    // entirely lowercase; a single uppercase letter in any one of them
    // makes the whole search case-sensitive, since the final compiled
    // regex has one case-sensitivity setting shared across all patterns,
    // not a separate one per pattern. -S conflicts with -i at the CLI
    // level, so args.ignore_case is always false here when smart_case is
    // set, but the branch is written to stand on its own regardless.
    let ignore_case = if args.smart_case {
        smart_case_ignore_case(&patterns)
    } else {
        args.ignore_case
    };

    // --files never actually searches content (grep_file is never
    // called in that mode — see SearchConfig.files_only), so this regex
    // is a placeholder that satisfies SearchConfig's required `regex`
    // field without meaning anything; build_matcher/build_matcher_multi
    // only run when there's a real pattern set to compile.
    let regex = if args.files {
        Regex::new("").expect("the empty pattern always compiles")
    } else {
        let match_options = MatchOptions {
            fixed_strings: args.fixed_strings,
            ignore_case,
            whole_word: args.whole_word,
            whole_line: args.whole_line,
        };
        // build_matcher (not build_matcher_multi) is used for the plain
        // single-QUERY case specifically so that path's regex
        // construction — and every existing test against it — is
        // untouched by -e's addition; build_matcher_multi is a separate
        // function, not something build_matcher delegates to.
        let result = if args.patterns.is_empty() && file_patterns.is_empty() {
            let query = args.query.as_deref().expect(
                "clap's required_unless_present_any=[\"files\", \"patterns\", \"pattern_files\"] guarantees this",
            );
            build_matcher(query, match_options)
        } else {
            build_matcher_multi(&patterns, match_options).map_err(|e| {
                // With patterns from files, point at the offending line
                // instead of echoing a possibly huge list.
                match file_patterns
                    .iter()
                    .find(|(_, _, p)| build_matcher(p, match_options).is_err())
                {
                    Some((file, line, p)) => {
                        let why = build_matcher(p, match_options).unwrap_err();
                        format!("{file}:{line}: {why}")
                    }
                    None => e,
                }
            })
        };
        match result {
            Ok(re) => re,
            Err(e) => {
                eprintln!("{}", format!("error: {}", e).err_red());
                // Under -q, exit codes are the whole interface (0=match,
                // 1=no match, 2=error), matching grep's own convention — so a
                // config error has to land on 2, not 1, which -q reserves for
                // "ran fine, found nothing". Outside -q, this tool's own
                // convention (documented in the README) uses 1 for config/IO
                // errors, so that's untouched.
                std::process::exit(if args.quiet { 2 } else { 1 });
            }
        }
    };

    if let Some(replacement) = &args.replace
        && let Err(e) = check_replacement(&regex, replacement)
    {
        eprintln!("{}", format!("error: {}", e).err_red());
        std::process::exit(1);
    }

    let (ignore_dirs, ignore_dir_patterns) =
        build_ignore_dirs(args.no_ignore, args.exclude_dir, args.quiet);

    let include_pattern: Option<Pattern> = args
        .include
        .as_deref()
        .map(|p| compile_glob(p, "--include", args.quiet));

    let exclude_patterns: Vec<Pattern> = args
        .exclude
        .iter()
        .map(|p| compile_glob(p, "--exclude", args.quiet))
        .collect();

    // --type/--type-not: expand each validated type name into its globs.
    // type_name_parser already guaranteed every name is in TYPE_TABLE, and
    // every glob in TYPE_TABLE is hand-written and valid, so Pattern::new
    // here can't actually fail — expect() documents that invariant rather
    // than going through compile_glob's user-facing error path.
    fn expand_types(names: &[String]) -> Vec<Pattern> {
        let mut patterns = Vec::new();
        for name in names {
            let globs = type_globs(name).expect("validated by type_name_parser");
            for glob in globs.iter().copied() {
                patterns.push(Pattern::new(glob).expect("TYPE_TABLE globs must be valid"));
            }
        }
        patterns
    }
    let type_patterns: Vec<Pattern> = expand_types(&args.r#type);
    let type_not_patterns: Vec<Pattern> = expand_types(&args.type_not);

    let mut before_context = args.before_context.or(args.context).unwrap_or(0);
    let mut after_context = args.after_context.or(args.context).unwrap_or(0);
    if args.only_matching && (before_context > 0 || after_context > 0) {
        // Same behavior GNU grep documents for this combination: "With
        // the -o or --only-matching option, these options have no effect
        // and a warning is given upon their use." Warn rather than error,
        // since a script combining -o with a context flag it inherited
        // from elsewhere shouldn't be treated as a hard failure.
        eprintln!(
            "{}",
            "warning: -A/-B/-C have no effect with -o/--only-matching".err_yellow()
        );
        before_context = 0;
        after_context = 0;
    }
    let respect_gitignore = !args.no_ignore;

    // --json reports each replacement next to its submatch and keeps the
    // line exactly as read, so the search itself runs without -r.
    let json_replacement = if args.json { args.replace.take() } else { None };
    let json_mode = if args.files {
        JsonMode::Files
    } else if args.files_with_matches {
        JsonMode::FilesWithMatches
    } else if args.files_without_match {
        JsonMode::FilesWithoutMatch
    } else if args.count_per_file {
        JsonMode::Count
    } else {
        JsonMode::Content
    };

    let config = Arc::new(SearchConfig {
        regex,
        // Cosmetic/informational only (not used for matching — that's
        // config.regex): joins multiple -e patterns for display so
        // there's still something sensible here in that mode, rather
        // than just the first pattern or an empty string.
        query: if patterns.is_empty() {
            String::new()
        } else {
            patterns.join(", ")
        },
        ignore_case: args.ignore_case,
        line_number: args.line_number,
        ignore_dirs,
        ignore_dir_patterns,
        debug: args.debug,
        invert: args.invert,
        files_with_matches: args.files_with_matches,
        files_without_match: args.files_without_match,
        count_per_file: args.count_per_file,
        include_pattern,
        exclude_patterns,
        type_patterns,
        type_not_patterns,
        before_context,
        after_context,
        respect_gitignore,
        hidden: args.hidden,
        files_only: args.files,
        search_compressed: args.search_compressed,
        quiet: args.quiet,
        only_matching: args.only_matching,
        max_count: args.max_count.map(|v| v as usize),
        replace: args.replace.clone(),
        max_line_bytes: usize::try_from(args.max_line_size).unwrap_or(usize::MAX),
        max_decompressed_bytes: args.max_decompressed_size,
        max_filesize: args.max_filesize,
        line_prefilter: Default::default(),
        json: args.json,
    });

    let stats = SearchStats::new();
    let start_time = Instant::now();

    let patterns_from_stdin = args.pattern_files.iter().any(|f| f == "-");
    let use_stdin = if args.files || (patterns_from_stdin && args.paths.is_empty()) {
        // With -f -, stdin has already been read for the patterns, so the
        // data comes from PATH (default ".") and never from stdin.
        // --files always lists a directory tree — never falls back to
        // reading stdin, even if stdin happens to be piped and no PATH
        // was given (which would otherwise trigger the auto-detection
        // below). The `path == "-"` case is already rejected earlier as
        // a hard error, before this point.
        false
    } else {
        match args.paths.as_slice() {
            [] => !io::stdin().is_terminal(),
            _ => stdin_path,
        }
    };

    // Many output lines to a pipe or file would otherwise cost one write
    // syscall each. Not for a terminal (interactive use) or for stdin
    // input, which is often a live stream whose matches must come out as
    // they happen. Flushed below, before the statistics and every exit.
    if !use_stdin && !args.line_buffered && !io::stdout().is_terminal() {
        arcommon::out::enable_buffering();
    }

    // Paths that don't exist are reported now, by name, and skipped; the
    // others are still searched (exit status 1 at the end, as for any file
    // that could not be read).
    let (roots, missing_roots) = if use_stdin {
        (Vec::new(), 0)
    } else {
        search_roots(&args.paths)
    };

    let json_printer = args.json.then(|| {
        Arc::new(Mutex::new(JsonPrinter::stdout(
            json_mode,
            config.regex.clone(),
            json_replacement.clone(),
        )))
    });

    if use_stdin {
        let mut guard = json_printer.as_ref().map(|p| p.lock().unwrap());
        let out = StdinOut {
            null: args.null,
            json: guard.as_deref_mut(),
        };
        grep_stdin(&config, &stats, out);
    } else if let Some(printer) = &json_printer {
        let printer = Arc::clone(printer);
        parallel_grep(
            roots.clone(),
            args.jobs,
            config.clone(),
            stats.clone(),
            move |result| {
                printer.lock().unwrap().result(&result);
            },
        );
    } else {
        let mut printer = Printer::new(
            OutputMode {
                names_only: config.files_with_matches
                    || config.files_without_match
                    || config.files_only,
                count_per_file: config.count_per_file,
                line_number: config.line_number,
                null: args.null,
            },
            config.regex.clone(),
        );

        parallel_grep(
            roots.clone(),
            args.jobs,
            config,
            stats.clone(),
            move |result| printer.print(result),
        );
    }

    let duration = start_time.elapsed();

    // Written before the exit-status logic below, which leaves through
    // process::exit (no destructors, no implicit flush).
    if let Some(printer) = &json_printer {
        printer.lock().unwrap().finish(Totals {
            matched_lines: stats.matched_lines.load(Ordering::Relaxed),
            // stdin is one input, though no file was opened for it.
            files_searched: if use_stdin {
                1
            } else {
                stats.total_files.load(Ordering::Relaxed)
            },
            bytes_read: stats.bytes_read.load(Ordering::Relaxed),
            errors: stats.io_errors.load(Ordering::Relaxed) + missing_roots,
            elapsed_ms: duration.as_millis(),
            files_skipped_size: (args.max_filesize > 0)
                .then(|| stats.files_too_large.load(Ordering::Relaxed)),
        });
    }

    // Everything buffered goes out now: before the summary on stderr (so it
    // still comes last when both streams go to one place) and before the
    // exits below, since process::exit does not flush.
    arcommon::out::flush();

    // --stats and --debug both print this summary block — --debug
    // additionally prints per-file/per-dir operational error lines as it
    // goes (gated separately by `config.debug`/`args.debug` at each error
    // site in lib.rs), but the block itself is the same clean summary
    // either way, so a --stats user never sees the error noise and a
    // --debug user isn't missing anything they had before.
    if args.debug || args.stats {
        eprintln!("{}", "\n=== Search Statistics ===".err_yellow().bold());
        if use_stdin {
            eprintln!("Workers:            {}", "n/a (stdin mode)".err_cyan());
            eprintln!(
                "Bytes read:         {}",
                stats
                    .bytes_read
                    .load(Ordering::Relaxed)
                    .to_string()
                    .err_cyan()
            );
        } else {
            eprintln!(
                "Files discovered:   {}",
                stats
                    .files_discovered
                    .load(Ordering::Relaxed)
                    .to_string()
                    .err_cyan()
            );
            eprintln!(
                "Files searched:     {}",
                stats
                    .total_files
                    .load(Ordering::Relaxed)
                    .to_string()
                    .err_cyan()
            );
            let too_large = stats.files_too_large.load(Ordering::Relaxed);
            eprintln!(
                "Files skipped:      {}{}",
                stats
                    .files_skipped
                    .load(Ordering::Relaxed)
                    .to_string()
                    .err_cyan(),
                if too_large > 0 {
                    format!(" ({too_large} over --max-filesize)")
                } else {
                    String::new()
                }
            );
            eprintln!(
                "Directories:        {}",
                stats
                    .total_dirs
                    .load(Ordering::Relaxed)
                    .to_string()
                    .err_cyan()
            );
            eprintln!(
                "Bytes read:         {}",
                stats
                    .bytes_read
                    .load(Ordering::Relaxed)
                    .to_string()
                    .err_cyan()
            );
            eprintln!("Workers:            {}", args.jobs.to_string().err_cyan());
        }
        eprintln!(
            "Matches:            {}",
            stats
                .matched_lines
                .load(Ordering::Relaxed)
                .to_string()
                .err_green()
                .bold()
        );
        eprintln!("Elapsed:            {:.2?}", duration);
    }

    // Contract: if every file was read successfully, exit 0. If any file or
    // directory could not be read (permission denied, I/O error mid-read),
    // exit nonzero — even though the scan itself continued past those and
    // printed everything it could. Silently returning 0 when part of the
    // tree was unreadable would look like "no matches" when it might really
    // mean "some files were never searched", which is misleading for a
    // grep-like tool, especially in scripts checking $?.
    let io_error_count = stats.io_errors.load(Ordering::Relaxed);
    if io_error_count > 0 {
        arcommon::fs::print_unreadable_summary("argrep", io_error_count, args.debug);
    }

    if args.quiet {
        // -q: the exit code alone reports the outcome, following grep's
        // own convention — 0 = at least one match, 1 = no matches, 2 = an
        // error occurred (I/O or otherwise). This intentionally differs
        // from the tool's default (non -q) contract just below, where 0
        // always means "the scan ran" and 1 means "an I/O error occurred",
        // regardless of whether anything matched.
        std::process::exit(if io_error_count + missing_roots > 0 {
            2
        } else if stats.matched_lines.load(Ordering::Relaxed) > 0 {
            0
        } else {
            1
        });
    }

    if io_error_count + missing_roots > 0 {
        std::process::exit(1);
    }
}

/// Reads lines from stdin and prints those matching the config query.
/// Used when argrep is invoked as part of a pipeline: cmd | argrep "pattern"
/// Where `grep_stdin` writes: the usual text output, or `--json` events.
/// JSON events are built from the same `MatchResult` records the file
/// search produces, so both paths share one JSON writer.
struct StdinOut<'a> {
    /// `-0`: NUL-terminated name for -l/-L.
    null: bool,
    json: Option<&'a mut JsonPrinter<arcommon::out::Out>>,
}

impl StdinOut<'_> {
    const NAME: &'static str = "<stdin>";

    fn record(
        line_num: usize,
        text: &str,
        is_context: bool,
        count: Option<usize>,
    ) -> argrep::MatchResult {
        argrep::MatchResult {
            file_path: Arc::from(Path::new(Self::NAME)),
            line_num,
            line_content: text.to_string(),
            count,
            is_context,
            is_separator: false,
            highlights: None,
        }
    }

    /// -l / -L: the input's name.
    fn name(&mut self) {
        match &mut self.json {
            Some(j) => j.result(&Self::record(0, "", false, None)),
            None => print_file_name(Path::new(Self::NAME), self.null),
        }
    }

    /// A matching or context line.
    fn line(
        &mut self,
        text: &str,
        line_num: usize,
        is_context: bool,
        config: &argrep::SearchConfig,
    ) {
        match &mut self.json {
            Some(j) => j.result(&Self::record(line_num, text, is_context, None)),
            None => print_stdin_line(text, line_num, is_context, config),
        }
    }

    /// The "--" between context groups (text output only).
    fn separator(&mut self) {
        if self.json.is_none() {
            arcommon::outln!("{}", "--".cyan());
        }
    }

    /// -c: the count at EOF.
    fn count(&mut self, n: usize) {
        match &mut self.json {
            Some(j) => j.result(&Self::record(0, "", false, Some(n))),
            None => arcommon::outln!("{}: {}", Self::NAME.magenta(), n.to_string().green()),
        }
    }
}

fn grep_stdin(config: &argrep::SearchConfig, stats: &argrep::SearchStats, mut out: StdinOut<'_>) {
    let stdin = io::stdin();
    let mut line_num = 0usize;
    let mut match_count = 0usize;

    let before_ctx = config.before_context;
    let after_ctx = config.after_context;
    let has_context = before_ctx > 0 || after_ctx > 0;

    let mut before_buffer: std::collections::VecDeque<(usize, String)> =
        std::collections::VecDeque::with_capacity(before_ctx);
    let mut after_remaining = 0usize;
    let mut last_printed_line = 0usize;
    let mut has_printed_anything = false;
    // -m: mirrors grep_file's handling — see the comment there for why
    // this doesn't break immediately.
    let mut reached_max_count = false;

    for line in stdin.lock().lines().map_while(Result::ok) {
        if reached_max_count && after_remaining == 0 {
            break;
        }

        line_num += 1;
        // BufRead::lines() strips the newline it consumed, so this is an
        // approximation (off by one for a final line with no trailing
        // newline) — good enough for --stats' throughput/benchmarking
        // purpose without buffering raw bytes just to count them exactly.
        stats
            .bytes_read
            .fetch_add(line.len() + 1, Ordering::Relaxed);

        let line_matches = config.regex.is_match(&line);

        let should_emit = if config.invert {
            !line_matches
        } else {
            line_matches
        };

        if should_emit {
            match_count += 1;
            stats.matched_lines.fetch_add(1, Ordering::Relaxed);

            if config.quiet {
                // -q: exit status only, no output — takes priority over
                // -l/-c/etc. if also set, same as the file-search path.
                break;
            }

            if config.count_per_file {
                // accumulate — print after EOF
            } else if config.files_with_matches {
                // stdin has no filename — print "<stdin>" once then stop
                out.name();
                break;
            } else if config.files_without_match {
                // -L: stdin just produced a match, so it's disqualified —
                // same early-exit as grep_file, just without emitting
                // anything (the "no match" case is only known at EOF).
                break;
            } else if config.only_matching {
                // -o: one printed line per match occurrence, containing
                // only the matched text. Context is a no-op here too —
                // main.rs already zeroed before_context/after_context (and
                // warned) if -o was combined with -A/-B/-C, so has_context
                // is always false whenever this branch runs.
                if let Some(replacement) = &config.replace {
                    for text in replaced_matches(&config.regex, &line, replacement) {
                        let len = text.len();
                        print_stdin_highlighted(&text, &[(0, len)], line_num, config);
                    }
                } else {
                    for m in config.regex.find_iter(&line) {
                        print_stdin_line(m.as_str(), line_num, false, config);
                    }
                }
                last_printed_line = line_num;
                has_printed_anything = true;
            } else {
                if has_context {
                    let first_line_to_print = if let Some((b_num, _)) = before_buffer.front() {
                        std::cmp::min(*b_num, line_num)
                    } else {
                        line_num
                    };

                    if has_printed_anything && first_line_to_print > last_printed_line + 1 {
                        out.separator();
                    }

                    while let Some((b_num, b_content)) = before_buffer.pop_front() {
                        if b_num > last_printed_line {
                            out.line(&b_content, b_num, true, config);
                            last_printed_line = b_num;
                        }
                    }
                }

                match &config.replace {
                    Some(replacement) => {
                        let r = replace_matches(&config.regex, &line, replacement);
                        print_stdin_highlighted(&r.text, &r.spans, line_num, config);
                    }
                    None => out.line(&line, line_num, false, config),
                }
                last_printed_line = line_num;
                has_printed_anything = true;
                after_remaining = after_ctx;

                if before_ctx > 0 {
                    before_buffer.push_back((line_num, line.clone()));
                }
            }

            if let Some(max) = config.max_count
                && match_count >= max
            {
                reached_max_count = true;
            }
        } else if has_context
            && !config.count_per_file
            && !config.files_with_matches
            && !config.files_without_match
        {
            if after_remaining > 0 {
                out.line(&line, line_num, true, config);
                last_printed_line = line_num;
                after_remaining -= 1;
            }

            if before_ctx > 0 {
                if before_buffer.len() == before_ctx {
                    before_buffer.pop_front();
                }
                before_buffer.push_back((line_num, line.clone()));
            }
        }
    }

    if config.count_per_file && !config.quiet {
        out.count(match_count);
    }

    // -L: only reachable here if the loop ran to completion (EOF) without
    // ever hitting the early-exit break above, which only happens when
    // stdin produced zero matching lines end to end — exactly the case
    // -L wants to report. Unlike grep_file, there's no "file couldn't be
    // opened" case to guard against on the stdin path.
    if config.files_without_match && !config.quiet && match_count == 0 {
        out.name();
    }
}

/// Highlights every regex match in `line` in bold red.
///
/// Uses `find_iter` rather than `str::replace`, because with a real regex
/// pattern (e.g. `foo.*bar`) the matched text isn't necessarily equal to
/// the pattern string itself, so a literal string replace would either
/// miss it or (worse) replace unrelated literal occurrences of the
/// pattern text.
fn highlight_matches(line: &str, regex: &Regex) -> String {
    let mut highlighted = String::with_capacity(line.len());
    let mut last_end = 0;

    for m in regex.find_iter(line) {
        highlighted.push_str(&line[last_end..m.start()]);
        highlighted.push_str(&m.as_str().red().bold().to_string());
        last_end = m.end();
    }
    highlighted.push_str(&line[last_end..]);

    highlighted
}

/// Highlights the given byte ranges of `text` (already sanitized), as
/// produced by --replace. Ranges past the end (e.g. after trimming) are
/// clamped.
fn highlight_spans(text: &str, spans: &[(usize, usize)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for &(start, end) in spans {
        let (start, end) = (start.min(text.len()), end.min(text.len()));
        if start < last || start >= end {
            continue;
        }
        out.push_str(&text[last..start]);
        out.push_str(&text[start..end].red().bold().to_string());
        last = end;
    }
    out.push_str(&text[last..]);
    out
}

/// Prints a --replace result on the stdin path.
fn print_stdin_highlighted(
    text: &str,
    spans: &[(usize, usize)],
    line_num: usize,
    config: &argrep::SearchConfig,
) {
    // Not trimmed: with --replace the exact text matters (a replacement
    // may end in, or leave behind, trailing spaces).
    let shown = highlight_spans(text, spans);
    if config.line_number {
        arcommon::outln!("{}:{}", line_num.to_string().green(), shown);
    } else {
        arcommon::outln!("{}", shown);
    }
}

fn print_stdin_line(line: &str, line_num: usize, is_context: bool, config: &argrep::SearchConfig) {
    // Sanitize before anything else touches this line — highlight_matches
    // below only adds our own ANSI codes on top, so sanitizing first
    // guarantees we never escape those. See sanitize_for_display's doc
    // comment for why this doesn't affect what counts as a match, only
    // what gets printed for one (matching against stdin already happened
    // in grep_stdin, against the original unsanitized line, before this
    // function was ever called).
    let line = sanitize_for_display(line);

    if is_context {
        if config.line_number {
            arcommon::outln!("{}-{}", line_num.to_string().green(), line.trim_end());
        } else {
            arcommon::outln!("{}", line.trim_end());
        }
    } else {
        let highlighted = highlight_matches(&line, &config.regex);
        if config.line_number {
            arcommon::outln!(
                "{}:{}",
                line_num.to_string().green(),
                highlighted.trim_end()
            );
        } else {
            arcommon::outln!("{}", highlighted.trim_end());
        }
    }
}

/// Prints one file name for -l, -L or --files.
///
/// By default: escaped for the terminal (see `display_path`), colored, one
/// per line. With `-0`: the exact bytes followed by a NUL, so `xargs -0` and
/// other NUL-aware readers get every name back unchanged, including names
/// with spaces, newlines or control characters. Unless output is buffered
/// (then main flushes it at the end), flushed at once: NUL-separated output
/// never ends a line, so line-buffered stdout would hold it back.
/// The canonical roots to walk for the PATH arguments (`.` when none was
/// given), with results set to be reported under each PATH as typed (see
/// `arcommon::term::DisplayRoot`): `argrep foo src` prints `src/main.rs`,
/// not an absolute path. A PATH that does not exist is reported on stderr
/// and left out; the count of those is returned alongside.
fn search_roots(paths: &[String]) -> (Vec<PathBuf>, usize) {
    let implicit = paths.is_empty();
    let dot = [".".to_string()];
    let given = if implicit { &dot[..] } else { paths };
    let mut roots = Vec::new();
    let mut display = Vec::new();
    let mut missing = 0;
    for path in given {
        if let Err(err) = fs::metadata(path) {
            eprintln!(
                "{}",
                format!(
                    "argrep: {}: {}",
                    arcommon::sanitize_name(path),
                    arcommon::fs::error_text(&err)
                )
                .err_red()
            );
            missing += 1;
            continue;
        }
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
        display.push(arcommon::term::DisplayRoot::new(
            path,
            canonical.clone(),
            implicit,
        ));
        roots.push(canonical);
    }
    arcommon::term::set_display_roots(display);
    (roots, missing)
}

fn print_file_name(path: &Path, null: bool) {
    if null {
        let mut out = arcommon::out::Out;
        arcommon::out::check(
            out.write_all(&arcommon::fs::path_bytes(&arcommon::shown_arg_path(path)))
                .and_then(|()| out.write_all(b"\0")),
        );
        if !arcommon::out::is_buffered() {
            arcommon::out::flush();
        }
    } else {
        arcommon::outln!("{}", display_path(path).magenta());
    }
}

/// How results are printed, taken from the CLI flags once before the
/// search starts.
#[derive(Debug, Clone, Copy)]
struct OutputMode {
    /// -l, -L or --files: only file names are printed.
    names_only: bool,
    /// -c: one count per file.
    count_per_file: bool,
    /// -n: line numbers.
    line_number: bool,
    /// -0: NUL-terminated, unescaped file names.
    null: bool,
}

/// Appends `n` in decimal to `out`.
fn push_decimal(out: &mut Vec<u8>, mut n: usize) {
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[at..]);
}

/// Prints parallel_grep results.
///
/// A file's results arrive together (see argrep's `ResultSink`), so its
/// name, which takes more work to show than most lines (made relative to
/// the PATH as typed, escaped, colored), is prepared once per file and
/// reused for each of its lines.
struct Printer {
    mode: OutputMode,
    regex: Regex,
    /// Whether stdout is colored. Without color, a match looks like the
    /// rest of the line, so lines are printed without searching them again
    /// for highlighting.
    colored: bool,
    /// The file of the last result, and its name as printed.
    file: Option<(Arc<Path>, String)>,
    /// Reused to put an uncolored line together, written in one call.
    line: Vec<u8>,
}

impl Printer {
    fn new(mode: OutputMode, regex: Regex) -> Self {
        Printer {
            mode,
            regex,
            colored: colored::control::SHOULD_COLORIZE.should_colorize(),
            file: None,
            line: Vec::new(),
        }
    }

    /// The name of `path` as printed, prepared again only for a new file.
    fn name(&mut self, path: Arc<Path>) -> &str {
        // Results of one file share their path, so this is usually a
        // pointer comparison.
        let same = matches!(&self.file,
            Some((last, _)) if Arc::ptr_eq(last, &path) || last.as_os_str() == path.as_os_str());
        if !same {
            let name = display_path(&path).magenta().to_string();
            self.file = Some((path, name));
        }
        &self.file.as_ref().expect("just set").1
    }

    fn print(&mut self, result: argrep::MatchResult) {
        let OutputMode {
            names_only,
            count_per_file,
            line_number,
            null,
        } = self.mode;
        if result.is_separator {
            arcommon::outln!("{}", "--".cyan());
            return;
        }

        if names_only {
            // -l, -L, and --files all emit the same bare filename result
            // (line_num: 0, no content) — what distinguishes them is entirely
            // *which files ever produced a result at all* (see grep_file/
            // emit_file_listing/grep_stdin), not how that result prints.
            print_file_name(&result.file_path, null);
            return;
        }
        let colored = self.colored;
        if count_per_file {
            let count = result.count.unwrap_or(0).to_string();
            let name = self.name(result.file_path);
            arcommon::outln!("{}: {}", name, count.green());
            return;
        }

        let sep = if result.is_context { "-" } else { ":" };
        let highlighted;
        let content: &str = if result.is_context {
            result.line_content.trim_end()
        } else if let Some(spans) = &result.highlights {
            // --replace: highlight the inserted text, not regex matches
            // (the pattern may not even match the replaced line).
            // Not trimmed, unlike normal output: the replaced line is shown
            // exactly as it would read.
            highlighted = highlight_spans(&result.line_content, spans);
            &highlighted
        } else if colored {
            highlighted = highlight_matches(&result.line_content, &self.regex);
            highlighted.trim_end()
        } else {
            result.line_content.trim_end()
        };
        let line_num = result.line_num;
        self.name(result.file_path);
        let name = &self.file.as_ref().expect("set by name()").1;
        if colored {
            if line_number {
                let num = line_num.to_string();
                arcommon::outln!("{name}{sep}{}{sep}{content}", num.green());
            } else {
                arcommon::outln!("{name}{sep}{content}");
            }
            return;
        }
        // Uncolored output is what goes into pipes and files, often many
        // lines: put the line together as bytes, without the formatting
        // machinery, and write it in one call.
        let line = &mut self.line;
        line.clear();
        line.extend_from_slice(name.as_bytes());
        line.extend_from_slice(sep.as_bytes());
        if line_number {
            push_decimal(line, line_num);
            line.extend_from_slice(sep.as_bytes());
        }
        line.extend_from_slice(content.as_bytes());
        line.push(b'\n');
        arcommon::out::check(arcommon::out::Out.write_all(line));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Args, build_ignore_dirs, default_jobs, paths_from_positionals, smart_case_ignore_case,
        type_globs,
    };
    use arcommon::filetypes::TYPE_TABLE;
    use clap::Parser;

    #[test]
    fn push_decimal_writes_numbers_as_display_does() {
        for n in [0, 1, 9, 10, 99, 100, 12_345, usize::MAX] {
            let mut out = b"x".to_vec();
            super::push_decimal(&mut out, n);
            assert_eq!(out, format!("x{n}").into_bytes());
        }
    }

    // ── -f / --file ──────────────────────────────────────────────────────────

    #[test]
    fn pattern_file_replaces_query_and_is_repeatable() {
        let a = Args::try_parse_from(["argrep", "-f", "a.txt", "-f", "b.txt", "src"]).unwrap();
        assert_eq!(a.pattern_files, ["a.txt", "b.txt"]);
        // Parsing binds the lone positional to `query`; main() then moves
        // it to PATH via paths_from_positionals, exactly as for -e.
        assert_eq!(a.query.as_deref(), Some("src"));
        let a = Args::try_parse_from(["argrep", "--file", "rules.txt"]).unwrap();
        assert_eq!(a.pattern_files, ["rules.txt"]);
        assert!(a.query.is_none());
        let a = Args::try_parse_from(["argrep", "-f", "-", "."]).unwrap();
        assert_eq!(a.pattern_files, ["-"]);
    }

    #[test]
    fn pattern_file_combines_with_e_and_matching_flags() {
        for extra in [
            &["-e", "X"][..],
            &["-F"],
            &["-i"],
            &["-S"],
            &["-w"],
            &["-x"],
            &["-r", "Y"],
            &["-q"],
            &["-l"],
            &["-c"],
        ] {
            let mut argv = vec!["argrep", "-f", "p.txt", "."];
            argv.extend_from_slice(extra);
            assert!(Args::try_parse_from(&argv).is_ok(), "{argv:?}");
        }
    }

    // ── -r / --replace ───────────────────────────────────────────────────────

    #[test]
    fn replace_parses_short_long_empty_and_dash_values() {
        let a = Args::try_parse_from(["argrep", "foo", ".", "-r", "bar"]).unwrap();
        assert_eq!(a.replace.as_deref(), Some("bar"));
        let a = Args::try_parse_from(["argrep", "foo", "--replace", ""]).unwrap();
        assert_eq!(a.replace.as_deref(), Some(""));
        let a = Args::try_parse_from(["argrep", "foo", "-r", "-x-"]).unwrap();
        assert_eq!(a.replace.as_deref(), Some("-x-"));
        assert!(
            Args::try_parse_from(["argrep", "foo"])
                .unwrap()
                .replace
                .is_none()
        );
    }

    #[test]
    fn replace_works_with_output_shaping_flags() {
        for extra in [
            &["-o"][..],
            &["-n"],
            &["-C", "2"],
            &["-i", "-w"],
            &["-F"],
            &["-m", "3"],
        ] {
            let mut argv = vec!["argrep", "foo", ".", "-r", "X"];
            argv.extend_from_slice(extra);
            assert!(Args::try_parse_from(&argv).is_ok(), "{argv:?}");
        }
    }

    #[test]
    fn replace_conflicts_with_modes_that_print_no_content() {
        for flag in ["-l", "-L", "-c", "-v", "-q"] {
            let r = Args::try_parse_from(["argrep", "foo", ".", "-r", "X", flag]);
            assert!(r.is_err(), "-r with {flag} must be rejected");
        }
        assert!(Args::try_parse_from(["argrep", "--files", ".", "-r", "X"]).is_err());
    }

    // ── -j / --jobs boundary ─────────────────────────────────────────────────
    // `0` workers means the task queue is never drained, silently producing
    // an empty (wrong) result with exit code 0 — worse than a crash for
    // automation. This must be rejected at CLI parse time, not left to the
    // worker pool to (fail to) handle.

    #[test]
    fn jobs_zero_is_rejected_at_parse_time() {
        let result = Args::try_parse_from(["argrep", "foo", ".", "-j", "0"]);
        assert!(result.is_err(), "-j 0 must be a CLI parse error");
    }

    #[test]
    fn jobs_one_is_accepted() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-j", "1"]).unwrap();
        assert_eq!(args.jobs, 1);
    }

    #[test]
    fn jobs_two_is_accepted() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-j", "2"]).unwrap();
        assert_eq!(args.jobs, 2);
    }

    #[test]
    fn jobs_default_is_cpu_aware() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert_eq!(
            args.jobs,
            default_jobs(),
            "default -j must match the CPU-aware formula, not a hardcoded value"
        );
        assert!(
            (1..=16).contains(&args.jobs),
            "default -j must stay within the clamped [1, 16] range regardless \
             of how many cores the machine reports: got {}",
            args.jobs
        );
    }

    // ── -c / -l mutual exclusivity ───────────────────────────────────────────
    // -c (count per file) and -l (filenames only) imply different, mutually
    // incompatible output contracts ("filename:count" vs just "filename").
    // Silently letting one take precedence over the other (previously -l,
    // since it's checked first and `break`s before the -c branch is ever
    // reached) is a hidden, undocumented contract. Reject the combination
    // at parse time instead so the CLI is explicit about it.

    #[test]
    fn count_and_files_with_matches_together_is_rejected_at_parse_time() {
        let result = Args::try_parse_from(["argrep", "foo", ".", "-c", "-l"]);
        assert!(result.is_err(), "-c -l together must be a CLI parse error");
    }

    #[test]
    fn count_and_files_with_matches_together_is_rejected_regardless_of_order() {
        let result = Args::try_parse_from(["argrep", "foo", ".", "-l", "-c"]);
        assert!(result.is_err(), "-l -c together must be a CLI parse error");
    }

    #[test]
    fn count_alone_is_accepted() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-c"]).unwrap();
        assert!(args.count_per_file);
        assert!(!args.files_with_matches);
    }

    #[test]
    fn files_with_matches_alone_is_accepted() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-l"]).unwrap();
        assert!(args.files_with_matches);
        assert!(!args.count_per_file);
    }

    // ── -L / --files-without-match ───────────────────────────────────────────
    // Opposite of -l: mutually exclusive with both -l (contradictory output
    // contracts — a file can't be reported as both matching and not) and -c
    // (a per-line count doesn't mean anything for files -L never finishes
    // counting, since it stops reading as soon as one match rules a file
    // out).

    #[test]
    fn files_without_match_defaults_to_false() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(!args.files_without_match);
    }

    #[test]
    fn files_without_match_short_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-L"]).unwrap();
        assert!(args.files_without_match);
    }

    #[test]
    fn files_without_match_long_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--files-without-match"]).unwrap();
        assert!(args.files_without_match);
    }

    #[test]
    fn files_without_match_and_files_with_matches_together_is_rejected() {
        let result = Args::try_parse_from(["argrep", "foo", ".", "-L", "-l"]);
        assert!(result.is_err(), "-L -l together must be a CLI parse error");
    }

    #[test]
    fn files_without_match_and_files_with_matches_together_is_rejected_regardless_of_order() {
        let result = Args::try_parse_from(["argrep", "foo", ".", "-l", "-L"]);
        assert!(result.is_err(), "-l -L together must be a CLI parse error");
    }

    #[test]
    fn files_without_match_and_count_together_is_rejected() {
        let result = Args::try_parse_from(["argrep", "foo", ".", "-L", "-c"]);
        assert!(result.is_err(), "-L -c together must be a CLI parse error");
    }

    #[test]
    fn files_without_match_can_be_combined_with_invert() {
        // Unlike -c/-l, combining -L with -v has a coherent (if narrow)
        // meaning: "files where every selected (inverted) line matched",
        // i.e. files with zero non-matching lines. Not rejected.
        let args = Args::try_parse_from(["argrep", "foo", ".", "-L", "-v"]).unwrap();
        assert!(args.files_without_match);
        assert!(args.invert);
    }

    #[test]
    fn default_ignores_included_when_not_no_ignore() {
        let (names, _patterns) = build_ignore_dirs(false, vec![], false);
        assert!(names.contains(".git"));
        assert!(names.contains("node_modules"));
        assert!(names.contains("__pycache__"));
        // Not a default: it is real source in some trees (Linux's
        // drivers/target); build output is left to .gitignore.
        assert!(!names.contains("target"));
    }

    #[test]
    fn no_ignore_excludes_default_ignores() {
        let (names, patterns) = build_ignore_dirs(true, vec![], false);
        assert!(names.is_empty());
        assert!(patterns.is_empty());
    }

    #[test]
    fn explicit_ignore_honored_alongside_defaults() {
        let (names, _patterns) = build_ignore_dirs(false, vec!["vendor".to_string()], false);
        assert!(names.contains("vendor"));
        assert!(names.contains(".git"));
    }

    #[test]
    fn explicit_ignore_honored_even_with_no_ignore() {
        let (names, patterns) = build_ignore_dirs(true, vec!["vendor".to_string()], false);
        assert_eq!(names.len(), 1);
        assert!(names.contains("vendor"));
        assert!(patterns.is_empty());
    }

    #[test]
    fn glob_exclude_dir_entry_becomes_a_pattern_not_a_literal_name() {
        // "build*" contains a glob metacharacter, so it should be routed
        // to the pattern list, not treated as a literal directory name.
        let (names, patterns) = build_ignore_dirs(true, vec!["build*".to_string()], false);
        assert!(names.is_empty());
        assert_eq!(patterns.len(), 1);
        assert!(patterns[0].matches("build"));
        assert!(patterns[0].matches("build-tools"));
        assert!(!patterns[0].matches("target"));
    }

    #[test]
    fn plain_and_glob_exclude_dir_entries_can_be_combined() {
        let (names, patterns) = build_ignore_dirs(
            true,
            vec!["node_modules".to_string(), "build*".to_string()],
            false,
        );
        assert!(names.contains("node_modules"));
        assert_eq!(patterns.len(), 1);
    }

    // ── --hidden ────────────────────────────────────────────────────────────
    // Independent of --no-ignore at the CLI level too: no conflicts_with in
    // either direction, since --hidden lifts the dot-prefix check and
    // --no-ignore lifts gitignore/DEFAULT_IGNORES filtering — two different
    // layers that are meant to be combined (see the doc comment on the
    // Args::hidden field for the "search literally everything" case).

    #[test]
    fn hidden_flag_defaults_to_false() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(!args.hidden);
    }

    #[test]
    fn hidden_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--hidden"]).unwrap();
        assert!(args.hidden);
    }

    #[test]
    fn hidden_and_no_ignore_can_be_combined() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--hidden", "--no-ignore"]).unwrap();
        assert!(args.hidden);
        assert!(args.no_ignore);
    }

    #[test]
    fn hidden_does_not_imply_no_ignore() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--hidden"]).unwrap();
        assert!(args.hidden);
        assert!(
            !args.no_ignore,
            "--hidden alone must not also set --no-ignore — they're \
             separate filtering layers"
        );
    }

    // ── --max-line-size / --max-decompressed-size ────────────────────────────

    #[test]
    fn size_limit_flags_have_safe_defaults() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert_eq!(args.max_line_size, argrep::DEFAULT_MAX_LINE_BYTES as u64);
        assert_eq!(
            args.max_decompressed_size,
            argrep::DEFAULT_MAX_DECOMPRESSED_BYTES
        );
    }

    #[test]
    fn size_limit_flags_accept_suffixes_and_zero() {
        let args = Args::try_parse_from([
            "argrep",
            "foo",
            ".",
            "--max-line-size",
            "512K",
            "--max-decompressed-size",
            "0",
        ])
        .unwrap();
        assert_eq!(args.max_line_size, 512 * 1024);
        assert_eq!(args.max_decompressed_size, 0);
    }

    #[test]
    fn max_filesize_defaults_to_unlimited_and_takes_suffixes() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert_eq!(args.max_filesize, 0, "no limit unless asked");
        for (given, bytes) in [
            ("10M", 10 << 20),
            ("50MB", 50 << 20),
            ("512B", 512),
            ("0", 0),
        ] {
            let args =
                Args::try_parse_from(["argrep", "foo", ".", "--max-filesize", given]).unwrap();
            assert_eq!(args.max_filesize, bytes, "{given}");
        }
        assert!(Args::try_parse_from(["argrep", "foo", ".", "--max-filesize", "big"]).is_err());
    }

    #[test]
    fn size_limit_flags_reject_garbage() {
        assert!(Args::try_parse_from(["argrep", "foo", ".", "--max-line-size", "abc"]).is_err());
    }

    // ── -z / --search-compressed ─────────────────────────────────────────────

    #[test]
    fn search_compressed_flag_defaults_to_false() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(!args.search_compressed);
    }

    #[test]
    fn search_compressed_short_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-z"]).unwrap();
        assert!(args.search_compressed);
    }

    #[test]
    fn search_compressed_long_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--search-compressed"]).unwrap();
        assert!(args.search_compressed);
    }

    #[test]
    fn search_compressed_is_accepted_with_files() {
        // Harmless no-op combined with --files (content, compressed or
        // not, is never read in that mode) — accepted, not rejected, same
        // as -i/-F/-w/-x under --files.
        let args = Args::try_parse_from(["argrep", "--files", "-z", "."]).unwrap();
        assert!(args.files);
        assert!(args.search_compressed);
    }

    // ── --type / --type-not ────────────────────────────────────────────────
    // Deliberately a small, fixed built-in type table for now (see
    // TYPE_TABLE's doc comment) — --type-add/--type-clear are left for
    // later, per the review that requested this feature. --type-list is
    // tested in tests/type_list_output.rs.

    #[test]
    fn type_defaults_to_empty() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(args.r#type.is_empty());
        assert!(args.type_not.is_empty());
    }

    #[test]
    fn type_accepts_a_known_name() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--type", "rust"]).unwrap();
        assert_eq!(args.r#type, vec!["rust".to_string()]);
    }

    #[test]
    fn newly_added_type_names_are_accepted() {
        for name in ["go", "java", "c", "cpp", "html", "css", "sql", "xml"] {
            let args = Args::try_parse_from(["argrep", "foo", ".", "--type", name]).unwrap();
            assert_eq!(
                args.r#type,
                vec![name.to_string()],
                "--type {name} must parse successfully"
            );
        }
    }

    #[test]
    fn c_and_cpp_types_have_the_expected_globs_and_dont_overlap_on_h() {
        // Locks in a specific judgment call from review: a bare .h file
        // is far more commonly plain C in practice, so "*.h" belongs
        // only to "c", not also to "cpp" (whose headers more often use
        // .hpp/.hh/.hxx). Written directly against TYPE_TABLE, since
        // that's where the actual decision lives — an integration test
        // using an arbitrary glob list wouldn't exercise this table
        // entry at all.
        assert_eq!(type_globs("c"), Some(["*.c", "*.h"].as_slice()));
        assert_eq!(
            type_globs("cpp"),
            Some(["*.cpp", "*.cc", "*.cxx", "*.hpp"].as_slice())
        );
        assert!(
            !type_globs("cpp").unwrap().contains(&"*.h"),
            "*.h must not also be listed under cpp"
        );
    }

    #[test]
    fn type_can_be_given_multiple_times() {
        let args =
            Args::try_parse_from(["argrep", "foo", ".", "--type", "rust", "--type", "python"])
                .unwrap();
        assert_eq!(args.r#type, vec!["rust".to_string(), "python".to_string()]);
    }

    #[test]
    fn type_rejects_an_unknown_name_at_parse_time() {
        let result = Args::try_parse_from(["argrep", "foo", ".", "--type", "cobol"]);
        assert!(
            result.is_err(),
            "an unknown --type name must be a CLI parse error, not a \
             silently-empty filter"
        );
    }

    #[test]
    fn type_not_accepts_a_known_name() {
        let args =
            Args::try_parse_from(["argrep", "foo", ".", "--type-not", "javascript"]).unwrap();
        assert_eq!(args.type_not, vec!["javascript".to_string()]);
    }

    #[test]
    fn type_not_rejects_an_unknown_name_at_parse_time() {
        let result = Args::try_parse_from(["argrep", "foo", ".", "--type-not", "cobol"]);
        assert!(result.is_err());
    }

    #[test]
    fn type_and_type_not_can_be_combined() {
        // Not rejected at the CLI level, even for the same name — same
        // "not mutually exclusive, negative filter just wins" precedent
        // as --include/--exclude overlapping on the same file.
        let args =
            Args::try_parse_from(["argrep", "foo", ".", "--type", "rust", "--type-not", "rust"])
                .unwrap();
        assert_eq!(args.r#type, vec!["rust".to_string()]);
        assert_eq!(args.type_not, vec!["rust".to_string()]);
    }

    #[test]
    fn all_type_table_entries_compile_as_valid_globs() {
        // Every glob in TYPE_TABLE is expected to be a compile-time-valid
        // pattern (main() builds them with Pattern::new(...).expect(...),
        // treating a failure here as a bug in the table, not a user
        // error) — this test is what actually backs that invariant.
        for (name, globs) in TYPE_TABLE {
            assert!(!globs.is_empty(), "type '{name}' has no globs");
            for glob in *globs {
                assert!(
                    glob::Pattern::new(glob).is_ok(),
                    "type '{name}' has an invalid glob: '{glob}'"
                );
            }
        }
    }

    // ── --files ───────────────────────────────────────────────────────────
    // QUERY becomes optional, every positional under --files is a PATH,
    // and --files conflicts with every flag that presupposes real content
    // search. paths_from_positionals is tested directly (it's a pure
    // function) rather than only through full CLI parsing, since it's
    // where the actual positional-reinterpretation logic lives.

    #[test]
    fn files_flag_defaults_to_false() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(!args.files);
    }

    #[test]
    fn query_is_not_required_with_files() {
        let args = Args::try_parse_from(["argrep", "--files"]).unwrap();
        assert!(args.files);
        assert!(args.query.is_none());
    }

    #[test]
    fn query_is_still_required_without_files() {
        let result = Args::try_parse_from(["argrep"]);
        assert!(
            result.is_err(),
            "QUERY must still be required when --files is not given"
        );
    }

    #[test]
    fn files_conflicts_with_flags_that_need_real_content_search() {
        for flag in ["-l", "-L", "-c", "-v", "-o", "-n", "-q"] {
            let result = Args::try_parse_from(["argrep", "--files", flag, "."]);
            assert!(
                result.is_err(),
                "--files combined with {flag} must be a CLI parse error"
            );
        }
        for (flag, value) in [("-m", "1"), ("-A", "1"), ("-B", "1"), ("-C", "1")] {
            let result = Args::try_parse_from(["argrep", "--files", flag, value, "."]);
            assert!(
                result.is_err(),
                "--files combined with {flag} {value} must be a CLI parse error"
            );
        }
    }

    #[test]
    fn files_accepts_filtering_flags() {
        // --files is specifically meant to combine with every traversal
        // filter — that's the whole point of the feature (a debugging
        // view of the traversal engine).
        let args = Args::try_parse_from([
            "argrep",
            "--files",
            "--hidden",
            "--no-ignore",
            "--type",
            "rust",
            "--exclude",
            "*.generated.rs",
            ".",
        ])
        .unwrap();
        assert!(args.files);
        assert!(args.hidden);
        assert!(args.no_ignore);
        assert_eq!(args.r#type, vec!["rust".to_string()]);
        assert_eq!(args.exclude, vec!["*.generated.rs".to_string()]);
    }

    #[test]
    fn files_accepts_harmless_query_flags_with_no_effect() {
        // -i/-F/-w/-x only configure how QUERY becomes a regex, and
        // --files never builds a real one — accepted, not rejected,
        // since there's nothing contradictory about them, just nothing
        // for them to do.
        let args = Args::try_parse_from(["argrep", "--files", "-i", "-F", "."]).unwrap();
        assert!(args.files);
        assert!(args.ignore_case);
        assert!(args.fixed_strings);
    }

    fn positionals(query_is_path: bool, argv: &[&str]) -> (Option<String>, Vec<String>) {
        let mut full = vec!["argrep"];
        full.extend(argv);
        let mut args = Args::try_parse_from(full).unwrap();
        let paths = paths_from_positionals(query_is_path, &mut args.query, args.paths);
        (args.query, paths)
    }

    #[test]
    fn several_paths_follow_the_query() {
        assert_eq!(
            positionals(false, &["foo", "src", "tests"]),
            (Some("foo".into()), vec!["src".into(), "tests".into()])
        );
        assert_eq!(positionals(false, &["foo"]), (Some("foo".into()), vec![]));
    }

    #[test]
    fn with_files_every_positional_is_a_path() {
        // `argrep --files .`: clap binds "." to the query slot.
        assert_eq!(
            positionals(true, &["--files", "."]),
            (None, vec![".".into()])
        );
        assert_eq!(
            positionals(true, &["--files", "src", "tests"]),
            (None, vec!["src".into(), "tests".into()])
        );
        assert_eq!(positionals(true, &["--files"]), (None, vec![]));
    }

    // ── -e / --regexp ─────────────────────────────────────────────────────

    #[test]
    fn patterns_defaults_to_empty() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(args.patterns.is_empty());
    }

    #[test]
    fn query_is_not_required_with_e() {
        let args = Args::try_parse_from(["argrep", "-e", "TODO"]).unwrap();
        assert!(args.query.is_none());
        assert_eq!(args.patterns, vec!["TODO".to_string()]);
    }

    #[test]
    fn e_can_be_given_multiple_times() {
        let args = Args::try_parse_from(["argrep", "-e", "TODO", "-e", "FIXME", "-e", "HACK", "."])
            .unwrap();
        assert_eq!(
            args.patterns,
            vec!["TODO".to_string(), "FIXME".to_string(), "HACK".to_string()]
        );
    }

    #[test]
    fn with_e_every_positional_is_a_path() {
        // `argrep -e TODO .`: QUERY is never an additional pattern once -e
        // is given, so "." and anything after it are paths.
        assert_eq!(
            positionals(true, &["-e", "TODO", "."]),
            (None, vec![".".into()])
        );
        assert_eq!(
            positionals(true, &["-e", "TODO", "src", "tests"]),
            (None, vec!["src".into(), "tests".into()])
        );
    }

    #[test]
    fn e_accepted_alongside_a_path_positional() {
        let args = Args::try_parse_from(["argrep", "-e", "TODO", "src"]).unwrap();
        assert_eq!(args.patterns, vec!["TODO".to_string()]);
        // Parsing alone can't distinguish "src" as path vs. leftover
        // query slot — that's paths_from_positionals's job in main(), covered
        // above. This test only confirms clap accepts the combination.
    }

    // ── -S / --smart-case ────────────────────────────────────────────────

    #[test]
    fn smart_case_flag_defaults_to_false() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(!args.smart_case);
    }

    #[test]
    fn smart_case_short_and_long_flags_are_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-S"]).unwrap();
        assert!(args.smart_case);
        let args = Args::try_parse_from(["argrep", "foo", ".", "--smart-case"]).unwrap();
        assert!(args.smart_case);
    }

    #[test]
    fn smart_case_conflicts_with_ignore_case() {
        let result = Args::try_parse_from(["argrep", "foo", ".", "-S", "-i"]);
        assert!(
            result.is_err(),
            "-S and -i together must be a CLI parse error — this project \
             doesn't implement ripgrep's order-sensitive \"last flag \
             wins\" rule"
        );
    }

    #[test]
    fn smart_case_accepted_with_e_and_fixed_strings() {
        let args = Args::try_parse_from(["argrep", "-e", "error", "-S", "-F", "."]).unwrap();
        assert!(args.smart_case);
        assert!(args.fixed_strings);
        assert_eq!(args.patterns, vec!["error".to_string()]);
    }

    #[test]
    fn smart_case_ignore_case_true_for_all_lowercase_pattern() {
        assert!(smart_case_ignore_case(&["error".to_string()]));
    }

    #[test]
    fn smart_case_ignore_case_false_for_any_uppercase_letter() {
        assert!(!smart_case_ignore_case(&["Error".to_string()]));
        assert!(
            !smart_case_ignore_case(&["errOr".to_string()]),
            "an uppercase letter anywhere in the pattern, not just at \
             the start, must trigger case-sensitivity"
        );
    }

    #[test]
    fn smart_case_ignore_case_considers_all_patterns_together() {
        // The multi-pattern generalization: one uppercase letter in ANY
        // pattern makes the whole (combined) search case-sensitive, even
        // if every other pattern is entirely lowercase — there's no
        // per-pattern case sensitivity in the final regex.
        assert!(
            !smart_case_ignore_case(&["error".to_string(), "Panic".to_string()]),
            "any single pattern with an uppercase letter must make the \
             whole set case-sensitive"
        );
        assert!(smart_case_ignore_case(&[
            "error".to_string(),
            "panic".to_string(),
            "fatal".to_string()
        ]));
    }

    #[test]
    fn smart_case_ignore_case_true_for_digits_and_punctuation_only() {
        // No letters at all (of either case) counts as "entirely
        // lowercase" for this purpose — there's no uppercase letter to
        // object to.
        assert!(smart_case_ignore_case(&["4042".to_string()]));
        assert!(smart_case_ignore_case(&["error_code-500".to_string()]));
    }

    #[test]
    fn smart_case_ignore_case_of_empty_pattern_list_is_true() {
        // Vacuously true ("every pattern is lowercase" holds trivially
        // over zero patterns) — not a case this should ever actually
        // reach in practice (--files mode never calls this), but the
        // function should still have a sane, unsurprising answer rather
        // than panicking on an empty slice.
        assert!(smart_case_ignore_case(&[]));
    }

    // ── --stats ───────────────────────────────────────────────────────────
    // Independent of --debug: neither implies nor conflicts with the
    // other. Both trigger the same summary block in main() (see the doc
    // comment on Args::stats); this module only covers CLI parsing, not
    // what gets printed — that's covered by the SearchStats counters
    // themselves in the integration tests.

    #[test]
    fn stats_flag_defaults_to_false() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(!args.stats);
    }

    #[test]
    fn stats_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--stats"]).unwrap();
        assert!(args.stats);
    }

    #[test]
    fn stats_and_debug_can_be_combined() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--stats", "--debug"]).unwrap();
        assert!(args.stats);
        assert!(args.debug);
    }

    #[test]
    fn stats_does_not_imply_debug() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--stats"]).unwrap();
        assert!(args.stats);
        assert!(
            !args.debug,
            "--stats alone must not also set --debug — a --stats user \
             should get the clean summary without per-item error noise"
        );
    }

    // ── -F / --fixed-strings ─────────────────────────────────────────────────

    #[test]
    fn fixed_strings_flag_defaults_to_false() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(!args.fixed_strings);
    }

    #[test]
    fn fixed_strings_short_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo.bar", ".", "-F"]).unwrap();
        assert!(args.fixed_strings);
    }

    #[test]
    fn fixed_strings_long_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo.bar", ".", "--fixed-strings"]).unwrap();
        assert!(args.fixed_strings);
    }

    // ── -w / --word-regexp and -x / --line-regexp ───────────────────────────

    #[test]
    fn whole_word_and_whole_line_default_to_false() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(!args.whole_word);
        assert!(!args.whole_line);
    }

    #[test]
    fn whole_word_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-w"]).unwrap();
        assert!(args.whole_word);
    }

    #[test]
    fn whole_line_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-x"]).unwrap();
        assert!(args.whole_line);
    }

    #[test]
    fn whole_word_and_whole_line_can_be_combined() {
        // Unlike -c/-l, -w and -x aren't mutually exclusive: "-wx" means
        // "the whole line must consist of exactly this word", which is a
        // meaningful (if narrow) constraint, not a contradiction.
        let args = Args::try_parse_from(["argrep", "foo", ".", "-w", "-x"]).unwrap();
        assert!(args.whole_word);
        assert!(args.whole_line);
    }

    // ── -q / --quiet ─────────────────────────────────────────────────────────

    #[test]
    fn quiet_flag_defaults_to_false() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(!args.quiet);
    }

    #[test]
    fn quiet_short_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-q"]).unwrap();
        assert!(args.quiet);
    }

    #[test]
    fn quiet_long_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--quiet"]).unwrap();
        assert!(args.quiet);
    }

    #[test]
    fn quiet_can_be_combined_with_other_output_flags_at_parse_time() {
        // -q takes priority over -l/-c/-n at runtime (nothing is printed
        // either way), but there's no reason to reject the combination at
        // the CLI level — same as real grep.
        let args = Args::try_parse_from(["argrep", "foo", ".", "-q", "-l"]).unwrap();
        assert!(args.quiet);
        assert!(args.files_with_matches);
    }

    // ── -o / --only-matching ─────────────────────────────────────────────────

    #[test]
    fn only_matching_flag_defaults_to_false() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(!args.only_matching);
    }

    #[test]
    fn only_matching_short_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-o"]).unwrap();
        assert!(args.only_matching);
    }

    #[test]
    fn only_matching_long_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--only-matching"]).unwrap();
        assert!(args.only_matching);
    }

    #[test]
    fn only_matching_and_invert_together_is_rejected_at_parse_time() {
        // Unlike -w/-x, -o and -v don't have a coherent combined meaning:
        // -v selects whole lines that *don't* contain any match, so there's
        // nothing for -o to extract from them. Rejected outright rather
        // than silently doing something surprising.
        let result = Args::try_parse_from(["argrep", "foo", ".", "-o", "-v"]);
        assert!(result.is_err());
    }

    #[test]
    fn only_matching_can_be_combined_with_context_flags_at_parse_time() {
        // Unlike -o/-v, -o with -A/-B/-C isn't a CLI parse error — main()
        // warns and zeroes the context out at runtime instead, matching
        // GNU grep's own documented behavior ("these options have no
        // effect and a warning is given"). The zeroing itself happens in
        // main()'s body, not at the Args level, so this test only confirms
        // parsing succeeds; it isn't a substitute for a run-time check.
        let args = Args::try_parse_from(["argrep", "foo", ".", "-o", "-C", "2"]).unwrap();
        assert!(args.only_matching);
        assert_eq!(args.context, Some(2));
    }

    #[test]
    fn only_matching_can_be_combined_with_count_and_files_flags() {
        // -c/-l both take priority over -o at runtime (same as real grep),
        // but the combination is legal, not rejected.
        let args = Args::try_parse_from(["argrep", "foo", ".", "-o", "-c"]).unwrap();
        assert!(args.only_matching);
        assert!(args.count_per_file);
    }

    // ── -m / --max-count ─────────────────────────────────────────────────────

    #[test]
    fn max_count_defaults_to_unlimited() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert_eq!(args.max_count, None);
    }

    #[test]
    fn max_count_short_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "-m", "3"]).unwrap();
        assert_eq!(args.max_count, Some(3));
    }

    #[test]
    fn max_count_long_flag_is_parsed() {
        let args = Args::try_parse_from(["argrep", "foo", ".", "--max-count", "3"]).unwrap();
        assert_eq!(args.max_count, Some(3));
    }

    #[test]
    fn max_count_zero_is_rejected_at_parse_time() {
        // Real grep's exact behavior for -m 0 (stop before any output at
        // all) is a corner case not worth replicating precisely; rejecting
        // it outright gives a clear, unambiguous contract instead: -m N
        // always means "show N matching lines", N >= 1. Same reasoning as
        // -j 0 being rejected elsewhere in this file.
        let result = Args::try_parse_from(["argrep", "foo", ".", "-m", "0"]);
        assert!(result.is_err());
    }

    #[test]
    fn max_count_can_be_combined_with_context_and_invert() {
        let args =
            Args::try_parse_from(["argrep", "foo", ".", "-m", "2", "-C", "1", "-v"]).unwrap();
        assert_eq!(args.max_count, Some(2));
        assert_eq!(args.context, Some(1));
        assert!(args.invert);
    }

    // ── --exclude / --exclude-dir ────────────────────────────────────────────

    #[test]
    fn exclude_defaults_to_empty() {
        let args = Args::try_parse_from(["argrep", "foo", "."]).unwrap();
        assert!(args.exclude.is_empty());
    }

    #[test]
    fn exclude_can_be_given_multiple_times() {
        let args = Args::try_parse_from([
            "argrep",
            "foo",
            ".",
            "--exclude",
            "*.min.js",
            "--exclude",
            "*.lock",
        ])
        .unwrap();
        assert_eq!(args.exclude, vec!["*.min.js", "*.lock"]);
    }

    #[test]
    fn exclude_dir_can_be_given_multiple_times() {
        let args = Args::try_parse_from([
            "argrep",
            "foo",
            ".",
            "--exclude-dir",
            "node_modules",
            "--exclude-dir",
            "build*",
        ])
        .unwrap();
        assert_eq!(args.exclude_dir, vec!["node_modules", "build*"]);
    }

    #[test]
    fn ignore_still_works_as_an_alias_for_exclude_dir() {
        // --exclude-dir is the new primary name (matches grep's own
        // naming), but --ignore predates it in this codebase and keeps
        // working identically, so existing scripts/muscle memory aren't
        // broken by the rename.
        let args = Args::try_parse_from(["argrep", "foo", ".", "--ignore", "vendor"]).unwrap();
        assert_eq!(args.exclude_dir, vec!["vendor"]);
    }
}
