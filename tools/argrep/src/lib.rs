use arcommon::color::ErrPaint;
use arcommon::{
    ignore::{IgnoreStack, is_ignored},
    walk::{self, Queue},
};
use crossbeam_channel::bounded;
use flate2::bufread::GzDecoder;
use glob::Pattern;
use regex::{Regex, RegexBuilder};
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File},
    io::{self, BufRead, BufReader, Chain, Cursor, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock, RwLock, RwLockWriteGuard,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

/// Default cap on a single line's length, in bytes (4 MiB). Lines longer
/// than this are skipped rather than buffered whole; see
/// `SearchConfig::max_line_bytes`. Large enough for minified JS bundles and
/// long JSON-lines records, small enough that N worker threads each holding
/// one can't exhaust memory.
pub const DEFAULT_MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Default cap on the decompressed size of a single `-z` file, in bytes
/// (1 GiB). Gzip compresses repetitive input roughly 1000:1, so without a
/// cap a ~1 MB file can expand to gigabytes (a "gzip bomb").
pub const DEFAULT_MAX_DECOMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;

/// Parses a human-friendly size such as `4M`, `512K`, `1G`, `10MB`, `512B`
/// or `1048576` (binary multiples: K = 1024; the trailing `B` is optional
/// and case does not matter). `0` is valid and means "unlimited" for the
/// flags that use this. Used as a clap value_parser.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    if t.is_empty() {
        return Err("size must not be empty".to_string());
    }
    // An optional trailing B: "10MB" = "10M", "512B" = "512".
    let t = t
        .strip_suffix(['B', 'b'])
        .filter(|rest| !rest.is_empty())
        .unwrap_or(t);
    let (digits, mult) = match t.chars().last().unwrap().to_ascii_uppercase() {
        'K' => (&t[..t.len() - 1], 1024u64),
        'M' => (&t[..t.len() - 1], 1024 * 1024),
        'G' => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        'T' => (&t[..t.len() - 1], 1024 * 1024 * 1024 * 1024),
        _ => (t, 1),
    };
    let n: u64 = digits.trim().parse().map_err(|_| {
        format!("invalid size '{s}' (expected e.g. 4M, 512K, 10MB, 1G, or a byte count)")
    })?;
    n.checked_mul(mult)
        .ok_or_else(|| format!("size '{s}' is too large"))
}

/// Reads one line (through `\n`, inclusive) into `buf`, but never stores
/// more than `max_line + 2` bytes (room for a `\r\n` terminator beyond the
/// limit). Bytes past that are consumed from the reader and discarded, so
/// memory stays bounded no matter how long the line is. Returns
/// `(bytes consumed from reader, overflowed)`; consumed == 0 means EOF.
/// `max_line == 0` means unlimited.
fn read_line_capped<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_line: usize,
) -> std::io::Result<(usize, bool)> {
    let limit = if max_line == 0 {
        usize::MAX
    } else {
        max_line.saturating_add(2)
    };
    let mut total = 0usize;
    let mut overflow = false;
    loop {
        let (done, used) = {
            let avail = match reader.fill_buf() {
                Ok(a) => a,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if avail.is_empty() {
                return Ok((total, overflow));
            }
            let (chunk, done) = match memchr::memchr(b'\n', avail) {
                Some(i) => (&avail[..=i], true),
                None => (avail, false),
            };
            if !overflow {
                let room = limit.saturating_sub(buf.len());
                if chunk.len() <= room {
                    buf.extend_from_slice(chunk);
                } else {
                    buf.extend_from_slice(&chunk[..room]);
                    overflow = true;
                }
            }
            (done, chunk.len())
        };
        reader.consume(used);
        total += used;
        if done {
            return Ok((total, overflow));
        }
    }
}

/// Directories skipped during text search unless --no-ignore is given: the
/// defaults every artools tool shares (`.git`, `node_modules`,
/// `__pycache__`). Build output such as Cargo's `target/` is deliberately
/// not on the list: a name alone can't tell build output from source
/// (Linux has `drivers/target` and `include/target`), and projects already
/// list their build directories in `.gitignore`, which argrep honours.
pub use arcommon::ignore::DEFAULT_IGNORED_DIRS as DEFAULT_IGNORES;

/// Escapes control characters (C0 except tab, DEL, and C1) so file
/// content can be printed to a terminal without the terminal executing
/// them. Shared with arfind/ardisk via the `arcommon` crate; re-exported
/// here so existing `argrep::sanitize_for_display` users keep working.
/// Applied when content is packaged for display, never before matching:
/// the regex always sees the original text.
pub use arcommon::sanitize_for_display;

/// Path ready to print to a terminal (control characters escaped). Only
/// for human-facing output; see `arcommon::display_path`.
pub use arcommon::display_path;

/// A line after --replace, ready for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replaced {
    /// The line with every match replaced, sanitized for the terminal.
    pub text: String,
    /// Byte ranges of `text` that came from the replacement (for
    /// highlighting). Empty replacements leave no range.
    pub spans: Vec<(usize, usize)>,
}

/// Replaces every non-overlapping match of `regex` in `line` with
/// `replacement` (expanded per match: `$0`, `$1`, `${name}`, `$$`), the
/// same way ripgrep's --replace and `Regex::replace_all` do. The original
/// text between matches and the inserted text are sanitized separately,
/// so the highlight ranges stay exact.
pub fn replace_matches(regex: &Regex, line: &str, replacement: &str) -> Replaced {
    let mut text = String::with_capacity(line.len());
    let mut spans = Vec::new();
    let mut last = 0;
    let mut expanded = String::new();
    for caps in regex.captures_iter(line) {
        let m = caps.get(0).expect("group 0 always participates");
        text.push_str(&sanitize_for_display(&line[last..m.start()]));
        expanded.clear();
        caps.expand(replacement, &mut expanded);
        let start = text.len();
        text.push_str(&sanitize_for_display(&expanded));
        if text.len() > start {
            spans.push((start, text.len()));
        }
        last = m.end();
    }
    text.push_str(&sanitize_for_display(&line[last..]));
    Replaced { text, spans }
}

/// With -o and --replace: the expansion of each match on its own.
pub fn replaced_matches(regex: &Regex, line: &str, replacement: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut expanded = String::new();
    for caps in regex.captures_iter(line) {
        expanded.clear();
        caps.expand(replacement, &mut expanded);
        out.push(sanitize_for_display(&expanded).into_owned());
    }
    out
}

/// Checks that every group a replacement refers to exists in `regex`.
///
/// The regex crate silently expands an unknown group to nothing, which
/// turns two everyday mistakes into quietly wrong output: a literal dollar
/// amount (`cost $5`, with no fifth group) and a group number followed by
/// text (`$1a` is read as a group *named* `1a`). Both are reported here,
/// with the fix (`$$5`, `${1}a`).
///
/// Syntax, as in the regex crate: `$$` is a literal `$`; `${name}` and
/// `$name` refer to a group, where `name` is the longest run of
/// `[A-Za-z0-9_]`; a `$` followed by anything else is a literal `$`.
pub fn check_replacement(regex: &Regex, replacement: &str) -> Result<(), String> {
    let groups = regex.captures_len(); // including group 0
    let names: Vec<&str> = regex.capture_names().flatten().collect();
    let bytes = replacement.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        if bytes.get(i + 1) == Some(&b'$') {
            i += 2;
            continue;
        }
        let (name, braced, next) = if bytes.get(i + 1) == Some(&b'{') {
            match replacement[i + 2..].find('}') {
                Some(end) => (&replacement[i + 2..i + 2 + end], true, i + 3 + end),
                None => {
                    i += 1;
                    continue;
                }
            }
        } else {
            let len = replacement[i + 1..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            (&replacement[i + 1..i + 1 + len], false, i + 1 + len)
        };
        if name.is_empty() {
            i = next.max(i + 1);
            continue;
        }
        let known = match name.parse::<usize>() {
            Ok(n) => n < groups,
            Err(_) => names.contains(&name),
        };
        if !known {
            let have = match groups - 1 {
                0 => "the pattern has no capture groups".to_string(),
                1 => "the pattern has 1 capture group".to_string(),
                n => format!("the pattern has {n} capture groups"),
            };
            let mut hint = String::new();
            let digits = name.bytes().take_while(u8::is_ascii_digit).count();
            if !braced && digits > 0 && digits < name.len() {
                hint = format!(
                    "; to put text right after a group write ${{{}}}{}",
                    &name[..digits],
                    &name[digits..]
                );
            }
            return Err(format!(
                "replacement refers to group '{name}', but {have}{hint}; \
                 write $$ for a literal $"
            ));
        }
        i = next;
    }
    Ok(())
}

/// Returns true if `path`'s extension marks it as gzip-compressed, the
/// only format -z/--search-compressed currently decompresses: `.gz` or
/// `.tgz` (matching on the extension is a filename heuristic, not
/// content sniffing, same as ripgrep's own -z).
///
/// `.tar.gz`/`.tgz` match this too, and that's deliberate, not an
/// oversight: this function only identifies a gzip *stream*, and a tar
/// archive happens to be one once compressed — there's no reliable way
/// to tell "a tar archive that was gzipped" from "some other gzipped
/// content" from the extension alone without hardcoding archive-format
/// knowledge this function otherwise has no business knowing. What that
/// means in practice: `-z` decompresses the gzip layer, but does not
/// unpack tar members — the search runs over the raw tar byte stream
/// (headers, padding, and all), not over the individual files a tar tool
/// would extract. That's a real, honest limitation, not a bug: full
/// archive support (iterating tar members as separate searchable files)
/// is a different, larger feature this project isn't taking on here.
///
/// xz (.xz), bzip2 (.bz2), and zstd (.zst) are intentionally not
/// supported yet: unlike gzip, decompressing them well typically means
/// depending on a crate that links a system C library (liblzma, libbz2,
/// libzstd), which this project doesn't want to take on sight-unseen.
/// Gzip covers the motivating case (rotated logs, which overwhelmingly
/// use gzip by default via `logrotate`) without that risk. Extending
/// this function — and the two call sites in grep_file that use it — is
/// the natural next step if one of those formats turns out to matter in
/// practice.
pub fn is_gzip_target(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("gz") | Some("tgz")
    )
}

/// The two bytes every gzip member starts with.
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Decompresses every member of a gzip file, one after another, as
/// `gzip -d` does. A file can hold several members: `gzip -c b >> a.gz`
/// appends one, and log rotation and parallel compressors write them.
///
/// After each member (its CRC and size checked) the next one is decoded
/// only if the next bytes start a gzip header. Anything else after the
/// last member, such as the zero padding some tools write to fill a
/// block, ends the stream without an error, again as `gzip -d` does. A
/// member that starts with a gzip header but is damaged is an error.
struct GzMembers<R: BufRead> {
    /// The member being decoded. Its input is the bytes already read to
    /// recognize its header, then the rest of the file.
    member: Option<GzDecoder<Chain<Cursor<Vec<u8>>, R>>>,
}

impl<R: BufRead> GzMembers<R> {
    fn new(input: R) -> Self {
        GzMembers {
            member: Some(GzDecoder::new(Cursor::new(Vec::new()).chain(input))),
        }
    }
}

impl<R: BufRead> Read for GzMembers<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while let Some(member) = &mut self.member {
            let n = member.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            // The member is complete. The decoder has read exactly its
            // bytes, so the input is now at whatever follows it.
            let (_, mut rest) = self
                .member
                .take()
                .expect("just used")
                .into_inner()
                .into_inner();
            let next = read_up_to(&mut rest, GZIP_MAGIC.len())?;
            if next == GZIP_MAGIC {
                self.member = Some(GzDecoder::new(Cursor::new(next).chain(rest)));
            }
        }
        Ok(0)
    }
}

/// Reads and consumes up to `n` bytes: fewer only at the end of `input`.
fn read_up_to(input: &mut impl BufRead, n: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(n);
    while bytes.len() < n {
        let available = input.fill_buf()?;
        if available.is_empty() {
            break;
        }
        let take = available.len().min(n - bytes.len());
        bytes.extend_from_slice(&available[..take]);
        input.consume(take);
    }
    Ok(bytes)
}

/// Task sent to workers representing a directory or file to scan
pub struct Task {
    pub path: PathBuf,
    /// Accumulated .gitignore/.ignore matchers from the root down to this
    /// directory's parent, in order (deepest = highest priority, mirroring
    /// git's own precedence for nested ignore files).
    pub ignore_stack: IgnoreStack,
}

/// A unit of work for the walk's workers.
enum Work {
    /// A directory to list and search, or a file named as a PATH.
    Dir(Task),
    /// Files of one directory to search, split off a large directory (see
    /// `FILES_PER_TASK`).
    Files(Vec<PathBuf>),
}

/// The most files of one directory a single task searches. A directory
/// with more (a log folder, build output, a cache) is split into tasks of
/// this many, so all workers search it rather than only the one that
/// listed it.
const FILES_PER_TASK: usize = 128;

/// Shared runtime configuration
pub struct SearchConfig {
    /// The raw pattern as given on the command line (regex, unless -F
    /// was used, in which case it was escaped before being compiled into
    /// `regex` — kept here only for display purposes, not for matching).
    pub query: String,
    /// Compiled matcher used for every line. Case-insensitivity (-i) and
    /// fixed-string mode (-F) are both baked in at construction time via
    /// `build_matcher`, rather than handled ad hoc at match time.
    ///
    /// Its pattern text (`as_str()`) must describe it completely, with
    /// every flag inline (`(?i)`, not `RegexBuilder::case_insensitive`):
    /// the block search ([`LinePrefilter`]) recompiles that text, and a
    /// flag set only on a builder would be lost there, so matching lines
    /// could be skipped. `build_matcher`/`build_matcher_multi` guarantee
    /// this.
    pub regex: Regex,
    pub ignore_case: bool,
    pub line_number: bool,
    pub ignore_dirs: HashSet<String>,
    /// --exclude-dir (alias --ignore) entries that contain glob
    /// metacharacters (*, ?, [), compiled via glob::Pattern. Plain literal
    /// names (the common case — "node_modules", "target", etc.) stay in
    /// the faster `ignore_dirs` HashSet above instead; only entries that
    /// actually need glob matching (e.g. "build*") end up here. Both are
    /// checked — a directory is skipped if it matches *either*.
    pub ignore_dir_patterns: Vec<Pattern>,
    pub debug: bool,
    /// -v: print lines that do NOT match
    pub invert: bool,
    /// -l: print only filenames, not matching lines
    pub files_with_matches: bool,
    /// -L: print only filenames of files that contain NO match — the
    /// opposite of -l. Mutually exclusive with -l and -c at the CLI
    /// level (see Args in main.rs for why). A file is reported only if
    /// it was opened successfully, read all the way to EOF, and never
    /// produced a single matching line; see grep_file's handling for the
    /// exact bookkeeping.
    pub files_without_match: bool,
    /// -c: print count of matching lines per file
    pub count_per_file: bool,
    /// --include: only search files matching this glob pattern
    pub include_pattern: Option<Pattern>,
    /// --exclude: skip files matching any of these glob patterns. Checked
    /// *before* --include, and wins if both match the same file — a
    /// deliberate simplification of GNU grep's own order-dependent
    /// "last matching flag wins" precedence (see the README for why).
    pub exclude_patterns: Vec<Pattern>,
    /// --type: only search files matching at least one glob from the
    /// selected type(s)' expansion (e.g. "rust" -> "*.rs"). Empty means no
    /// type filter is in effect. ANDed with `include_pattern` when both
    /// are set — a file must satisfy every positive filter that's active,
    /// same relationship ripgrep's -g/--glob and -t/--type have.
    pub type_patterns: Vec<Pattern>,
    /// --type-not: skip files matching any glob from the selected type(s)'
    /// expansion. Checked alongside `exclude_patterns` (same "any negative
    /// filter excludes, and wins over the positive filters" precedence).
    pub type_not_patterns: Vec<Pattern>,
    /// -B: number of leading context lines before a match
    pub before_context: usize,
    /// -A: number of trailing context lines after a match
    pub after_context: usize,
    /// Do not respect .gitignore / .ignore files (search everything)
    pub respect_gitignore: bool,
    /// --hidden: search hidden files and directories (dotfiles) that are
    /// skipped by default. Independent of `respect_gitignore` — this is a
    /// separate filtering layer, same as ripgrep: "hidden" (dot-prefixed
    /// name) and "ignored" (matched by a .gitignore/.ignore pattern) are
    /// different concepts, and a file can be one, the other, both, or
    /// neither. Only affects entries *discovered* while walking a
    /// directory; a hidden path given directly on the command line as the
    /// search root is always searched regardless of this flag, since it
    /// never goes through the per-entry hidden check in scan_and_grep.
    pub hidden: bool,
    /// --files: list files that would be searched, without ever opening
    /// or reading them. Every filter still runs exactly as it would for a
    /// real search (hidden, gitignore, --include/--exclude, --type/
    /// --type-not, --exclude-dir) — only the actual content read is
    /// skipped, at the two call sites in scan_and_grep that would
    /// otherwise call grep_file. `total_files`/`files_discovered`/
    /// `files_skipped` are still tracked (a file is still "searched" in
    /// the sense of "listed"); `bytes_read`/`matched_lines` stay at zero,
    /// since nothing is ever opened. See main.rs's Args::files doc
    /// comment for the CLI-level rules (QUERY becomes optional, a lone
    /// positional is treated as PATH).
    pub files_only: bool,
    /// -z/--search-compressed: decompress gzip-compressed files (by
    /// extension: `.gz`) on the fly before searching their content.
    /// Currently the only supported compression format — see
    /// `is_gzip_target`'s doc comment for why xz/bz2/zst aren't included
    /// yet. Has no effect combined with `--files`, since content is never
    /// read in that mode either way; not rejected as a conflict, same as
    /// -i/-F/-w/-x under --files, since there's nothing contradictory
    /// about it, just nothing for it to do.
    pub search_compressed: bool,
    /// -q: suppress all output; only the exit code matters. Search stops
    /// as soon as one match is found (see grep_file/scan_and_grep/the
    /// worker loop in parallel_grep for the early-exit checkpoints).
    pub quiet: bool,
    /// -o: print only the matched text, one occurrence per output line,
    /// instead of the whole matching line. Mutually exclusive with -v at
    /// the CLI level, and forces before_context/after_context to 0 (with
    /// a warning) if either was requested — same as GNU grep's own
    /// documented behavior for -o combined with -v or context.
    pub only_matching: bool,
    /// -m: stop searching a file after this many matching lines (after
    /// -v inversion, if -v is also set — same as grep, which counts
    /// *selected* lines, not raw regex matches). With -o, a line with
    /// multiple occurrences still only counts once toward this limit,
    /// but every occurrence on that (already-counted) line is still
    /// printed. With -A/-B/-C, any pending trailing context is still
    /// flushed before the file search actually stops, also matching
    /// grep's documented behavior. None means unlimited (the previous,
    /// only behavior before this field existed).
    pub max_count: Option<usize>,
    /// -r/--replace: in the output, replace every match on a matching line
    /// with this template (`$0`, `$1`, `${name}`, `$$` for a literal `$`,
    /// as in ripgrep). Only what is printed changes; files are never
    /// written. Validated by [`check_replacement`] before a search starts.
    pub replace: Option<String>,
    /// --max-line-size: lines longer than this many bytes are skipped
    /// (never buffered whole) with a warning, and the file is treated as
    /// incompletely searched (counts as an I/O error, so -L won't list it
    /// and the exit code reflects it). 0 = unlimited. Bounds per-thread
    /// memory for newline-free files (minified blobs, binary-ish data).
    pub max_line_bytes: usize,
    /// --max-decompressed-size: under -z, stop reading a file after this
    /// many decompressed bytes (gzip-bomb protection), with a warning and
    /// the same incomplete-search treatment as above. 0 = unlimited. Has
    /// no effect on uncompressed files.
    pub max_decompressed_bytes: u64,
    /// --max-filesize: files larger than this many bytes (as stat reports
    /// them; under -z the compressed size on disk) are skipped without
    /// being opened. 0 = unlimited. Not applied with --files, which never
    /// reads content. A file of exactly this size is still searched.
    pub max_filesize: u64,
    /// The block search behind grep_file's fast path, built from `regex`
    /// on first use and shared by every worker. See [`LinePrefilter`].
    pub line_prefilter: LinePrefilter,
    /// --json: results are printed as JSON events. Line content is passed
    /// on raw instead of terminal-escaped (the JSON encoder escapes it).
    /// As in text output, each file's results arrive as one contiguous
    /// block (see `ResultSink`), so a file's begin/match/end events never
    /// interleave with another file's.
    pub json: bool,
}

/// Shared statistics counters
#[derive(Clone)]
pub struct SearchStats {
    /// Files that were actually opened and read (or at least attempted —
    /// this includes files that turned out binary, or hit a read error
    /// partway through; it does not include files filtered out before
    /// ever being opened, see `files_skipped`). Displayed as "Files
    /// searched" by --stats.
    pub total_files: Arc<AtomicUsize>,
    /// Directories visited during traversal (displayed as "Directories").
    pub total_dirs: Arc<AtomicUsize>,
    /// Matching lines found (displayed as "Matches").
    pub matched_lines: Arc<AtomicUsize>,
    /// Files or directories that could not be read (permission denied, I/O
    /// error mid-read, etc). Search continues past these — they don't stop
    /// the scan — but a nonzero count here means the result set is
    /// incomplete, and callers (main.rs) use it to set a nonzero exit code.
    /// Silently succeeding when some files were unreadable would be
    /// misleading for a grep-like tool, especially in automation.
    pub io_errors: Arc<AtomicUsize>,
    /// Every file-type directory entry encountered while walking the tree,
    /// counted *before* any filtering (hidden, gitignore, --exclude-dir
    /// doesn't apply here since that's directories, --include/--exclude/
    /// --type/--type-not). An explicitly-named single-file root path also
    /// counts as one discovered file. `files_discovered` is always equal
    /// to `total_files` (searched) + `files_skipped` — nothing else
    /// removes a file from consideration. Displayed as "Files discovered".
    pub files_discovered: Arc<AtomicUsize>,
    /// Files filtered out by name/path rules — hidden, gitignore/
    /// .ignore, --exclude, --include, --type, --type-not — before ever
    /// being opened. Also counts special files (FIFOs, sockets, device
    /// nodes) found while walking, which are never opened either. Deliberately does *not* include binary files (they
    /// were opened, just not fully read) or files that failed to open
    /// (that's `io_errors`, a different failure category from "skipped by
    /// our own filtering rules"). Displayed as "Files skipped".
    pub files_skipped: Arc<AtomicUsize>,
    /// The part of `files_skipped` that was over --max-filesize.
    pub files_too_large: Arc<AtomicUsize>,
    /// Total bytes read from file contents during scanning. Counted
    /// entirely via each read_until call in grep_file's main loop — the
    /// binary-sniff's own initial read is deliberately NOT counted
    /// separately, since those same bytes are replayed through the main
    /// loop via a Cursor and would otherwise be counted twice (a real bug
    /// caught in review; see the comment at the sniff site in grep_file).
    /// Approximated for stdin as line length + 1 per line, since
    /// BufRead::lines() strips the newline it actually consumed.
    /// Displayed as "Bytes read" — mainly useful for benchmarking
    /// throughput.
    pub bytes_read: Arc<AtomicUsize>,
}

impl SearchStats {
    pub fn new() -> Self {
        Self {
            total_files: Arc::new(AtomicUsize::new(0)),
            total_dirs: Arc::new(AtomicUsize::new(0)),
            matched_lines: Arc::new(AtomicUsize::new(0)),
            io_errors: Arc::new(AtomicUsize::new(0)),
            files_discovered: Arc::new(AtomicUsize::new(0)),
            files_skipped: Arc::new(AtomicUsize::new(0)),
            files_too_large: Arc::new(AtomicUsize::new(0)),
            bytes_read: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Default for SearchStats {
    fn default() -> Self {
        Self::new()
    }
}

/// Result payload containing a single text match
pub struct MatchResult {
    /// Shared by all results of a file: made once per file, not per line.
    pub file_path: Arc<Path>,
    pub line_num: usize,
    pub line_content: String,
    /// Set when --count is active: total matching lines in this file
    pub count: Option<usize>,
    /// True if this result is a context line around a match (not the match itself)
    pub is_context: bool,
    /// True if this result is a group separator ("--") between non-adjacent matches
    pub is_separator: bool,
    /// With --replace: byte ranges of `line_content` that hold replacement
    /// text, for highlighting. `None` means "highlight the regex matches",
    /// the normal case.
    pub highlights: Option<Vec<(usize, usize)>>,
}

/// Options controlling how `build_matcher` compiles the CLI query into a
/// matcher.
///
/// Grouped into a named-field struct rather than a growing list of bool
/// parameters, since positional bools stop being readable past two or
/// three (`build_matcher(q, true, false, true, false)` — which is which?),
/// and this is very likely to grow further (case folding modes, PCRE-style
/// extensions, etc.). This is *not* the full `SearchMatcher` /
/// `RegexMatcher` trait hierarchy discussed in review — that's more
/// machinery than four flags on one regex-backed matcher currently
/// justifies. Revisit if a genuinely different matcher backend (e.g. a
/// non-regex fast path) shows up.
#[derive(Debug, Clone, Copy, Default)]
pub struct MatchOptions {
    /// -F: escape regex metacharacters before compiling, so `query` is
    /// matched literally.
    pub fixed_strings: bool,
    /// -i: case-insensitive matching.
    pub ignore_case: bool,
    /// -w: require the match to be a whole word (not a substring of a
    /// larger word).
    pub whole_word: bool,
    /// -x: require the match to span the entire line.
    pub whole_line: bool,
}

/// Builds the compiled matcher used for every line, from the raw CLI
/// pattern and flags.
///
/// - `fixed_strings` (-F): the pattern is escaped via `regex::escape`
///   before compilation, so any regex metacharacters in it (`.`, `*`,
///   `(`, etc.) are matched literally instead of being interpreted —
///   grep's `-F` semantics. Without it, `query` is compiled as a regex
///   directly.
/// - `ignore_case` (-i): passed to the regex engine's own case-insensitive
///   mode rather than lowercasing each line at match time, which is both
///   simpler and avoids a per-line allocation.
/// - `whole_word` (-w): wraps the pattern in `\b(?:...)\b`, the same
///   approach ripgrep uses. Applied *after* -F escaping, so a literal
///   query is word-wrapped as a whole rather than its escaped form being
///   reinterpreted.
/// - `whole_line` (-x): wraps the (possibly already word-wrapped) pattern
///   in `^(?:...)$`. Note this only does what you'd expect because
///   `grep_file`'s read loop strips the trailing line terminator before
///   matching — the regex crate's `$` (without multi-line mode) means
///   true end-of-haystack, not "before a trailing \n" like Perl/Python,
///   so matching against an un-stripped line would silently make -x
///   never match in the file-search path while still working over stdin
///   (where `BufRead::lines()` already strips it). If that stripping is
///   ever removed, -x needs to be revisited alongside it.
///
/// Returns a human-readable error (not a panic) on invalid regex syntax,
/// so callers can report it as a normal CLI usage error.
pub fn build_matcher(query: &str, opts: MatchOptions) -> Result<Regex, String> {
    let mut pattern = if opts.fixed_strings {
        regex::escape(query)
    } else {
        query.to_string()
    };

    if opts.whole_word {
        pattern = format!(r"\b(?:{})\b", pattern);
    }
    if opts.whole_line {
        pattern = format!(r"^(?:{})$", pattern);
    }

    // -i goes into the pattern itself, not the builder, so the pattern
    // text alone describes the matcher: the block search (LinePrefilter)
    // recompiles it in multi-line mode and must match the same things.
    if opts.ignore_case {
        pattern = format!("(?i){pattern}");
    }
    RegexBuilder::new(&pattern)
        .build()
        .map_err(|err| format!("Invalid pattern '{}': {}", query, err))
}

/// One pattern read from a `-f/--file` pattern file, with where it came
/// from (for error messages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePattern {
    pub pattern: String,
    /// 1-based line number in the file.
    pub line: usize,
}

/// Parses the contents of a `-f/--file` pattern file: one pattern per
/// line. `\n` and `\r\n` line endings both work (a trailing `\r` is never
/// part of a pattern). Empty and whitespace-only lines are skipped.
///
/// Skipping blank lines deliberately differs from GNU grep and ripgrep,
/// where an empty line is an empty pattern that matches *every* line: a
/// stray blank line at the end of a "forbidden strings" list would turn a
/// CI check into "everything is forbidden". Use `-e` to search for
/// whitespace. Lines are otherwise taken verbatim, leading and trailing
/// spaces included; `#` has no special meaning.
pub fn parse_pattern_file(contents: &str) -> Vec<FilePattern> {
    contents
        .split('\n')
        .enumerate()
        .filter_map(|(i, line)| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            (!line.trim().is_empty()).then(|| FilePattern {
                pattern: line.to_string(),
                line: i + 1,
            })
        })
        .collect()
}

/// Builds a single combined regex from multiple patterns (-e/--regexp)
/// — a line matches if it matches ANY of them, same semantics as grep/
/// ripgrep's multiple -e (patterns are combined via alternation, not
/// ANDed together). Each pattern is escaped individually (if
/// fixed_strings) and wrapped in its own non-capturing group before
/// being joined with `|`, so a stray anchor or quantifier in one
/// pattern can't spill into another. -w/-x wrap the WHOLE joined
/// alternation once, not each pattern separately: `\b(?:(?:p1)|(?:p2))\b`
/// requires a word boundary at the edges of whichever alternative
/// actually matched, which is the same semantics GNU grep's own -w
/// gives when combined with multiple -e.
///
/// Deliberately a separate function from build_matcher (rather than
/// build_matcher delegating to this one for the single-pattern case) so
/// the plain single-QUERY code path — and every existing test written
/// against build_matcher's exact behavior — is completely untouched by
/// this function's addition.
pub fn build_matcher_multi(patterns: &[String], opts: MatchOptions) -> Result<Regex, String> {
    if patterns.is_empty() {
        // Unreachable via the CLI in practice (QUERY is required unless
        // --files or -e is given, and -e "being given" implies at least
        // one pattern was collected into this slice) — but an explicit
        // error beats an empty-alternation regex silently compiling into
        // something that matches nothing.
        return Err("at least one pattern is required".to_string());
    }

    let joined = patterns
        .iter()
        .map(|p| {
            let escaped = if opts.fixed_strings {
                regex::escape(p)
            } else {
                p.clone()
            };
            format!("(?:{escaped})")
        })
        .collect::<Vec<_>>()
        .join("|");

    let mut pattern = joined;
    if opts.whole_word {
        pattern = format!(r"\b(?:{})\b", pattern);
    }
    if opts.whole_line {
        pattern = format!(r"^(?:{})$", pattern);
    }

    // Inline, as in build_matcher.
    if opts.ignore_case {
        pattern = format!("(?i){pattern}");
    }
    RegexBuilder::new(&pattern)
        .build()
        .map_err(|err| format!("Invalid pattern(s) '{}': {}", patterns.join("', '"), err))
}

/// Runs a parallel grep across all text files under `root`,
/// calling `on_match` for every matched line.
/// Searches every root in `roots` (directories, or files named directly)
/// with one shared pool of `workers` threads, calling `on_match` for each
/// result as it is found.
pub fn parallel_grep(
    roots: impl IntoIterator<Item = PathBuf>,
    workers: usize,
    config: Arc<SearchConfig>,
    stats: SearchStats,
    mut on_match: impl FnMut(MatchResult) + Send + 'static,
) {
    // Results are printed while the walk is still running. The channel is
    // bounded, so workers wait for a printer that has fallen behind (e.g.
    // `| less`) instead of holding every result in memory.
    //
    // Results travel in batches (see ResultSink): one channel operation per
    // batch instead of per line. The bound is in batches, so the channel
    // holds at most RESULT_BUFFER results, as one result per slot did.
    let (output_tx, output_rx) =
        bounded::<Vec<MatchResult>>(walk::RESULT_BUFFER / walk::RESULT_BATCH);
    let printer = thread::spawn(move || {
        for batch in output_rx {
            for item in batch {
                on_match(item);
            }
        }
    });

    // Each root starts with an empty .gitignore stack of its own.
    let root_tasks: Vec<Work> = roots
        .into_iter()
        .map(|path| {
            Work::Dir(Task {
                path,
                ignore_stack: Arc::new(Vec::new()),
            })
        })
        .collect();
    // One named file is the whole search: its results can stream, as
    // there is nothing for them to interleave with (see ResultSink).
    let only_root = root_tasks.len() == 1;
    walk::for_each(root_tasks, workers, |work, queue| {
        if config.quiet && stats.matched_lines.load(Ordering::Relaxed) > 0 {
            // -q already has its answer: drop the rest of the walk.
            queue.stop();
            return;
        }
        match work {
            Work::Dir(task) => scan_and_grep(task, &config, queue, &output_tx, &stats, only_root),
            Work::Files(files) => search_files(files, &config, &output_tx, &stats),
        }
    });

    drop(output_tx);
    printer.join().unwrap();
}

/// Searches one task: a named file, or a directory. A directory's
/// subdirectories are queued as new tasks, and so are its files beyond the
/// first `FILES_PER_TASK`, which are searched here.
/// `only_root`: `task` is the only PATH of the search.
fn scan_and_grep(
    task: Task,
    config: &SearchConfig,
    queue: &Queue<Work>,
    output_tx: &crossbeam_channel::Sender<Vec<MatchResult>>,
    stats: &SearchStats,
    only_root: bool,
) {
    let dir_path = task.path.as_path();

    // Anything other than a directory as the root is an explicitly named
    // file: a regular file, but also a FIFO, /dev/stdin, a device node,
    // etc. Those are read exactly as named, same as grep does, because the
    // user asked for that path. (Subdirectory tasks only ever carry real
    // directories, so in practice this is a root-only check.) fs::metadata
    // follows symlinks, like the old is_file() did. A path that can't be
    // stat'ed falls through to read_dir below and is reported as an I/O
    // error there.
    let root_meta = fs::metadata(dir_path).ok().filter(|m| !m.is_dir());
    if let Some(meta) = root_meta {
        // An explicitly-named single-file root always counts as one
        // discovered file, and as searched unless --max-filesize skips it
        // — see files_discovered's field doc for why this must stay in
        // sync with the entries-loop below.
        stats.files_discovered.fetch_add(1, Ordering::Relaxed);
        // --max-filesize applies to a named file too (that is how
        // `xargs argrep` passes files), but only to a regular file: a FIFO
        // or device has no meaningful length. The user named this path, so
        // the skip is always reported, not just under --debug: a silent
        // skip would look like "no match".
        if too_large(&meta, config) {
            stats.files_skipped.fetch_add(1, Ordering::Relaxed);
            stats.files_too_large.fetch_add(1, Ordering::Relaxed);
            eprintln!(
                "{}: {}: {} bytes, over --max-filesize {} bytes; not searched",
                "argrep".err_yellow(),
                display_path(dir_path),
                meta.len(),
                config.max_filesize
            );
            return;
        }
        stats.total_files.fetch_add(1, Ordering::Relaxed);
        if config.files_only {
            emit_file_listing(dir_path, output_tx);
        } else {
            // Streamed when it's the only file, or when it may never end
            // (a FIFO, a device): grouped, nothing of it would be shown
            // until it did.
            let grouped = !only_root && meta.is_file();
            let sink = ResultSink::new(Destination::Batches(output_tx), grouped);
            grep_file_to(dir_path, config, sink, stats);
        }
        return;
    }

    stats.total_dirs.fetch_add(1, Ordering::Relaxed);

    // A directory that can't be listed, and any entry that fails while it
    // is listed, counts as unreadable (see the summary in main).
    let read_error = |err: std::io::Error| {
        stats.io_errors.fetch_add(1, Ordering::Relaxed);
        if config.debug {
            arcommon::fs::print_read_error("argrep", dir_path, &err);
        }
    };
    let entries = match arcommon::fs::read_dir_entries(dir_path, read_error) {
        Ok(entries) => entries,
        Err(err) => {
            read_error(err);
            return;
        }
    };

    // Extend the inherited gitignore stack with this directory's own
    // .gitignore/.ignore, if present. We already have this directory's full
    // listing above, so check presence against that instead of attempting
    // to open files that, for the overwhelming majority of directories,
    // aren't there — avoids both a wasted syscall and (with --debug) a
    // flood of harmless "No such file" noise for every directory searched.
    let ignore_stack: IgnoreStack = if config.respect_gitignore {
        let (stack, errors) =
            arcommon::ignore::stack_for_dir(&task.ignore_stack, dir_path, |name| {
                entries.iter().any(|e| e.file_name() == name)
            });
        if config.debug {
            for err in errors {
                eprintln!("{}", format!("argrep: {}", err).err_red());
            }
        }
        stack
    } else {
        Arc::clone(&task.ignore_stack)
    };

    // The whole listing is sorted out first, and the subdirectories and
    // the files beyond the first FILES_PER_TASK are queued together, before
    // any file is searched: idle workers can start on them right away
    // instead of waiting for this worker to search the files listed before
    // them.
    let mut subdirs = Vec::new();
    let mut files = Vec::new();
    for entry in entries {
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };

        if file_type.is_symlink() {
            continue; // Skip symlinks to prevent reference cycle traps
        }

        let os_file_name = entry.file_name();
        let file_name = os_file_name.to_string_lossy();
        let is_dir = file_type.is_dir();

        // Only directories and regular files are traversed. FIFOs, sockets
        // and device nodes found while walking are skipped: opening a FIFO
        // blocks until a writer appears (one stray `mkfifo` would hang a
        // worker, and so the whole search, forever), and reading a device
        // node is never what a recursive text search means. Same rule as
        // ripgrep. Naming one explicitly as PATH still reads it (see the
        // root check above). Counted as discovered + skipped, so the
        // --stats accounting identity still holds.
        if !is_dir && !file_type.is_file() {
            stats.files_discovered.fetch_add(1, Ordering::Relaxed);
            stats.files_skipped.fetch_add(1, Ordering::Relaxed);
            if config.debug {
                eprintln!(
                    "{}: {}: not a regular file, skipped",
                    "argrep".err_red(),
                    display_path(&entry.path())
                );
            }
            continue;
        }

        // files_discovered counts every file-type entry seen, before any
        // filtering below — see the field doc on SearchStats for the
        // accounting identity this is meant to satisfy.
        if !is_dir {
            stats.files_discovered.fetch_add(1, Ordering::Relaxed);
        }

        if !config.hidden && file_name.starts_with('.') {
            if !is_dir {
                stats.files_skipped.fetch_add(1, Ordering::Relaxed);
            }
            continue; // Skip hidden files/folders by default (--hidden overrides)
        }

        let entry_path = entry.path();

        if config.respect_gitignore && is_ignored(&ignore_stack, &entry_path, is_dir) {
            if !is_dir {
                stats.files_skipped.fetch_add(1, Ordering::Relaxed);
            }
            continue;
        }

        if is_dir {
            if config.ignore_dirs.contains(file_name.as_ref())
                || config
                    .ignore_dir_patterns
                    .iter()
                    .any(|p| p.matches(&file_name))
            {
                continue;
            }
            subdirs.push(Work::Dir(Task {
                path: entry_path,
                ignore_stack: Arc::clone(&ignore_stack),
            }));
        } else {
            // --exclude / --type-not: skip files matching any exclude
            // glob, whether it came from --exclude directly or from
            // --type-not's expanded globs. Checked before --include/
            // --type and wins on overlap — see the field docs on
            // SearchConfig.exclude_patterns/type_not_patterns for why.
            if config
                .exclude_patterns
                .iter()
                .any(|p| p.matches(&file_name))
                || config
                    .type_not_patterns
                    .iter()
                    .any(|p| p.matches(&file_name))
            {
                stats.files_skipped.fetch_add(1, Ordering::Relaxed);
                continue;
            }

            // --include: skip files whose names don't match the pattern
            if let Some(pattern) = &config.include_pattern
                && !pattern.matches(&file_name)
            {
                stats.files_skipped.fetch_add(1, Ordering::Relaxed);
                continue;
            }

            // --type: skip files that don't match any of the selected
            // type(s)' globs. An empty type_patterns list means no --type
            // was given, so nothing is filtered here.
            if !config.type_patterns.is_empty()
                && !config.type_patterns.iter().any(|p| p.matches(&file_name))
            {
                stats.files_skipped.fetch_add(1, Ordering::Relaxed);
                continue;
            }

            files.push(entry_path);
        }
    }

    // This worker searches the first FILES_PER_TASK files; the rest go to
    // the queue in tasks of that many, with the subdirectories, in one step.
    let rest = files.split_off(files.len().min(FILES_PER_TASK));
    let mut work = Vec::with_capacity(rest.len().div_ceil(FILES_PER_TASK) + subdirs.len());
    let mut rest = rest.into_iter();
    loop {
        let chunk: Vec<PathBuf> = rest.by_ref().take(FILES_PER_TASK).collect();
        if chunk.is_empty() {
            break;
        }
        work.push(Work::Files(chunk));
    }
    work.extend(subdirs);
    queue.push_all(work);
    search_files(files, config, output_tx, stats);
}

/// Searches files of one directory that passed the name filters.
fn search_files(
    files: Vec<PathBuf>,
    config: &SearchConfig,
    output_tx: &crossbeam_channel::Sender<Vec<MatchResult>>,
    stats: &SearchStats,
) {
    // Sent when full, and when dropped at the end.
    let mut outbox = Outbox::new(output_tx);
    for path in files {
        if config.quiet && stats.matched_lines.load(Ordering::Relaxed) > 0 {
            // -q already has its answer: the rest would be wasted I/O.
            return;
        }

        // --max-filesize: one stat, only when the flag is set, after the
        // name filters so excluded files cost nothing. Symlinks were
        // skipped while listing, so this is the file itself. If the stat
        // fails, grep_file's open reports the error as usual.
        if config.max_filesize > 0
            && !config.files_only
            && let Ok(meta) = fs::metadata(&path)
            && too_large(&meta, config)
        {
            stats.files_skipped.fetch_add(1, Ordering::Relaxed);
            stats.files_too_large.fetch_add(1, Ordering::Relaxed);
            if config.debug {
                eprintln!(
                    "{}: {}: {} bytes, over --max-filesize, skipped",
                    "argrep".err_red(),
                    display_path(&path),
                    meta.len()
                );
            }
            continue;
        }

        stats.total_files.fetch_add(1, Ordering::Relaxed);
        if config.files_only {
            outbox.add(&mut vec![file_listing(&path)]);
        } else {
            let sink = ResultSink::new(Destination::Outbox(&mut outbox), true);
            grep_file_to(&path, config, sink, stats);
        }
    }
}

/// --max-filesize: whether a regular file is too large to search. Never
/// true with --files (no content is read) or for special files.
fn too_large(meta: &fs::Metadata, config: &SearchConfig) -> bool {
    config.max_filesize > 0
        && !config.files_only
        && meta.is_file()
        && meta.len() > config.max_filesize
}

/// --files: emits a bare-filename result for `file_path` without ever
/// opening it — the content-free counterpart to grep_file, used at both
/// of scan_and_grep's call sites when `config.files_only` is set. Same
/// output shape as -l's own bare-filename MatchResult (line_num 0, no
/// content), which is what lets print_result in main.rs reuse that exact
/// print branch for --files too.
fn emit_file_listing(file_path: &Path, output_tx: &crossbeam_channel::Sender<Vec<MatchResult>>) {
    let _ = output_tx.send(vec![file_listing(file_path)]);
}

/// The result `--files` reports for a file.
fn file_listing(file_path: &Path) -> MatchResult {
    MatchResult {
        file_path: Arc::from(file_path),
        line_num: 0,
        line_content: String::new(),
        count: None,
        is_context: false,
        is_separator: false,
        highlights: None,
    }
}

/// Complete result blocks of several files, sent to the printer together
/// as one message: a worker searching many small files (with -c, -l or
/// --files, one result each) then sends a message per `RESULT_BATCH`
/// results instead of one per file. A message is delivered whole, so the
/// files' blocks stay apart.
struct Outbox {
    tx: crossbeam_channel::Sender<Vec<MatchResult>>,
    blocks: Vec<MatchResult>,
}

impl Outbox {
    fn new(tx: &crossbeam_channel::Sender<Vec<MatchResult>>) -> Self {
        Outbox {
            tx: tx.clone(),
            blocks: Vec::new(),
        }
    }

    /// Adds a file's complete block (at most `RESULT_BATCH` results),
    /// sending what is collected first if the message would grow past that.
    fn add(&mut self, block: &mut Vec<MatchResult>) {
        if self.blocks.len() + block.len() > walk::RESULT_BATCH {
            self.send();
        }
        self.blocks.append(block);
    }

    fn send(&mut self) {
        if !self.blocks.is_empty() {
            send_whole(&self.tx, std::mem::take(&mut self.blocks));
        }
    }
}

impl Drop for Outbox {
    fn drop(&mut self) {
        self.send();
    }
}

/// Keeps a file's results together on the output channel (see
/// `ResultSink`). A block sent as one message is whole anyway: it is sent
/// holding this lock shared, so such sends never wait for each other. A
/// block that takes several messages holds it exclusively, so no other
/// message can come between them. The channel is bounded, so a send can
/// wait for the printer, and others for the lock; the printer never takes
/// it, so it always makes progress.
static FILE_BLOCK_ORDER: RwLock<()> = RwLock::new(());

/// How much of one file's output (roughly, in bytes) a worker collects
/// before it starts sending it while holding `FILE_BLOCK_ORDER`. Bounds the
/// memory each worker holds; the file's results stay together either way.
pub const FILE_BLOCK_BYTES: usize = 1024 * 1024;

/// Where a [`ResultSink`] sends results.
enum Destination<'a> {
    /// One result per message: [`grep_file`]'s public interface.
    Results(&'a crossbeam_channel::Sender<MatchResult>),
    /// Up to `walk::RESULT_BATCH` results per message: the channel of
    /// [`parallel_grep`].
    Batches(&'a crossbeam_channel::Sender<Vec<MatchResult>>),
    /// The same channel, through an [`Outbox`] that a small file's
    /// complete block joins.
    Outbox(&'a mut Outbox),
}

/// Where `grep_file` puts its results.
///
/// When several files are searched in parallel, the results of each file
/// are kept together, so they come out as one block instead of mixed with
/// lines of the files other workers are searching (`-C`, `--json` and
/// plain `file:line` output alike). They are collected until the file is
/// done, then sent: in one message when they fit (a message can't be
/// split), joining other small files' blocks in an [`Outbox`] when there
/// is one; otherwise in several, holding `FILE_BLOCK_ORDER` exclusively.
/// A file with more output than `FILE_BLOCK_BYTES` takes the lock at that
/// point and sends the rest as it is found, keeping memory bounded; other
/// workers' blocks wait for it.
///
/// Otherwise (`grouped` false) results stream: for a single named file,
/// where there is nothing to interleave with, and for a FIFO or device,
/// which may never end.
///
/// Either way results are sent in batches, which costs one channel
/// operation per batch instead of one per line. A streaming batch is sent
/// when it is full, and before every read that may have to wait for input
/// (see [`ResultSink::before_read`]), so a FIFO's matches still show as
/// soon as they are found.
struct ResultSink<'a> {
    to: Destination<'a>,
    grouped: bool,
    /// Results not sent yet: the file's block so far, while it is
    /// collected; otherwise the batch being filled.
    pending: Vec<MatchResult>,
    pending_bytes: usize,
    /// Held once the block has outgrown `FILE_BLOCK_BYTES`, until the file
    /// is done.
    order: Option<RwLockWriteGuard<'static, ()>>,
    /// Whether any result has been sent already, so can't be taken back.
    sent_any: bool,
}

impl<'a> ResultSink<'a> {
    fn new(to: Destination<'a>, grouped: bool) -> Self {
        ResultSink {
            to,
            grouped,
            pending: Vec::new(),
            pending_bytes: 0,
            order: None,
            sent_any: false,
        }
    }

    /// Whether results go out as they are found (rather than collected
    /// until the file is done).
    fn streaming(&self) -> bool {
        !self.grouped || self.order.is_some()
    }

    fn send(&mut self, result: MatchResult) {
        if self.streaming() {
            self.pending.push(result);
            if self.pending.len() >= walk::RESULT_BATCH {
                self.flush();
            }
            return;
        }
        // The line, the path and the rest of the struct.
        self.pending_bytes += result.line_content.len()
            + result.file_path.as_os_str().len()
            + std::mem::size_of::<MatchResult>();
        self.pending.push(result);
        if self.pending_bytes > FILE_BLOCK_BYTES {
            self.order = Some(lock_file_block_order());
            self.flush();
        }
    }

    /// Called before a read that may wait for input (the reader's buffer
    /// is empty): what is streaming must not wait with it.
    fn before_read(&mut self) {
        if self.streaming() && !self.pending.is_empty() {
            self.flush();
        }
    }

    /// Drops the results not sent yet (the file turned out to be binary).
    /// Returns whether some were sent already: those are printed.
    fn discard(&mut self) -> bool {
        self.pending.clear();
        self.pending_bytes = 0;
        self.sent_any
    }

    /// Sends everything pending, in batches.
    fn flush(&mut self) {
        self.pending_bytes = 0;
        if self.pending.is_empty() {
            return;
        }
        self.sent_any = true;
        let tx = match &self.to {
            Destination::Results(tx) => {
                for result in self.pending.drain(..) {
                    let _ = tx.send(result);
                }
                return;
            }
            Destination::Batches(tx) => *tx,
            Destination::Outbox(outbox) => &outbox.tx,
        };
        if self.pending.len() <= walk::RESULT_BATCH {
            let _ = tx.send(std::mem::take(&mut self.pending));
            return;
        }
        let mut rest = std::mem::take(&mut self.pending).into_iter();
        loop {
            let batch: Vec<MatchResult> = rest.by_ref().take(walk::RESULT_BATCH).collect();
            if batch.is_empty() {
                break;
            }
            let _ = tx.send(batch);
        }
    }
}

/// For a block of several messages: nothing else is sent meanwhile.
fn lock_file_block_order() -> RwLockWriteGuard<'static, ()> {
    FILE_BLOCK_ORDER.write().unwrap_or_else(|e| e.into_inner())
}

/// Sends a block that is one message, which can't be split: it only has to
/// stay out from between the messages of a block holding the lock.
fn send_whole(tx: &crossbeam_channel::Sender<Vec<MatchResult>>, block: Vec<MatchResult>) {
    let _shared = FILE_BLOCK_ORDER.read().unwrap_or_else(|e| e.into_inner());
    let _ = tx.send(block);
}

impl Drop for ResultSink<'_> {
    fn drop(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        if self.streaming() {
            self.flush();
            return;
        }
        // The file's complete block. One that fits in one message needs no
        // lock: a message is delivered whole, so nothing can come between
        // its results. Only a block of several messages takes the lock, to
        // keep other workers' messages out from between them.
        if self.pending.len() <= walk::RESULT_BATCH {
            match &mut self.to {
                Destination::Outbox(outbox) => {
                    outbox.add(&mut self.pending);
                    return;
                }
                Destination::Batches(tx) => {
                    send_whole(tx, std::mem::take(&mut self.pending));
                    return;
                }
                Destination::Results(_) => {}
            }
        }
        let _order = lock_file_block_order();
        self.flush();
    }
}

/// How much of a file is searched in one block on the fast path. Larger
/// blocks mean fewer regex calls; this is also the reader's buffer size.
const BLOCK_SIZE: usize = 256 * 1024;

/// The fast path of [`grep_file`]: instead of running the regex once per
/// line, run it once over a whole block of complete lines and skip every
/// line before the first hit, only counting newlines for line numbers.
/// Lines at and after a hit go through the normal per-line code, so every
/// output mode keeps its exact behavior; the block search only decides
/// which lines can be skipped.
///
/// For that to be safe, a line that matches on its own must also produce a
/// hit when searched as part of a block (false hits are harmless: that
/// line is just checked the normal way). The block regex is the line regex
/// recompiled in multi-line mode, so `^` and `$` match at every line inside
/// the block, and `\b` sees the same non-word character at a line edge
/// either way. The remaining differences are handled by not skipping:
///
/// - patterns with `\A`, `\z` or an inline flag group that turns
///   multi-line mode off (`(?-m)`) never use the fast path;
/// - skipping stops before a line with invalid UTF-8 (lines are decoded
///   lossily, so invalid bytes become U+FFFD, which `.` matches);
/// - with `$` in the pattern, skipping stops before a line with `\r`
///   (lines are matched without their `\r\n`, the block still has it).
#[derive(Debug, Default)]
pub struct LinePrefilter {
    block_regex: OnceLock<Option<regex::bytes::Regex>>,
}

impl LinePrefilter {
    /// The block regex for `line_regex`, or `None` if its pattern can't be
    /// searched block-wise safely. Built once, on first use.
    fn get(&self, line_regex: &Regex) -> Option<&regex::bytes::Regex> {
        self.block_regex
            .get_or_init(|| {
                let pattern = line_regex.as_str();
                if !block_search_is_safe(pattern) {
                    return None;
                }
                regex::bytes::RegexBuilder::new(pattern)
                    .multi_line(true)
                    .build()
                    .ok()
            })
            .as_ref()
    }
}

/// Whether a line pattern means the same inside a multi-line block: no
/// absolute text anchors, and no inline flag group that turns multi-line
/// mode off. Conservative: anything that looks like one counts.
fn block_search_is_safe(pattern: &str) -> bool {
    if pattern.contains(r"\A") || pattern.contains(r"\z") {
        return false;
    }
    // Inline flag groups: `(?flags)` or `(?flags:...)`; unsafe if an `m`
    // follows a `-` within the flags.
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while let Some(off) = pattern[i..].find("(?") {
        let start = i + off + 2;
        let flags_end = bytes[start..]
            .iter()
            .position(|b| !(b.is_ascii_alphabetic() || *b == b'-'))
            .map_or(bytes.len(), |p| start + p);
        let flags = &pattern[start..flags_end];
        if let Some(dash) = flags.find('-')
            && flags[dash..].contains('m')
        {
            return false;
        }
        i = start;
    }
    true
}

/// One fast-path step: how many bytes at the front of `buf` are whole lines
/// that cannot match, and how many lines that is. `(0, 0)` means "nothing
/// to skip here, read the next line the normal way".
///
/// The work is proportional to what is skipped: when hits are dense, each
/// step finds the next hit right away and costs little, instead of
/// re-examining the whole buffer for every matching line.
fn skippable_prefix(
    buf: &[u8],
    block_regex: &regex::bytes::Regex,
    pattern_has_dollar: bool,
) -> (usize, usize) {
    // Whole lines only.
    let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
        return (0, 0);
    };
    let lines = &buf[..=last_nl];
    // Skip up to the start of the line where the earliest match ends, or
    // the whole block if there is none. A line that matches on its own
    // holds a match ending inside it, so the earliest end in the block is
    // at or before that line: it is never skipped.
    //
    // `shortest_match` stops at that earliest end. `find` would have to
    // locate the end of the leftmost match, and a pattern such as
    // `a[^z]*b` can run across newlines (`[^z]` matches `\n`), so every
    // step could scan the rest of the block: quadratic, minutes instead of
    // a fraction of a second. On valid UTF-8 the bytes regex matches
    // exactly like the str one; invalid bytes are dealt with below.
    let mut skip = match block_regex.shortest_match(lines) {
        None => lines.len(),
        Some(end) => line_start(lines, end),
    };
    if skip == 0 {
        return (0, 0);
    }
    // Lines are decoded lossily, so an invalid byte becomes U+FFFD, which
    // e.g. `.` matches but the bytes regex does not: stop before the line
    // with the first invalid byte.
    if let Err(e) = std::str::from_utf8(&lines[..skip]) {
        skip = line_start(lines, e.valid_up_to());
    }
    // Lines are matched without their `\r\n`, so `$` behaves differently
    // on a CRLF line in the block: stop before the first `\r`.
    if pattern_has_dollar && let Some(cr) = lines[..skip].iter().position(|&b| b == b'\r') {
        skip = line_start(lines, cr);
    }
    (skip, count_newlines(&lines[..skip]))
}

/// Updates the before-context after the fast path skipped `skipped`
/// (whole lines, valid UTF-8; the last one is line `last_line_num`) as if
/// each line had been read: `before` keeps the last `keep` lines, each
/// without its line ending and made safe for display (except for JSON,
/// which escapes text itself).
fn keep_before_context(
    before: &mut VecDeque<(usize, String)>,
    keep: usize,
    skipped: &[u8],
    last_line_num: usize,
    json: bool,
) {
    // Start offsets of the last `keep` lines, last first.
    let body = skipped.strip_suffix(b"\n").unwrap_or(skipped);
    let mut starts = Vec::with_capacity(keep);
    let mut end = body.len();
    while starts.len() < keep {
        let start = memchr::memrchr(b'\n', &body[..end]).map_or(0, |i| i + 1);
        starts.push(start);
        if start == 0 {
            break;
        }
        end = start - 1;
    }
    let lines = starts.len();
    if lines >= keep {
        before.clear();
    }
    for (i, &start) in starts.iter().rev().enumerate() {
        let end = memchr::memchr(b'\n', &body[start..]).map_or(body.len(), |i| start + i);
        let raw = String::from_utf8_lossy(&body[start..end]);
        let line = raw.strip_suffix('\r').unwrap_or(&raw);
        let shown = if json {
            line.to_string()
        } else {
            sanitize_for_display(line).into_owned()
        };
        if before.len() == keep {
            before.pop_front();
        }
        before.push_back((last_line_num + 1 + i - lines, shown));
    }
}

/// Counts `\n` bytes. Summed per 255-byte chunk into a `u8`, which cannot
/// overflow and which the compiler turns into SIMD code: about 4× the speed
/// of a plain `filter().count()` (5.8 vs 1.5 GB/s), and this runs over
/// every skipped block to keep line numbers right.
fn count_newlines(bytes: &[u8]) -> usize {
    bytes
        .chunks(255)
        .map(|chunk| {
            chunk
                .iter()
                .fold(0u8, |n, &b| n.wrapping_add(u8::from(b == b'\n'))) as usize
        })
        .sum()
}

/// The offset where the line containing byte `pos` starts.
fn line_start(text: &[u8], pos: usize) -> usize {
    text[..pos]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1)
}

pub fn grep_file(
    file_path: &Path,
    config: &SearchConfig,
    output_tx: &crossbeam_channel::Sender<MatchResult>,
    stats: &SearchStats,
) {
    let sink = ResultSink::new(Destination::Results(output_tx), true);
    grep_file_to(file_path, config, sink, stats);
}

/// [`grep_file`], with the results going to `sink`.
fn grep_file_to(
    file_path: &Path,
    config: &SearchConfig,
    mut sink: ResultSink,
    stats: &SearchStats,
) {
    let file = match File::open(file_path) {
        Ok(f) => f,
        Err(err) => {
            stats.io_errors.fetch_add(1, Ordering::Relaxed);
            if config.debug {
                eprintln!(
                    "{}: {}: {}",
                    "argrep".err_red(),
                    display_path(file_path),
                    err
                );
            }
            return;
        }
    };

    // -z/--search-compressed: transparently decompress gzip files. The
    // resulting content stream is boxed so the rest of this function
    // doesn't need to know or care which case it's in.
    //
    // Under -z the decoder is wrapped in Read::take(cap + 1): one byte more
    // than the cap, so "read more than cap bytes" is distinguishable from
    // "the file was exactly cap bytes and ended cleanly" (Take reports both
    // as plain EOF otherwise). See the check in the main loop.
    let decompress = config.search_compressed && is_gzip_target(file_path);
    let decompressed_cap = config.max_decompressed_bytes;
    let content: Box<dyn Read> = if decompress {
        let decoder = GzMembers::new(BufReader::new(file));
        if decompressed_cap > 0 {
            Box::new(decoder.take(decompressed_cap.saturating_add(1)))
        } else {
            Box::new(decoder)
        }
    } else {
        Box::new(file)
    };
    let mut decompressed_total: u64 = 0;
    let mut buffered = BufReader::with_capacity(BLOCK_SIZE, content);

    // Fast binary file sniffing: check the first 1024 bytes for a null
    // byte (later bytes are checked as they are read, see `binary_at`). A
    // decompressed stream generally isn't seekable (GzMembers
    // doesn't implement Seek), so rather than rewinding back to the start
    // after sniffing — which also happens to make this handle pipes/FIFOs
    // that were never seekable to begin with — the sniffed bytes are held
    // onto and replayed via Read::chain ahead of the rest of the stream.
    // This works identically for a plain file, a decompressed one, or a
    // FIFO, so there's exactly one code path below instead of two nearly
    // identical ones.
    let mut sniffer_buffer = [0u8; 1024];
    let sniffed = match buffered.read(&mut sniffer_buffer) {
        Ok(n) => n,
        Err(err) => {
            stats.io_errors.fetch_add(1, Ordering::Relaxed);
            if config.debug {
                eprintln!(
                    "{}: {}: {}",
                    "argrep".err_red(),
                    display_path(file_path),
                    err
                );
            }
            return;
        }
    };
    // Deliberately NOT counted into stats.bytes_read here: these bytes are
    // about to be replayed through the Cursor below and will pass through
    // the main read loop's own read_until calls just like the rest of the
    // stream, each of which already adds its byte count to bytes_read (see
    // the `Ok(n) => stats.bytes_read.fetch_add(n, ...)` arm further down).
    // Counting them here too would double-count the first `sniffed` bytes
    // of every file searched — caught in review before merge, see
    // bytes_read_exactly_matches_decompressed_content_length_for_gzip and
    // its plain-file sibling in integration_tests.rs for the regression
    // tests this depends on.
    if sniffer_buffer[..sniffed].contains(&0u8) {
        return; // Skip compiled binaries or media files (post-decompression, for -z)
    }

    let mut reader = Cursor::new(sniffer_buffer[..sniffed].to_vec()).chain(buffered);
    // One copy of the path for all of this file's results.
    let shared_path: Arc<Path> = Arc::from(file_path);
    // Whether a read may have to wait for input: nothing is left in the
    // sniffed bytes or the reader's buffer.
    let input_drained = |reader: &std::io::Chain<Cursor<Vec<u8>>, BufReader<Box<dyn Read>>>| {
        let (sniffed, rest) = reader.get_ref();
        sniffed.position() >= sniffed.get_ref().len() as u64 && rest.buffer().is_empty()
    };

    // Process file line by line, reusing a single heap allocation.
    //
    // We read raw bytes (read_until) rather than read_line, and decode each
    // line with from_utf8_lossy instead of relying on String's strict UTF-8
    // validation. read_line() returns Err on invalid UTF-8, and looping with
    // `while let Ok(...)` silently treats that Err exactly like EOF: the
    // rest of the file — every remaining line, including real matches — is
    // dropped with no error and a clean exit. A grep-like tool cannot afford
    // that. Real-world text files (logs with a stray non-UTF-8 byte, files
    // in a legacy encoding, etc.) still deserve every other line searched;
    // invalid sequences become U+FFFD in that one line rather than aborting
    // the scan, matching how tools like ripgrep treat non-UTF-8 files by
    // default.
    let mut line_bytes: Vec<u8> = Vec::new();
    let mut line_num = 0usize;
    let mut match_count = 0usize;

    let before_ctx = config.before_context;
    let after_ctx = config.after_context;
    let has_context = before_ctx > 0 || after_ctx > 0;

    let mut before_buffer: VecDeque<(usize, String)> = VecDeque::with_capacity(before_ctx);
    let mut after_remaining = 0usize;
    let mut last_printed_line = 0usize;
    let mut has_printed_anything = false;
    // -m: set once match_count reaches config.max_count. Doesn't break
    // immediately — grep's own documented behavior is "when grep stops
    // after NUM matching lines, it outputs any trailing context lines",
    // so this only actually stops the loop once after_remaining (the
    // pending -A/-C tail, 0 if no context was requested) has been fully
    // flushed. See the check at the top of the loop below.
    let mut reached_max_count = false;
    // -L: set if a read_until call fails partway through the file. A
    // partial read must not be reported as "this file has no matches" —
    // it only means the *part we managed to read* had none. Distinct
    // from the File::open failure case above (which returns before ever
    // reaching this point, so it's excluded from -L output automatically).
    let mut had_io_error = false;
    // Summed here and added to the shared counter once per file, not once
    // per line.
    let mut bytes_read = 0usize;

    // The block fast path (see LinePrefilter): it finds lines that cannot
    // match. Only if no line in a block can exceed --max-line-size, which
    // must still be reported by the line reader. What is done with those
    // lines depends on the mode:
    //
    // - normally they are skipped, only counted for line numbers; with
    //   context, not while after-context lines are still to be printed,
    //   and the last of them are kept as before-context;
    // - with -v they are the output: they are read the normal way, but
    //   known not to match, without running the regex on each (with -c
    //   and no -m, just counted).
    let fast_path = if config.max_line_bytes == 0 || config.max_line_bytes >= BLOCK_SIZE {
        config.line_prefilter.get(&config.regex)
    } else {
        None
    };
    // Whether lines around matches are printed (context in a mode that
    // prints lines at all).
    let keeps_context = has_context
        && !config.count_per_file
        && !config.files_with_matches
        && !config.files_without_match;
    // -v -c without -m: lines known not to match only need counting.
    let counts_known_lines = config.invert
        && config.count_per_file
        && config.max_count.is_none()
        && !config.quiet
        && !config.files_with_matches
        && !config.files_without_match;
    // -v: lines up to this number are known not to match.
    let mut known_clear_until = 0usize;
    let pattern_has_dollar = config.regex.as_str().contains('$');
    // When nearly every line matches, a block search mostly finds a hit in
    // the very next line, which is then matched again on its own: two regex
    // runs for one line. So once two block searches in a row skip nothing,
    // the next `fast_path_pause` lines are read the normal way, the pause
    // doubling (up to 64 lines) while that keeps happening and ending as
    // soon as a block search skips something. (A hit every few lines
    // alternates hits and skips, and never pauses: there the block search
    // still saves more than it costs.)
    let mut fast_path_misses = 0usize;
    let mut fast_path_pause = 0usize;
    let mut fast_path_wait = 0usize;
    // The first look covers only the first 1024 bytes: a NUL byte anywhere
    // later in what is read makes the file binary too, found at this line.
    let mut binary_at: Option<usize> = None;

    loop {
        if reached_max_count && after_remaining == 0 {
            break;
        }

        if config.quiet && stats.matched_lines.load(Ordering::Relaxed) > 0 {
            // Another file (possibly scanned by a different worker thread)
            // already produced a match, so there's no point reading any
            // further into this one — -q only cares that at least one
            // match exists anywhere.
            break;
        }

        if input_drained(&reader) {
            sink.before_read();
        }

        // Not inside lines already known not to match (-v), nor while
        // after-context lines are owed.
        let fast_path_now = fast_path.filter(|_| {
            line_num >= known_clear_until
                && !(keeps_context && !config.invert && after_remaining > 0)
        });
        if let Some(block_regex) = fast_path_now.filter(|_| {
            fast_path_wait = fast_path_wait.saturating_sub(1);
            fast_path_wait == 0
        }) {
            let (step, nul_line) = match reader.fill_buf() {
                Ok(buf) => {
                    let step = skippable_prefix(buf, block_regex, pattern_has_dollar);
                    // Lines skipped are still looked at for binary data,
                    // as every line read is (see `binary_at`).
                    let nul_line = memchr::memchr(0, &buf[..step.0])
                        .map(|at| line_num + 1 + count_newlines(&buf[..at]));
                    (step, nul_line)
                }
                // Leave errors (and retries) to the line reader below.
                Err(_) => ((0, 0), None),
            };
            if nul_line.is_some() {
                binary_at = nul_line;
                break;
            }
            if step.0 == 0 {
                fast_path_misses += 1;
                if fast_path_misses >= 2 {
                    fast_path_pause = (fast_path_pause * 2 + 1).min(64);
                    fast_path_wait = fast_path_pause + 1;
                }
            } else {
                fast_path_misses = 0;
                fast_path_pause = 0;
            }
            if config.invert && !counts_known_lines && step.0 > 0 {
                // -v: these lines are output; read them the normal way.
                known_clear_until = line_num + step.1;
            } else if let (skip @ 1.., skipped_lines) = step {
                if keeps_context && before_ctx > 0 {
                    // The last skipped lines are the before-context of
                    // whatever matches next. Still in the reader's buffer.
                    if let Ok(buf) = reader.fill_buf() {
                        keep_before_context(
                            &mut before_buffer,
                            before_ctx,
                            &buf[..skip],
                            line_num + skipped_lines,
                            config.json,
                        );
                    }
                }
                if counts_known_lines {
                    match_count += skipped_lines;
                    stats
                        .matched_lines
                        .fetch_add(skipped_lines, Ordering::Relaxed);
                }
                reader.consume(skip);
                bytes_read += skip;
                line_num += skipped_lines;
                if decompress && decompressed_cap > 0 {
                    decompressed_total += skip as u64;
                    if decompressed_total > decompressed_cap {
                        stats.io_errors.fetch_add(1, Ordering::Relaxed);
                        had_io_error = true;
                        eprintln!(
                            "{}: {}: decompressed size exceeds --max-decompressed-size ({} bytes); rest of file not searched",
                            "argrep".err_red(),
                            display_path(file_path),
                            decompressed_cap
                        );
                        break;
                    }
                }
                continue;
            }
        }

        line_bytes.clear();
        let line_overflowed = match read_line_capped(
            &mut reader,
            &mut line_bytes,
            config.max_line_bytes,
        ) {
            Ok((0, _)) => break, // EOF
            Ok((n, overflowed)) => {
                bytes_read += n;
                if decompress && decompressed_cap > 0 {
                    decompressed_total += n as u64;
                    if decompressed_total > decompressed_cap {
                        // Read past the cap: stop, and make sure nobody
                        // mistakes this for a clean, complete search.
                        stats.io_errors.fetch_add(1, Ordering::Relaxed);
                        had_io_error = true;
                        eprintln!(
                            "{}: {}: decompressed size exceeds --max-decompressed-size ({} bytes); rest of file not searched",
                            "argrep".err_red(),
                            display_path(file_path),
                            decompressed_cap
                        );
                        break;
                    }
                }
                overflowed
            }
            Err(err) => {
                stats.io_errors.fetch_add(1, Ordering::Relaxed);
                had_io_error = true;
                if config.debug {
                    eprintln!(
                        "{}: {}: {}",
                        "argrep".err_red(),
                        display_path(file_path),
                        err
                    );
                }
                break;
            }
        };
        line_num += 1;

        if memchr::memchr(0, &line_bytes).is_some() {
            binary_at = Some(line_num);
            break;
        }

        if line_overflowed {
            // Line longer than --max-line-size: only a truncated prefix was
            // kept, and searching a prefix would give wrong answers (-v,
            // -x, $ anchors), so the whole line is skipped. Warn once per
            // file; later oversized lines in the same file are still
            // skipped, just not re-announced.
            if !had_io_error {
                eprintln!(
                    "{}: {}: line {} exceeds --max-line-size ({} bytes); skipping oversized lines",
                    "argrep".err_red(),
                    display_path(file_path),
                    line_num,
                    config.max_line_bytes
                );
                stats.io_errors.fetch_add(1, Ordering::Relaxed);
            }
            had_io_error = true;
            continue;
        }

        // Valid UTF-8 is by far the common case, and checking for it is
        // much cheaper than the lossy conversion, which handles the rest.
        let raw_line = match std::str::from_utf8(&line_bytes) {
            Ok(text) => std::borrow::Cow::Borrowed(text),
            Err(_) => String::from_utf8_lossy(&line_bytes),
        };
        // Strip the trailing line terminator (read_until keeps it, unlike
        // stdin's `BufRead::lines()`, which already strips it). This matters
        // beyond cosmetics: the regex crate's `$` anchor (without multi-line
        // mode) means true end-of-haystack, not "before a trailing \n" like
        // Perl/Python — so leaving the terminator in would silently break
        // -x (^...$ whole-line matching) here while working fine on the
        // stdin path, a classic case of "looks the same, matches
        // differently" that's easy to miss without directly comparing the
        // two code paths.
        let line = raw_line
            .strip_suffix('\n')
            .map(|s| s.strip_suffix('\r').unwrap_or(s))
            .unwrap_or(&raw_line);

        let line_matches = line_num > known_clear_until && config.regex.is_match(line);

        // The line as it is printed: only computed for lines that are
        // printed or kept as context, not for every line read. Matching
        // always uses the original `line`/`m.as_str()`, never this. See
        // sanitize_for_display's doc comment for why.
        let clean_line = || {
            if config.json {
                // JSON escapes control characters itself; keep the exact text.
                std::borrow::Cow::Borrowed(line)
            } else {
                sanitize_for_display(line)
            }
        };

        // Apply -v inversion
        let should_emit = if config.invert {
            !line_matches
        } else {
            line_matches
        };

        if should_emit {
            match_count += 1;
            stats.matched_lines.fetch_add(1, Ordering::Relaxed);

            if config.quiet {
                // -q: exit status only. No output, ever — this takes
                // priority over -l/-c/etc. if they're also set, same as
                // real grep. Stop reading this file immediately; the
                // surrounding scan_and_grep/worker loop are responsible
                // for winding down the rest of the search.
                break;
            }

            if config.files_with_matches {
                // -l: emit the file once and stop reading further
                sink.send(MatchResult {
                    file_path: Arc::clone(&shared_path),
                    line_num: 0,
                    line_content: String::new(),
                    count: None,
                    is_context: false,
                    is_separator: false,
                    highlights: None,
                });
                break;
            } else if config.files_without_match {
                // -L: this file just produced a match, so it's
                // disqualified from "no match" output. Nothing to emit —
                // stop reading; the rest of the file's content is
                // irrelevant to -L either way.
                break;
            } else if !config.count_per_file {
                if config.only_matching {
                    // -o: one output row per match occurrence on this
                    // line, containing only the matched text rather than
                    // the whole line. No context bookkeeping here — by
                    // the time SearchConfig is built, main.rs has already
                    // zeroed before_context/after_context and warned if
                    // -o was combined with -A/-B/-C, matching GNU grep's
                    // own documented behavior for that combination
                    // ("these options have no effect").
                    if let Some(replacement) = &config.replace {
                        // -o with -r: each match's expansion on its own line.
                        for text in replaced_matches(&config.regex, line, replacement) {
                            let len = text.len();
                            sink.send(MatchResult {
                                file_path: Arc::clone(&shared_path),
                                line_num,
                                line_content: text,
                                count: None,
                                is_context: false,
                                is_separator: false,
                                highlights: Some(if len > 0 { vec![(0, len)] } else { vec![] }),
                            });
                        }
                    } else {
                        for m in config.regex.find_iter(line) {
                            sink.send(MatchResult {
                                file_path: Arc::clone(&shared_path),
                                line_num,
                                line_content: sanitize_for_display(m.as_str()).to_string(),
                                count: None,
                                is_context: false,
                                is_separator: false,
                                highlights: None,
                            });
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
                            sink.send(MatchResult {
                                file_path: Arc::clone(&shared_path),
                                line_num: 0,
                                line_content: String::new(),
                                count: None,
                                is_context: false,
                                is_separator: true,
                                highlights: None,
                            });
                        }

                        while let Some((b_num, b_content)) = before_buffer.pop_front() {
                            if b_num > last_printed_line {
                                sink.send(MatchResult {
                                    file_path: Arc::clone(&shared_path),
                                    line_num: b_num,
                                    line_content: b_content,
                                    count: None,
                                    is_context: true,
                                    is_separator: false,
                                    highlights: None,
                                });
                                last_printed_line = b_num;
                            }
                        }
                    }

                    // Normal mode: emit matching line (with -r, the
                    // replaced line; context lines stay as they are).
                    let (line_content, highlights) = match &config.replace {
                        Some(replacement) => {
                            let r = replace_matches(&config.regex, line, replacement);
                            (r.text, Some(r.spans))
                        }
                        None => (clean_line().into_owned(), None),
                    };
                    sink.send(MatchResult {
                        file_path: Arc::clone(&shared_path),
                        line_num,
                        line_content,
                        count: None,
                        is_context: false,
                        is_separator: false,
                        highlights,
                    });
                    last_printed_line = line_num;
                    has_printed_anything = true;
                    after_remaining = after_ctx;

                    if before_ctx > 0 {
                        before_buffer.push_back((line_num, clean_line().into_owned()));
                    }
                }
            }
            // -c mode: accumulate count, emit at end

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
                sink.send(MatchResult {
                    file_path: Arc::clone(&shared_path),
                    line_num,
                    line_content: clean_line().into_owned(),
                    count: None,
                    is_context: true,
                    is_separator: false,
                    highlights: None,
                });
                last_printed_line = line_num;
                after_remaining -= 1;
            }

            if before_ctx > 0 {
                if before_buffer.len() == before_ctx {
                    before_buffer.pop_front();
                }
                before_buffer.push_back((line_num, clean_line().into_owned()));
            }
        }
    }

    stats.bytes_read.fetch_add(bytes_read, Ordering::Relaxed);

    if let Some(line) = binary_at {
        // Binary after all. Usually nothing of the file has been printed
        // yet (its results are held until it is done): then it ends as if
        // the first look had seen it, without output, count, -L entry or
        // effect on the exit status. A file whose results were already
        // streamed (a single named file, a FIFO, a file with a lot of
        // output) keeps what was printed, and says the rest wasn't searched.
        if sink.discard() {
            eprintln!(
                "{}: {}: binary data at line {}; the rest of the file was not searched",
                "argrep".err_yellow(),
                display_path(file_path),
                line
            );
        } else {
            stats
                .matched_lines
                .fetch_sub(match_count, Ordering::Relaxed);
        }
        return;
    }

    // -c: emit one result per file with the total count
    if config.count_per_file {
        sink.send(MatchResult {
            file_path: Arc::clone(&shared_path),
            line_num: 0,
            line_content: String::new(),
            count: Some(match_count),
            is_context: false,
            is_separator: false,
            highlights: None,
        });
    }

    // -L: only reached if the loop ran all the way to EOF without the
    // early-exit break above — i.e. every line was read and none of them
    // matched. `had_io_error` additionally guards against a mid-file read
    // failure being mistaken for "the rest of the file had no matches"
    // (a file that failed to open at all never reaches this point in the
    // first place, so that case is already excluded). -q suppresses this
    // like every other output path; the file's outcome still feeds into
    // the same global matched_lines/exit-code contract as everything
    // else, so -q + -L needs no special-cased exit code.
    if config.files_without_match && !config.quiet && match_count == 0 && !had_io_error {
        sink.send(MatchResult {
            file_path: Arc::clone(&shared_path),
            line_num: 0,
            line_content: String::new(),
            count: None,
            is_context: false,
            is_separator: false,
            highlights: None,
        });
    }
}

#[cfg(test)]
mod sanitize_tests {
    // ── sanitize_for_display ─────────────────────────────────────────────────
    //
    // The fix for the terminal-bell/escape-injection report: a file that
    // passes the binary sniff (no NUL in the first 1024 bytes) can still
    // contain other control bytes, and printing those raw to the user's
    // terminal can ring the bell, move the cursor, or worse. These tests
    // cover the escaping rules and, just as importantly, that ordinary
    // text (including non-ASCII) is left completely alone.

    use super::sanitize_for_display;

    #[test]
    fn plain_text_is_returned_unchanged_and_unallocated() {
        let input = "just an ordinary line, nothing weird here";
        let result = sanitize_for_display(input);
        assert_eq!(result, input);
        assert!(
            matches!(result, std::borrow::Cow::Borrowed(_)),
            "the common case (no control chars) must not allocate"
        );
    }

    #[test]
    fn bell_character_is_escaped() {
        // The exact byte from the bug report: BEL rings the terminal.
        let input = "before\x07after";
        assert_eq!(sanitize_for_display(input), "before\\x07after");
    }

    #[test]
    fn escape_character_is_escaped() {
        // ESC is the start of arbitrary ANSI sequences — colors, cursor
        // moves, and on vulnerable terminals worse than that.
        let input = "\x1b[31mfake red\x1b[0m";
        assert_eq!(sanitize_for_display(input), "\\x1b[31mfake red\\x1b[0m");
    }

    #[test]
    fn carriage_return_is_escaped() {
        // A raw \r would overwrite the current terminal line.
        let input = "visible\rhidden";
        assert_eq!(sanitize_for_display(input), "visible\\x0dhidden");
    }

    #[test]
    fn null_byte_is_escaped() {
        let input = "a\x00b";
        assert_eq!(sanitize_for_display(input), "a\\x00b");
    }

    #[test]
    fn delete_character_is_escaped() {
        let input = "a\x7fb";
        assert_eq!(sanitize_for_display(input), "a\\x7fb");
    }

    #[test]
    fn tab_is_left_alone() {
        // Tabs are common in ordinary text (indentation, TSV data) and
        // harmless to print — must not be escaped like the other C0
        // controls around it.
        let input = "col1\tcol2\tcol3";
        let result = sanitize_for_display(input);
        assert_eq!(result, input);
        assert!(matches!(result, std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn non_ascii_text_is_left_alone() {
        // Multi-byte UTF-8 must not be mistaken for control bytes — this
        // is the case the byte-level fast-path check has to get right,
        // since continuation bytes (0x80-0xBF) sit right next to the
        // ASCII control range this function targets.
        let input = "héllo wörld —日本語 — emoji 🎉 here";
        let result = sanitize_for_display(input);
        assert_eq!(result, input);
        assert!(matches!(result, std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn multiple_control_characters_are_each_escaped() {
        let input = "\x01\x02\x03";
        assert_eq!(sanitize_for_display(input), "\\x01\\x02\\x03");
    }

    #[test]
    fn control_character_alongside_non_ascii_text_only_escapes_the_control_byte() {
        let input = "café\x07bar";
        assert_eq!(sanitize_for_display(input), "café\\x07bar");
    }

    #[test]
    fn escaping_preserves_character_boundaries_not_byte_boundaries() {
        // A naive byte-for-byte escape pass (rather than iterating by
        // char) risks slicing a multi-byte UTF-8 character in half. This
        // input interleaves a 3-byte character with a control byte to
        // make sure that can't happen.
        let input = "日\x07本";
        let result = sanitize_for_display(input);
        assert_eq!(result, "日\\x07本");
        assert!(
            std::str::from_utf8(result.as_bytes()).is_ok(),
            "result must always be valid UTF-8"
        );
    }
}

#[cfg(test)]
mod is_gzip_target_tests {
    // Locks in is_gzip_target's actual, documented behavior directly, so
    // the doc comment and the implementation can't silently drift apart
    // again — this is exactly the kind of contradiction a reviewer
    // caught between the README and the code before this test existed:
    // the doc comment claimed .tar.gz was "deliberately excluded" while
    // the implementation (extension == "gz") always matched it anyway.

    use super::is_gzip_target;
    use std::path::Path;

    #[test]
    fn plain_gz_extension_matches() {
        assert!(is_gzip_target(Path::new("app.log.gz")));
        assert!(is_gzip_target(Path::new("data.gz")));
    }

    #[test]
    fn tar_gz_matches_too_deliberately() {
        // Documented, not a bug: -z decompresses the gzip layer of a
        // .tar.gz, it just doesn't unpack the tar members underneath.
        assert!(is_gzip_target(Path::new("archive.tar.gz")));
    }

    #[test]
    fn tgz_matches_as_an_alternate_spelling_of_tar_gz() {
        assert!(is_gzip_target(Path::new("archive.tgz")));
        assert!(is_gzip_target(Path::new("backup.tgz")));
    }

    #[test]
    fn unrelated_extensions_do_not_match() {
        assert!(!is_gzip_target(Path::new("plain.txt")));
        assert!(!is_gzip_target(Path::new("archive.zip")));
        assert!(!is_gzip_target(Path::new("no_extension_at_all")));
    }
}

#[cfg(test)]
mod build_matcher_multi_tests {
    // -e/--regexp: a line matches if it matches ANY of several patterns
    // (alternation, not AND). These tests exercise build_matcher_multi
    // directly rather than only through grep_file/parallel_grep, since
    // the interesting part — how patterns combine, how fixed_strings/
    // whole_word/whole_line apply across all of them at once — is fully
    // determined by the regex this function builds.

    use super::{MatchOptions, build_matcher_multi};

    #[test]
    fn empty_pattern_list_is_an_error() {
        assert!(build_matcher_multi(&[], MatchOptions::default()).is_err());
    }

    #[test]
    fn single_pattern_behaves_like_a_plain_search() {
        let re = build_matcher_multi(&["needle".to_string()], MatchOptions::default()).unwrap();
        assert!(re.is_match("a needle in a haystack"));
        assert!(!re.is_match("nothing here"));
    }

    #[test]
    fn multiple_patterns_match_if_any_one_matches() {
        let re = build_matcher_multi(
            &["TODO".to_string(), "FIXME".to_string(), "HACK".to_string()],
            MatchOptions::default(),
        )
        .unwrap();
        assert!(re.is_match("// TODO: clean this up"));
        assert!(re.is_match("// FIXME later"));
        assert!(re.is_match("// HACK around the bug"));
        assert!(!re.is_match("// nothing notable here"));
    }

    #[test]
    fn one_pattern_matching_does_not_require_all_to_match() {
        // The core "OR, not AND" contract: a line containing only ONE of
        // several -e patterns must still match, not be rejected for
        // lacking the others.
        let re = build_matcher_multi(
            &["error".to_string(), "panic".to_string()],
            MatchOptions::default(),
        )
        .unwrap();
        assert!(
            re.is_match("a panic occurred"),
            "should match on 'panic' alone"
        );
        assert!(
            re.is_match("an error occurred"),
            "should match on 'error' alone"
        );
    }

    #[test]
    fn fixed_strings_escapes_each_pattern_individually() {
        // Each pattern must be escaped on its own, before joining — if
        // the patterns were joined first and escaped as one blob, the
        // "|" this function inserts as a separator would itself get
        // escaped into a literal pipe character, breaking the OR.
        let re = build_matcher_multi(
            &["a.b".to_string(), "c(d)".to_string()],
            MatchOptions {
                fixed_strings: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(re.is_match("literal a.b text"));
        assert!(
            !re.is_match("aXb"),
            "'.' must be literal, not \"any char\", under fixed_strings"
        );
        assert!(re.is_match("literal c(d) text"));
        assert!(
            !re.is_match("cXd"),
            "parens must be literal, not a capture group"
        );
    }

    #[test]
    fn whole_word_wraps_the_entire_alternation_once() {
        let re = build_matcher_multi(
            &["cat".to_string(), "dog".to_string()],
            MatchOptions {
                whole_word: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(re.is_match("the cat sat"));
        assert!(re.is_match("the dog ran"));
        assert!(
            !re.is_match("category"),
            "-w must still require a word boundary, even with multiple -e patterns"
        );
    }

    #[test]
    fn whole_line_wraps_the_entire_alternation_once() {
        let re = build_matcher_multi(
            &["cat".to_string(), "dog".to_string()],
            MatchOptions {
                whole_line: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(re.is_match("cat"));
        assert!(re.is_match("dog"));
        assert!(
            !re.is_match("the cat sat"),
            "-x must still require the whole line to match"
        );
    }

    #[test]
    fn an_anchor_in_one_pattern_does_not_spill_into_another() {
        // Each pattern is wrapped in its own (?:...) before joining, so
        // "^foo" only anchors "foo", not "foo|bar" as a whole — without
        // that grouping, "^foo|bar" would parse as "(^foo)|(bar)" in
        // standard regex precedence anyway, but this test pins down that
        // build_matcher_multi actually produces that grouping rather
        // than accidentally relying on it.
        let re = build_matcher_multi(
            &["^foo".to_string(), "bar".to_string()],
            MatchOptions::default(),
        )
        .unwrap();
        assert!(re.is_match("foo at the start"));
        assert!(
            re.is_match("something bar anywhere"),
            "'bar' must match anywhere, unanchored"
        );
        assert!(!re.is_match("something foo not at start"));
    }

    #[test]
    fn invalid_pattern_among_several_is_reported_as_an_error() {
        let result = build_matcher_multi(
            &["fine".to_string(), "[unclosed".to_string()],
            MatchOptions::default(),
        );
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod pattern_file_tests {
    use super::{FilePattern, parse_pattern_file};

    fn pats(s: &str) -> Vec<(String, usize)> {
        parse_pattern_file(s)
            .into_iter()
            .map(|FilePattern { pattern, line }| (pattern, line))
            .collect()
    }

    #[test]
    fn one_pattern_per_line_with_line_numbers() {
        assert_eq!(
            pats("TODO\nFIXME\nHACK\n"),
            [("TODO".into(), 1), ("FIXME".into(), 2), ("HACK".into(), 3)]
        );
    }

    #[test]
    fn blank_and_whitespace_only_lines_are_skipped() {
        assert_eq!(
            pats("\nTODO\n   \n\t\n\nFIXME\n\n"),
            [("TODO".into(), 2), ("FIXME".into(), 6)]
        );
        assert!(parse_pattern_file("").is_empty());
        assert!(parse_pattern_file("\n\n  \n").is_empty());
    }

    #[test]
    fn crlf_and_missing_final_newline() {
        assert_eq!(
            pats("a\r\nb\r\nc"),
            [("a".into(), 1), ("b".into(), 2), ("c".into(), 3)]
        );
    }

    #[test]
    fn patterns_are_verbatim_otherwise() {
        assert_eq!(
            pats(" lead\ntrail \n# not a comment\n\\d+\n"),
            [
                (" lead".into(), 1),
                ("trail ".into(), 2),
                ("# not a comment".into(), 3),
                ("\\d+".into(), 4)
            ]
        );
    }
}

#[cfg(test)]
mod replace_tests {
    use super::{
        MatchOptions, build_matcher, build_matcher_multi, check_replacement, replace_matches,
        replaced_matches,
    };

    fn re(p: &str) -> regex::Regex {
        build_matcher(p, MatchOptions::default()).unwrap()
    }

    #[test]
    fn replaces_every_non_overlapping_match_and_records_spans() {
        let r = replace_matches(&re("foo"), "foo bar foo", "X");
        assert_eq!(r.text, "X bar X");
        assert_eq!(r.spans, [(0, 1), (6, 7)]);
    }

    #[test]
    fn groups_names_whole_match_and_dollar_escape() {
        let r = replace_matches(&re(r"(\w+)@(\w+)"), "alice@host x", "$2 at $1");
        assert_eq!(r.text, "host at alice x");
        let r = replace_matches(&re(r"(?P<u>\w+)@(?P<h>\w+)"), "a@b", "${h}/${u}");
        assert_eq!(r.text, "b/a");
        assert_eq!(replace_matches(&re("o"), "foo", "[$0]").text, "f[o][o]");
        assert_eq!(
            replace_matches(&re(r"(\d+)"), "cost 5", "$$$1").text,
            "cost $5"
        );
        assert_eq!(replace_matches(&re(r"(\d)"), "7", "${1}a").text, "7a");
    }

    #[test]
    fn empty_replacement_deletes_and_leaves_no_span() {
        let r = replace_matches(&re("foo"), "foo bar foo", "");
        assert_eq!(r.text, " bar ");
        assert!(r.spans.is_empty());
    }

    #[test]
    fn fixed_strings_and_multi_patterns() {
        let f = build_matcher(
            "unwrap()",
            MatchOptions {
                fixed_strings: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            replace_matches(&f, "x.unwrap()", "expect(\"..\")").text,
            "x.expect(\"..\")"
        );
        // -e patterns are wrapped in non-capturing groups, so the user's
        // group numbers are kept across alternatives.
        let m = build_matcher_multi(
            &[r"(\d+)px".to_string(), r"(\d+)em".to_string()],
            MatchOptions::default(),
        )
        .unwrap();
        assert_eq!(replace_matches(&m, "4px 2em", "<$1|$2>").text, "<4|> <|2>");
    }

    #[test]
    fn unicode_and_control_characters() {
        assert_eq!(replace_matches(&re("ö"), "töt", "oe").text, "toet");
        // The inserted text is sanitized like everything else printed.
        let r = replace_matches(&re("x"), "axb", "\u{1b}[31m");
        assert_eq!(r.text, "a\\x1b[31mb");
        assert_eq!(r.spans, [(1, 9)]);
    }

    #[test]
    fn only_matching_variant_returns_one_expansion_per_match() {
        assert_eq!(
            replaced_matches(&re(r"(\w+)@(\w+)"), "a@b c@d", "$2"),
            ["b", "d"]
        );
    }

    #[test]
    fn replacement_validation() {
        let one = re(r"(\w+)");
        assert!(check_replacement(&one, "$1 $0 ${1} $$ $$5 plain").is_ok());
        assert!(check_replacement(&one, "trailing $").is_ok());
        assert!(check_replacement(&one, "$-x ${unclosed").is_ok());
        let err = check_replacement(&one, "cost $5").unwrap_err();
        assert!(err.contains("group '5'") && err.contains("$$"), "{err}");
        let err = check_replacement(&one, "$1a").unwrap_err();
        assert!(err.contains("${1}a"), "{err}");
        assert!(check_replacement(&one, "${2}").is_err());
        assert!(
            check_replacement(&re("x"), "$1")
                .unwrap_err()
                .contains("no capture groups")
        );
        let named = re(r"(?P<host>\w+)");
        assert!(check_replacement(&named, "${host} $host $1").is_ok());
        assert!(check_replacement(&named, "$hostname").is_err());
    }
}

#[cfg(test)]
mod size_limit_tests {
    use super::{parse_size, read_line_capped};
    use std::io::Cursor;

    #[test]
    fn parse_size_handles_suffixes() {
        assert_eq!(parse_size("0"), Ok(0));
        assert_eq!(parse_size("100"), Ok(100));
        assert_eq!(parse_size("2k"), Ok(2048));
        assert_eq!(parse_size("4M"), Ok(4 * 1024 * 1024));
        assert_eq!(parse_size("1G"), Ok(1024 * 1024 * 1024));
        assert!(parse_size("").is_err());
        assert!(parse_size("M").is_err());
        assert!(parse_size("1.5M").is_err());
        assert!(parse_size("99999999999999999999G").is_err());
    }

    #[test]
    fn parse_size_accepts_an_optional_b_and_t() {
        assert_eq!(parse_size("512B"), Ok(512));
        assert_eq!(parse_size("512b"), Ok(512));
        assert_eq!(parse_size("10KB"), Ok(10 * 1024));
        assert_eq!(parse_size("10mb"), Ok(10 * 1024 * 1024));
        assert_eq!(parse_size("1GB"), Ok(1024 * 1024 * 1024));
        assert_eq!(parse_size("2T"), Ok(2 * 1024u64.pow(4)));
        assert_eq!(parse_size("2TB"), Ok(2 * 1024u64.pow(4)));
        assert!(parse_size("B").is_err());
        assert!(parse_size("MBB").is_err());
        assert!(parse_size("10BB").is_err());
        assert!(parse_size("99999999T").is_err());
    }

    #[test]
    fn short_lines_are_read_whole() {
        let mut r = Cursor::new(b"abc\ndef\n".to_vec());
        let mut buf = Vec::new();
        assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), (4, false));
        assert_eq!(buf, b"abc\n");
    }

    #[test]
    fn long_line_is_bounded_but_fully_consumed() {
        let mut data = vec![b'A'; 100_000];
        data.extend_from_slice(b"\nnext\n");
        let mut r = Cursor::new(data);
        let mut buf = Vec::new();
        let (n, overflow) = read_line_capped(&mut r, &mut buf, 16).unwrap();
        assert_eq!(n, 100_001);
        assert!(overflow);
        assert!(
            buf.len() <= 18,
            "buffer must stay bounded, got {}",
            buf.len()
        );
        buf.clear();
        assert_eq!(read_line_capped(&mut r, &mut buf, 16).unwrap(), (5, false));
        assert_eq!(buf, b"next\n");
    }

    #[test]
    fn line_exactly_at_limit_is_not_overflow() {
        let mut r = Cursor::new(b"abcd\r\n".to_vec());
        let mut buf = Vec::new();
        assert_eq!(read_line_capped(&mut r, &mut buf, 4).unwrap(), (6, false));
    }

    #[test]
    fn zero_means_unlimited() {
        let mut r = Cursor::new(vec![b'x'; 50_000]);
        let mut buf = Vec::new();
        let (n, overflow) = read_line_capped(&mut r, &mut buf, 0).unwrap();
        assert_eq!((n, overflow, buf.len()), (50_000, false, 50_000));
    }
}

#[cfg(test)]
mod fast_path_tests {
    use super::{block_search_is_safe, count_newlines, keep_before_context, skippable_prefix};
    use std::collections::VecDeque;

    fn context(
        keep: usize,
        start: &[(usize, &str)],
        skipped: &str,
        last: usize,
    ) -> Vec<(usize, String)> {
        let mut before: VecDeque<(usize, String)> =
            start.iter().map(|&(n, s)| (n, s.to_string())).collect();
        keep_before_context(&mut before, keep, skipped.as_bytes(), last, false);
        before.into_iter().collect()
    }

    fn lines(v: &[(usize, &str)]) -> Vec<(usize, String)> {
        v.iter().map(|&(n, s)| (n, s.to_string())).collect()
    }

    #[test]
    fn before_context_keeps_the_last_skipped_lines() {
        // More skipped lines than kept: only the last ones, numbered.
        assert_eq!(
            context(2, &[(1, "old")], "a\nb\nc\nd\n", 5),
            lines(&[(4, "c"), (5, "d")])
        );
        // Fewer: appended to what was kept, the oldest dropped.
        assert_eq!(
            context(3, &[(1, "x"), (2, "y"), (3, "z")], "a\n", 4),
            lines(&[(2, "y"), (3, "z"), (4, "a")])
        );
        assert_eq!(
            context(3, &[(7, "x")], "a\nb\n", 9),
            lines(&[(7, "x"), (8, "a"), (9, "b")])
        );
        // Exactly as many.
        assert_eq!(
            context(2, &[(1, "x")], "a\nb\n", 3),
            lines(&[(2, "a"), (3, "b")])
        );
    }

    #[test]
    fn before_context_lines_are_shown_as_when_read() {
        // Without the line ending (\r\n too), empty lines kept, control
        // characters escaped.
        assert_eq!(
            context(3, &[], "a\r\n\n\x1b[2Jb\n", 3),
            lines(&[(1, "a"), (2, ""), (3, "\\x1b[2Jb")])
        );
        // JSON escapes text itself: kept as is.
        let mut before = VecDeque::new();
        keep_before_context(&mut before, 1, b"\x1bz\n", 1, true);
        assert_eq!(before, [(1, "\x1bz".to_string())]);
    }

    #[test]
    fn count_newlines_matches_a_plain_count() {
        // Lengths around the 255-byte chunk size, and newline runs longer
        // than a chunk (a u8 per chunk must not overflow).
        let mut data = Vec::new();
        for i in 0..5000u32 {
            data.push(if i % 7 == 0 || (1000..1400).contains(&i) {
                b'\n'
            } else {
                b'x'
            });
        }
        for len in [0, 1, 254, 255, 256, 510, 511, 1300, 4999, 5000] {
            let slice = &data[..len];
            let plain = slice.iter().filter(|&&b| b == b'\n').count();
            assert_eq!(count_newlines(slice), plain, "len {len}");
        }
        assert_eq!(count_newlines(&[b'\n'; 1000]), 1000);
    }
    use regex::bytes::{Regex, RegexBuilder};

    fn block(pattern: &str) -> Regex {
        RegexBuilder::new(pattern).multi_line(true).build().unwrap()
    }

    #[test]
    fn skips_whole_lines_up_to_the_first_hit() {
        let r = block("needle");
        assert_eq!(skippable_prefix(b"a\nb\nc\n", &r, false), (6, 3));
        // The hit is on line 3: lines 1 and 2 are skipped.
        assert_eq!(skippable_prefix(b"a\nb\nx needle\nd\n", &r, false), (4, 2));
        // A hit on the first line: nothing to skip.
        assert_eq!(skippable_prefix(b"needle\nb\n", &r, false), (0, 0));
        // An unfinished last line is never skipped.
        assert_eq!(skippable_prefix(b"a\nb\nnee", &r, false), (4, 2));
        assert_eq!(skippable_prefix(b"no newline", &r, false), (0, 0));
    }

    #[test]
    fn anchors_see_every_line_of_the_block() {
        let r = block("^b$");
        assert_eq!(skippable_prefix(b"a\nb\nc\n", &r, false), (2, 1));
        // A hit spanning lines ("a\nb") is a false hit. Skipping stops
        // at the line where it ends ("b"), which is then checked on its
        // own; "a" before it cannot match alone, so it is skipped.
        let r = block(r"a\sb");
        assert_eq!(skippable_prefix(b"x\na\nb\n", &r, false), (4, 2));
    }

    #[test]
    fn stops_before_invalid_utf8() {
        // `.` matches U+FFFD in the lossily decoded line, not the raw byte.
        let r = block("a.b");
        assert_eq!(skippable_prefix(b"x\ny\na\xffb\nz\n", &r, false), (4, 2));
    }

    #[test]
    fn stops_before_a_crlf_line_only_when_the_pattern_has_a_dollar() {
        let r = block("foo$");
        // Line 2 is "foo\r\n": matched as "foo" per line, so it must not be
        // skipped even though `foo$` does not match "foo\r" in the block.
        assert_eq!(skippable_prefix(b"x\nfoo\r\ny\n", &r, true), (2, 1));
        let r = block("foo");
        assert_eq!(skippable_prefix(b"x\r\ny\r\n", &r, false), (6, 2));
    }

    #[test]
    fn unsafe_patterns_have_no_block_search() {
        for safe in [
            "foo",
            "(?i)foo",
            "^(?:a|b)$",
            r"\bword\b",
            "(?m)^x",
            "(?-i:X)",
            "(?s:.)",
        ] {
            assert!(block_search_is_safe(safe), "{safe}");
        }
        for unsafe_ in [
            r"\Afoo",
            r"foo\z",
            "(?-m)^x",
            "(?i-m)^x",
            "(?-sm:^x)",
            r"(?i)\Ax",
        ] {
            assert!(!block_search_is_safe(unsafe_), "{unsafe_}");
        }
    }
}
