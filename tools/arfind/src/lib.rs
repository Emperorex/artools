pub mod exec;
pub mod owner;
pub mod types;

// Shared with ardisk/argrep; re-exported so `arfind::age::...` and these
// names keep working for callers and tests.
pub use arcommon::age;
pub use arcommon::ignore::{
    DEFAULT_IGNORED_DIRS as DEFAULT_IGNORES, exclude_matcher as build_exclude_matcher,
};

use arcommon::color::ErrPaint;
use arcommon::{
    fs::{device_of, device_of_metadata},
    ignore::{IgnoreStack, is_ignored},
    jobs::{MAX_JOBS, default_jobs},
    walk::{self, Queue},
};
use clap::Parser;
use clap::builder::TypedValueParser as _;
use colored::Colorize;
use crossbeam_channel::{Sender, bounded};
use glob::Pattern;
use ignore::gitignore::Gitignore;
use std::{
    cmp::Ordering as CmpOrdering,
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::SystemTime,
};

/// `--sort` keys. Every key sorts ascending (A→Z, smallest first, oldest
/// first); `--reverse` flips it.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    /// File name only (byte order, case-sensitive), ties broken by path
    Name,
    /// Full path (byte order): each directory's contents stay together
    Path,
    /// Size in bytes, as reported for the entry itself (a symlink's own
    /// size, a directory's entry size, not its contents)
    Size,
    /// Modification time (of a symlink itself, not its target)
    Time,
}

impl SortKey {
    /// Whether this key needs each result's metadata.
    pub fn needs_metadata(self) -> bool {
        matches!(self, SortKey::Size | SortKey::Time)
    }
}

/// CLI arguments
#[derive(Parser, Debug)]
#[command(author, version, about = "Fast parallel find (Rust version)")]
pub struct Args {
    /// Directories (or files) to search, repeatable; the current directory
    /// if none is given.
    #[arg(value_name = "PATH", default_value = ".")]
    pub paths: Vec<String>,

    /// Filename pattern
    #[arg(short, long, default_value = "*")]
    pub name: String,

    /// Case-insensitive pattern matching, for all letters (Ä matches ä),
    /// not only ASCII
    #[arg(short = 'i', long = "case-insensitive")]
    pub case_insensitive: bool,

    /// Number of worker threads
    #[arg(
        short = 'j',
        long,
        default_value_t = default_jobs(),
        value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_JOBS)).map(|v| v as usize)
    )]
    pub jobs: usize,

    /// Maximum recursion depth
    #[arg(long)]
    pub max_depth: Option<usize>,

    /// Don't descend into directories matching this name or glob (e.g.
    /// "vendor", "build*"), matched against the directory's name only, like
    /// argrep's --exclude-dir. The directory itself is still listed; its
    /// contents are not searched. Repeatable; honored even with --no-ignore.
    /// Alias: --ignore.
    #[arg(
        long = "exclude-dir",
        visible_alias = "ignore",
        value_name = "NAME|GLOB"
    )]
    pub exclude_dir: Vec<String>,

    /// Exclude files and directories matching a gitignore-style glob
    /// (repeatable), like ardisk's --exclude: '*.log' matches at any depth,
    /// 'src/gen' or 'target/**' are anchored to PATH, a trailing '/'
    /// matches directories only, and 'dir/**' excludes the contents of dir
    /// but not dir itself. Excluded entries are neither listed nor
    /// searched. Quote patterns to keep the shell from expanding them.
    #[arg(long, value_name = "GLOB")]
    pub exclude: Vec<String>,

    /// Stay on the filesystem of PATH, like find -xdev: directories on
    /// other filesystems, mounts or APFS volumes are listed but not
    /// descended into. Unix only.
    #[arg(short = 'x', long = "one-file-system")]
    pub one_file_system: bool,

    /// Only match entries last modified at least this long ago, e.g. 30d,
    /// 6mo, 1y. Units: s, min, h, d, w, mo (30 days), y (365 days).
    #[arg(long, value_name = "AGE", value_parser = age::parse_age)]
    pub older_than: Option<age::Age>,

    /// Only match entries modified less than this long ago, e.g. 7d, 12h.
    /// Together with --older-than it selects a window.
    #[arg(long, value_name = "AGE", value_parser = age::parse_age)]
    pub newer_than: Option<age::Age>,

    /// Do not respect .gitignore / .ignore files (search everything)
    #[arg(long = "no-ignore")]
    pub no_ignore: bool,

    /// Filter by entry kind: f (file), d (directory), or l (symlink)
    #[arg(short = 't', long)]
    pub file_type: Option<String>,

    /// Only match files of this built-in type (e.g. rust, python, markdown);
    /// the same names and globs as argrep's --type. Repeatable: a file of
    /// ANY selected type matches. OR'ed with --extension, AND'ed with
    /// --name. Directories are not listed while it is active (they are
    /// still searched).
    #[arg(long = "type", value_name = "NAME", value_parser = types::type_name_parser)]
    pub types: Vec<String>,

    /// Skip files of this built-in type; wins over --type and --extension.
    /// Repeatable. Never hides directories.
    #[arg(long = "type-not", value_name = "NAME", value_parser = types::type_name_parser)]
    pub type_not: Vec<String>,

    /// List the built-in types for --type/--type-not with their globs, one
    /// per line (`rust: *.rs`), and exit. The same list as argrep
    /// --type-list. Takes no PATH and can't be combined with other options:
    /// it lists, it doesn't search.
    #[arg(long = "type-list", exclusive = true)]
    pub type_list: bool,

    /// Print the manual page in roff format and exit. Used when a release
    /// is built: `arfind --generate-man > arfind.1`.
    #[arg(long = "generate-man", hide = true, exclusive = true)]
    pub generate_man: bool,

    /// Only match files with this extension, e.g. rs, .md, tar.gz
    /// (case-insensitive). Repeatable; OR'ed with --type.
    #[arg(long, value_name = "EXT", value_parser = types::extension_parser)]
    pub extension: Vec<String>,

    /// Only match entries owned by this user: a name or a numeric uid, like
    /// find -user. Repeatable (any of them); prefix with ! to exclude, e.g.
    /// --owner '!root' (quote the ! from the shell). AND'ed with --group.
    /// Names are resolved once, at start; an unknown name is an error.
    /// Unix only.
    #[cfg(unix)]
    #[arg(long, visible_alias = "user", value_name = "USER", value_parser = owner::owner_parser)]
    pub owner: Vec<owner::IdSpec>,

    /// Only match entries whose group is this group: a name or a numeric
    /// gid, like find -group. Repeatable (any of them); prefix with ! to
    /// exclude. AND'ed with --owner. Unix only.
    #[cfg(unix)]
    #[arg(long, value_name = "GROUP", value_parser = owner::group_parser)]
    pub group: Vec<owner::IdSpec>,

    /// Include hidden files and directories (names starting with `.`)
    #[arg(short = 'H', long)]
    pub hidden: bool,

    /// Print scan statistics and each error on stderr
    #[arg(short, long)]
    pub debug: bool,

    /// Filter by file size: N or +N (larger than), -N (smaller than).
    /// Supported units: B, KB, MB, GB, TB. Examples: 100MB, +100MB, -1KB
    #[arg(long, allow_hyphen_values = true)]
    pub size: Option<String>,

    /// Only match empty files (size 0) or empty directories (no children)
    #[arg(short = 'e', long)]
    pub empty: bool,

    /// Print only the total count of matches instead of paths
    #[arg(short = 'c', long)]
    pub count: bool,

    /// End each path with a NUL byte instead of a newline and print it
    /// exactly as stored (no escaping, no color)
    /// `arfind . --name '*.log' -0 | xargs -0 rm`. Pairs with argrep -0.
    #[arg(
        short = '0',
        long = "print0",
        conflicts_with_all = ["count", "exec", "exec_batch", "execdir", "dry_run"]
    )]
    pub print0: bool,

    /// When to use colors: auto (only where the output goes to a terminal),
    /// always (e.g. for `less -R`), or never. Decided separately for
    /// results on stdout and messages on stderr, so `2>err.log` gets no
    /// color codes. With auto, NO_COLOR turns colors off and
    /// CLICOLOR_FORCE=1 turns them on. -0, --count and --dry-run
    /// output are never colored.
    #[arg(
        long,
        alias = "colour",
        value_name = "WHEN",
        value_enum,
        default_value_t = arcommon::color::ColorChoice::Auto
    )]
    pub color: arcommon::color::ColorChoice,

    /// Run a command once for each result instead of printing it, like
    /// find -exec. Everything after --exec up to a ';' argument (or
    /// the end of the line) is the command. Placeholders: {} path, {/} file
    /// name, {//} parent directory, {.} path without extension, {/.} file
    /// name without extension; without any, the path is appended. No shell
    /// is involved, so file names are never interpreted. The search
    /// finishes before the first command runs; commands run one at a time,
    /// in path order.
    #[arg(
        long,
        value_name = "CMD",
        num_args = 1..,
        allow_hyphen_values = true,
        value_terminator = ";",
        conflicts_with_all = ["count", "exec_batch", "execdir"]
    )]
    pub exec: Option<Vec<String>>,

    /// Like --exec, but run each command from the result's own directory
    /// with ./NAME as the path, like find -execdir. Safer when others can
    /// write to the tree: a parent directory swapped for a symlink after
    /// the search is detected and that file is skipped instead of acted
    /// on outside the tree. The program is resolved to an absolute path
    /// up front, and a PATH with relative entries is refused.
    #[arg(
        long,
        value_name = "CMD",
        num_args = 1..,
        allow_hyphen_values = true,
        value_terminator = ";",
        conflicts_with_all = ["count", "exec_batch"]
    )]
    pub execdir: Option<Vec<String>>,

    /// Run a command once with all results as arguments, like
    /// find -exec ... + (split into several runs if the list is very long).
    /// '{}' as a whole argument marks where the paths go; otherwise they are
    /// appended. Nothing runs when there are no results.
    #[arg(
        short = 'X',
        long = "exec-batch",
        value_name = "CMD",
        num_args = 1..,
        allow_hyphen_values = true,
        value_terminator = ";",
        conflicts_with_all = ["count", "execdir"]
    )]
    pub exec_batch: Option<Vec<String>>,

    /// With --exec/--exec-batch/--execdir: print the commands that would
    /// run (shell quoted) instead of running them.
    #[arg(long)]
    pub dry_run: bool,

    /// Sort results by name, path, size or time (ascending: A-Z, smallest
    /// first, oldest first) instead of printing them in traversal order.
    /// Output starts once the search is complete. Ties are broken by path,
    /// so the order is the same on every run. Also sets the order in which
    /// --exec/--execdir run and -X passes paths.
    #[arg(long, value_name = "KEY", value_enum, conflicts_with = "count")]
    pub sort: Option<SortKey>,

    /// With --sort: reverse the order (Z-A, largest first, newest first).
    #[arg(long, requires = "sort")]
    pub reverse: bool,
}

/// What a directory needs to know about the search root it was found
/// under. Shared by every task below one root; with several roots
/// (`arfind src tests`), each has its own.
#[derive(Debug, Default)]
pub struct Root {
    /// `--exclude`, anchored at this root (a pattern with a `/` is relative
    /// to the root it is matched under). See [`build_exclude_matcher`].
    pub exclude: Option<Gitignore>,
    /// `-x`: this root's device, which every directory entered must share.
    pub dev: Option<u64>,
}

/// Task sent to workers
pub struct Task {
    pub path: PathBuf,
    pub depth: usize,
    /// Accumulated .gitignore/.ignore matchers from the root down to this
    /// directory's parent, in order (deepest = highest priority, mirroring
    /// git's own precedence for nested ignore files).
    pub ignore_stack: IgnoreStack,
    /// The search root this directory was found under.
    pub root: Arc<Root>,
}

impl std::fmt::Debug for Task {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Task")
            .field("path", &self.path)
            .field("depth", &self.depth)
            .field("ignore_stack_len", &self.ignore_stack.len())
            .finish()
    }
}

/// Size filter with optional lower and upper bounds (in bytes).
/// Mirrors find's +N (greater than) and -N (less than) semantics.
pub struct SizeFilter {
    pub min: Option<u64>, // +N  → size > N
    pub max: Option<u64>, // -N  → size < N
}

/// Shared configuration and filters for the search
pub struct SearchConfig {
    pub pattern: Pattern,
    pub ignore_dirs: HashSet<String>,
    pub max_depth: Option<usize>,
    pub file_type: Option<String>,
    pub hidden: bool,
    pub debug: bool,
    pub size_filter: Option<SizeFilter>,
    pub empty_only: bool,
    /// `-i`: `pattern` should come from [`case_insensitive_pattern`], so
    /// that letters outside ASCII match in any case too.
    pub case_insensitive: bool,
    pub respect_gitignore: bool,
    /// `--exclude-dir` entries containing glob metacharacters; plain names
    /// live in `ignore_dirs`. Like `ignore_dirs`, a matching directory is
    /// listed but not descended into.
    pub ignore_dir_patterns: Vec<Pattern>,
    /// `--exclude`: gitignore-style patterns, anchored at each search root
    /// (see [`Root`]); a matching entry is neither listed nor searched.
    /// Checked up front with [`build_exclude_matcher`] by `main`.
    pub exclude: Vec<String>,
    /// `-x` / `--one-file-system`: don't descend into directories on a
    /// different device than the search root (they are still listed).
    pub one_file_system: bool,
    /// `--older-than` / `--newer-than`: modification-time test for every
    /// listed entry. Never stops traversal.
    pub mtime: age::MtimeFilter,
    /// `--type`, `--type-not`, `--extension`.
    pub name_kind: types::NameKindFilter,
    /// Attach each result's own metadata (lstat) to its [`MatchResult`],
    /// for `--sort size`/`--sort time`. Fetched by the workers, reusing the
    /// metadata the filters already read.
    pub collect_metadata: bool,
    /// `--owner` / `--group`: the entry's own uid/gid (a symlink's, not its
    /// target's, as with --size). Never stops traversal.
    pub ownership: owner::Ownership,
}

impl SearchConfig {
    /// A configuration that matches everything under the defaults (`*`,
    /// built-in ignores, hidden entries skipped, `.gitignore` respected).
    /// Convenient for library users and tests; adjust fields as needed.
    pub fn new(pattern: Pattern) -> Self {
        SearchConfig {
            pattern,
            ignore_dirs: DEFAULT_IGNORES.iter().map(|s| s.to_string()).collect(),
            max_depth: None,
            file_type: None,
            hidden: false,
            debug: false,
            size_filter: None,
            empty_only: false,
            case_insensitive: false,
            respect_gitignore: true,
            ignore_dir_patterns: Vec::new(),
            exclude: Vec::new(),
            one_file_system: false,
            mtime: age::MtimeFilter::default(),
            name_kind: types::NameKindFilter::default(),
            collect_metadata: false,
            ownership: owner::Ownership::default(),
        }
    }
}

/// Shared atomic counters for runtime statistics
#[derive(Clone)]
pub struct SearchStats {
    pub total_files: Arc<AtomicUsize>,
    pub total_dirs: Arc<AtomicUsize>,
    pub matched_count: Arc<AtomicUsize>,
    /// Directories that could not be listed, and entries whose details a
    /// filter or sort needed but could not be read: results may be missing
    /// for these, so `main` reports them and exits 1.
    pub read_errors: Arc<AtomicUsize>,
}

impl SearchStats {
    pub fn new() -> Self {
        Self {
            total_files: Arc::new(AtomicUsize::new(0)),
            total_dirs: Arc::new(AtomicUsize::new(0)),
            matched_count: Arc::new(AtomicUsize::new(0)),
            read_errors: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Counts one read failure, printing it with `--debug`.
    fn read_error(&self, config: &SearchConfig, path: &Path, err: &std::io::Error) {
        self.read_errors.fetch_add(1, Ordering::Relaxed);
        if config.debug {
            arcommon::fs::print_read_error("arfind", path, err);
        }
    }
}

/// An entry's metadata (`lstat`), read the first time a filter or sort asks
/// and reused after that, whether or not the read worked. A failure is
/// counted once (see [`SearchStats::read_errors`]); the entry then passes
/// no test that needs metadata.
struct LazyMetadata<'a> {
    entry: &'a fs::DirEntry,
    value: Option<Option<fs::Metadata>>,
}

impl<'a> LazyMetadata<'a> {
    fn new(entry: &'a fs::DirEntry) -> Self {
        Self { entry, value: None }
    }

    fn get(&mut self, config: &SearchConfig, stats: &SearchStats) -> Option<&fs::Metadata> {
        let entry = self.entry;
        self.value
            .get_or_insert_with(|| match entry.metadata() {
                Ok(metadata) => Some(metadata),
                Err(err) => {
                    stats.read_error(config, &entry.path(), &err);
                    None
                }
            })
            .as_ref()
    }

    /// What was read so far, without reading.
    fn fetched(&self) -> Option<&fs::Metadata> {
        self.value.as_ref().and_then(Option::as_ref)
    }
}

impl Default for SearchStats {
    fn default() -> Self {
        Self::new()
    }
}

/// What kind of entry a result is, as the directory listing reports it
/// (a symlink is a symlink, whatever it points to). Decides its color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Fifo,
    Socket,
    BlockDevice,
    CharDevice,
    /// Anything else the platform reports.
    Other,
}

impl EntryKind {
    /// The kind of an entry from its (not followed) file type.
    pub fn of(file_type: fs::FileType) -> Self {
        if file_type.is_symlink() {
            return EntryKind::Symlink;
        }
        if file_type.is_dir() {
            return EntryKind::Dir;
        }
        if file_type.is_file() {
            return EntryKind::File;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if file_type.is_fifo() {
                return EntryKind::Fifo;
            }
            if file_type.is_socket() {
                return EntryKind::Socket;
            }
            if file_type.is_block_device() {
                return EntryKind::BlockDevice;
            }
            if file_type.is_char_device() {
                return EntryKind::CharDevice;
            }
        }
        EntryKind::Other
    }

    /// `text` in this kind's color, the defaults of GNU `ls --color`
    /// (dircolors): directories bold blue, symlinks bold cyan, FIFOs
    /// yellow, sockets bold magenta, devices bold yellow, regular files
    /// uncolored. Whether color is shown at all follows `--color` for
    /// stdout (see `arcommon::color`).
    ///
    /// Takes the text by value so it is wrapped, not copied: this runs for
    /// every printed result.
    pub fn paint(self, text: String) -> colored::ColoredString {
        let text = colored::ColoredString::from(text);
        match self {
            EntryKind::Dir => text.blue().bold(),
            EntryKind::Symlink => text.cyan().bold(),
            EntryKind::Fifo => text.yellow(),
            EntryKind::Socket => text.magenta().bold(),
            EntryKind::BlockDevice | EntryKind::CharDevice => text.yellow().bold(),
            EntryKind::File | EntryKind::Other => text,
        }
    }
}

/// Output item representing a match with its type metadata
pub struct MatchResult {
    pub path: PathBuf,
    /// The entry's kind; a symlink is `Symlink` even if it points to a
    /// directory.
    pub kind: EntryKind,
    /// The entry's own size and modification time (not following a
    /// symlink), for `--sort`. Only set when
    /// [`SearchConfig::collect_metadata`] is on, and `None` if they could
    /// not be read (e.g. the entry vanished). Just these two values rather
    /// than the whole `fs::Metadata` (176 bytes on Linux): every result
    /// crosses a channel and sorted results are held in memory.
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
}

impl MatchResult {
    /// A result for `path`, carrying size and mtime from `metadata` when
    /// `keep` is set.
    fn new(path: PathBuf, kind: EntryKind, metadata: Option<&fs::Metadata>, keep: bool) -> Self {
        let metadata = metadata.filter(|_| keep);
        MatchResult {
            path,
            kind,
            size: metadata.map(|m| m.len()),
            modified: metadata.and_then(|m| m.modified().ok()),
        }
    }

    /// Whether this result is a directory (not a symlink to one).
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }

    /// The path as printed to a terminal: control characters escaped (see
    /// [`arcommon::display_path`]), colored by kind.
    pub fn display(&self) -> colored::ColoredString {
        self.kind.paint(arcommon::display_path(&self.path))
    }
}

/// Orders paths the way `Path::cmp` does (component by component), for the
/// clean absolute paths arfind reports, but as one byte scan: with the
/// separator ranked below every other byte, byte order and component order
/// agree (`/a/x` < `/a-b` < `/a.b/c`, as `a` < `a-b` < `a.b`).
/// `Path::cmp` re-parses both paths into components on every call, which
/// dominated `--sort` time on large trees.
pub fn path_order(a: &Path, b: &Path) -> CmpOrdering {
    let x = a.as_os_str().as_encoded_bytes();
    let y = b.as_os_str().as_encoded_bytes();
    let same = x.iter().zip(y).take_while(|(p, q)| p == q).count();
    let rank = |c: u8| {
        if std::path::is_separator(char::from(c)) {
            0
        } else {
            u16::from(c) + 1
        }
    };
    match (x.get(same), y.get(same)) {
        (Some(&p), Some(&q)) => rank(p).cmp(&rank(q)),
        _ => x.len().cmp(&y.len()),
    }
}

/// Sorts results for `--sort`. Every key is ascending, `reverse` flips it.
/// Ties, and entries of equal key, are ordered by path (always ascending),
/// so the output is deterministic despite the parallel walk. Entries whose
/// size or time could not be read sort last in either direction.
pub fn sort_results(results: &mut Vec<MatchResult>, key: SortKey, reverse: bool) {
    fn by<T: Ord>(a: Option<T>, b: Option<T>, reverse: bool) -> CmpOrdering {
        match (a, b) {
            (Some(a), Some(b)) if reverse => b.cmp(&a),
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(_), None) => CmpOrdering::Less,
            (None, Some(_)) => CmpOrdering::Greater,
            (None, None) => CmpOrdering::Equal,
        }
    }
    match key {
        SortKey::Path => {
            if reverse {
                results.sort_unstable_by(|a, b| path_order(&b.path, &a.path));
            } else {
                results.sort_unstable_by(|a, b| path_order(&a.path, &b.path));
            }
        }
        SortKey::Name => {
            // Where each file name starts in its path, found once per entry
            // rather than by re-parsing both paths in every comparison.
            let mut keyed: Vec<(Option<usize>, MatchResult)> = std::mem::take(results)
                .into_iter()
                .map(|m| {
                    let start = m
                        .path
                        .file_name()
                        .map(|n| m.path.as_os_str().len() - n.len());
                    (start, m)
                })
                .collect();
            fn name((start, m): &(Option<usize>, MatchResult)) -> Option<&[u8]> {
                start.map(|s| &m.path.as_os_str().as_encoded_bytes()[s..])
            }
            keyed.sort_by(|a, b| {
                by(name(a), name(b), reverse).then_with(|| path_order(&a.1.path, &b.1.path))
            });
            results.extend(keyed.into_iter().map(|(_, m)| m));
        }
        SortKey::Size => results
            .sort_by(|a, b| by(a.size, b.size, reverse).then_with(|| path_order(&a.path, &b.path))),
        SortKey::Time => results.sort_by(|a, b| {
            by(a.modified, b.modified, reverse).then_with(|| path_order(&a.path, &b.path))
        }),
    }
}

/// Extracts the name `find`'s `-name` test would compare the root against.
/// Unlike `Path::file_name()` — which returns `None` for `.` and `..`,
/// since it only reports "normal" components — this treats them as valid
/// names in their own right, mirroring POSIX `basename` semantics. `find`
/// never canonicalizes its starting argument before testing it, which is
/// exactly why `find . -name .` matches: the argument's own name really is
/// ".". If arfind canonicalized first, "." would resolve to the real
/// directory name (e.g. "arfind") and the comparison would silently fail.
/// Folds `s` for case-insensitive matching: each character lowercased on
/// its own (a simple, one-to-one mapping, as `find -iname` uses: a `?` in
/// the pattern still stands for one character), and final sigma (ς) as σ.
/// The glob library folds only ASCII letters, so with `-i` both the
/// `--name` pattern (see [`case_insensitive_pattern`]) and each name are
/// folded with this first.
pub fn fold_case(s: &str) -> std::borrow::Cow<'_, str> {
    if s.is_ascii() {
        // The glob library folds ASCII itself.
        return std::borrow::Cow::Borrowed(s);
    }
    s.chars()
        .map(|c| {
            let mut lower = c.to_lowercase();
            match (lower.next(), lower.next()) {
                (Some('ς'), None) => 'σ',
                (Some(l), None) => l,
                // Lowercase is several characters (İ): kept as it is.
                _ => c,
            }
        })
        .collect::<String>()
        .into()
}

/// The `--name` pattern for `-i`: folded (see [`fold_case`]) so that it
/// matches folded names. Pass it as [`SearchConfig::pattern`] when setting
/// [`SearchConfig::case_insensitive`].
pub fn case_insensitive_pattern(pattern: &str) -> Result<Pattern, glob::PatternError> {
    Pattern::new(&fold_case(pattern))
}

/// Whether `name` matches the `--name` pattern, with `-i` for any letter.
fn name_matches(config: &SearchConfig, name: &str, options: glob::MatchOptions) -> bool {
    if config.case_insensitive {
        config.pattern.matches_with(&fold_case(name), options)
    } else {
        config.pattern.matches_with(name, options)
    }
}

fn root_match_name(original_root: &Path) -> Option<String> {
    use std::path::Component;
    match original_root.components().next_back() {
        Some(Component::Normal(s)) => Some(s.to_string_lossy().into_owned()),
        Some(Component::CurDir) => Some(".".to_string()),
        Some(Component::ParentDir) => Some("..".to_string()),
        Some(Component::RootDir) => Some("/".to_string()),
        _ => None,
    }
}

/// Tests the search root itself against the same criteria used for
/// descendants in `scan_directory`. Without this, `arfind foo --name foo`
/// would only ever inspect `foo`'s *children* and could never report `foo`
/// itself, even though it's a perfectly valid candidate — mirroring how
/// `find foo -name foo` also matches the starting point.
///
/// Takes both the resolved `canonical_root` (used for metadata and as the
/// reported match path, so output stays consistent with the rest of the
/// tool) and the `original_root` exactly as given on the command line
/// (used only to compute the name tested against `--name`) — see
/// `root_match_name` for why these must be kept separate.
///
/// The root is also counted in `stats` (`total_dirs`/`total_files`) the same
/// way `scan_directory` counts every entry it examines — independent of
/// whether it ends up matching. Both counters share one meaning: "examined
/// as a search candidate," not "had its contents read" (a directory beyond
/// `--max-depth` is still counted here or in `scan_directory`'s entry loop,
/// even though its own contents are never scanned).
///
/// Unlike descendants, the root is never skipped for being "hidden": the
/// user named it explicitly on the command line, so `--hidden` doesn't come
/// into play here (matching `find`'s treatment of explicit start points).
fn check_root(
    canonical_root: &Path,
    original_root: &Path,
    config: &SearchConfig,
    stats: &SearchStats,
) -> Option<MatchResult> {
    let metadata = fs::symlink_metadata(canonical_root).ok()?;
    let is_symlink = metadata.file_type().is_symlink();
    // symlink_metadata reports the link itself; resolve through it for
    // is_dir() the same way read_dir's per-entry file_type() would.
    let is_dir = if is_symlink {
        fs::metadata(canonical_root)
            .map(|m| m.is_dir())
            .unwrap_or(false)
    } else {
        metadata.is_dir()
    };

    if is_dir {
        stats.total_dirs.fetch_add(1, Ordering::Relaxed);
    } else {
        stats.total_files.fetch_add(1, Ordering::Relaxed);
    }

    let file_name = root_match_name(original_root)?;

    let match_options = glob::MatchOptions {
        case_sensitive: !config.case_insensitive,
        require_literal_separator: false,
        require_literal_leading_dot: false,
    };

    if !name_matches(config, &file_name, match_options) {
        return None;
    }

    if let Some(t) = &config.file_type {
        let type_matches = (t == "f" && !is_dir && !is_symlink)
            || (t == "d" && is_dir)
            || (t == "l" && is_symlink);
        if !type_matches {
            return None;
        }
    }

    // Like the entries below, the root is tested by its own name.
    if !config.name_kind.matches(&file_name, is_dir) {
        return None;
    }

    if config.empty_only {
        let is_empty = if is_dir {
            fs::read_dir(canonical_root)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false)
        } else {
            metadata.len() == 0
        };
        if !is_empty {
            return None;
        }
    }

    if !is_dir
        && !is_symlink
        && let Some(filter) = &config.size_filter
    {
        let len = metadata.len();
        let size_ok =
            filter.min.is_none_or(|min| len > min) && filter.max.is_none_or(|max| len < max);
        if !size_ok {
            return None;
        }
    }

    if !config.mtime.matches(metadata.modified().ok()) {
        return None;
    }

    if !config.ownership.matches(Some(&metadata)) {
        return None;
    }

    // The root is normally canonical, so not a symlink; if it still is
    // one to a directory, it is listed as the directory it was searched as.
    let kind = if is_dir {
        EntryKind::Dir
    } else {
        EntryKind::of(metadata.file_type())
    };
    Some(MatchResult::new(
        canonical_root.to_path_buf(),
        kind,
        Some(&metadata),
        config.collect_metadata,
    ))
}

/// Searches every root in `roots`, as given on the command line, with one
/// shared pool of `workers` threads, calling `on_match` for each result as
/// it is found.
pub fn parallel_find(
    roots: impl IntoIterator<Item = PathBuf>,
    workers: usize,
    config: Arc<SearchConfig>,
    stats: SearchStats,
    on_match: impl Fn(MatchResult) + Send + 'static,
) {
    // Results are printed while the walk is still running. They travel in
    // batches (see `Batch`) over a bounded channel, so workers wait for a
    // printer that has fallen behind (e.g. `| less`) instead of holding
    // every result in memory.
    let (output_tx, output_rx) =
        bounded::<Vec<MatchResult>>(walk::RESULT_BUFFER / walk::RESULT_BATCH);
    let printer = thread::spawn(move || {
        for batch in output_rx {
            for item in batch {
                on_match(item);
            }
        }
    });

    let root_tasks = start(roots, &config, &stats, |result| {
        let _ = output_tx.send(vec![result]);
    });

    walk::for_each(root_tasks, workers, |task, queue| {
        let mut found = Found::Send(Batch {
            tx: &output_tx,
            items: Vec::new(),
        });
        scan_directory_to(task, &config, queue, &mut found, &stats);
    });

    drop(output_tx);
    printer.join().unwrap();
}

/// Counts the entries [`parallel_find`] would report, without reporting
/// them: for `--count`. No result is built or sent anywhere; each worker
/// counts in a local variable, and the counts are added up at the end.
/// `stats.matched_count` is set to the total too.
pub fn parallel_count(
    roots: impl IntoIterator<Item = PathBuf>,
    workers: usize,
    config: Arc<SearchConfig>,
    stats: SearchStats,
) -> usize {
    let mut roots_matched = 0;
    let root_tasks = start(roots, &config, &stats, |_| roots_matched += 1);
    let per_worker = walk::run(
        root_tasks,
        workers,
        || 0usize,
        |count, task, queue| {
            let mut found = Found::Count(count);
            scan_directory_to(task, &config, queue, &mut found, &stats);
        },
    );
    let below = per_worker.into_iter().sum::<usize>();
    stats.matched_count.fetch_add(below, Ordering::Relaxed);
    roots_matched + below
}

/// Checks each root as a candidate itself (passing a match to `on_root`
/// and counting it in `stats.matched_count`), and returns the tasks that
/// walk them.
fn start(
    roots: impl IntoIterator<Item = PathBuf>,
    config: &SearchConfig,
    stats: &SearchStats,
    mut on_root: impl FnMut(MatchResult),
) -> Vec<Task> {
    let mut root_tasks = Vec::new();
    for root in roots {
        // Resolve symlinks and relative components (e.g. "." or "..") to a
        // real absolute path for traversal and for the paths reported in
        // output, but keep the original `root` argument around too, exactly
        // as given. `find`'s `-name` test against the starting point uses
        // that argument's own literal name, and canonicalizing loses it
        // (see `root_match_name`).
        let canonical_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());

        if let Some(result) = check_root(&canonical_root, &root, config, stats) {
            stats.matched_count.fetch_add(1, Ordering::Relaxed);
            on_root(result);
        }

        let context = Root {
            // `main` has already rejected invalid patterns, so building
            // cannot fail here.
            exclude: build_exclude_matcher(&canonical_root, &config.exclude)
                .ok()
                .flatten(),
            // --one-file-system: everything is compared with the root's device.
            dev: if config.one_file_system {
                device_of(&canonical_root)
            } else {
                None
            },
        };
        root_tasks.push(Task {
            path: canonical_root,
            depth: 0,
            ignore_stack: Arc::new(Vec::new()),
            root: Arc::new(context),
        });
    }
    root_tasks
}

/// The results of one directory on their way to the printer: sent when the
/// directory is done (on drop, whatever way `scan_directory` returns), or
/// every [`walk::RESULT_BATCH`] results in a big one. One channel message
/// per batch rather than per result.
struct Batch<'a> {
    tx: &'a Sender<Vec<MatchResult>>,
    items: Vec<MatchResult>,
}

impl Batch<'_> {
    fn push(&mut self, item: MatchResult) {
        self.items.push(item);
        if self.items.len() >= walk::RESULT_BATCH {
            self.send();
        }
    }

    fn send(&mut self) {
        if !self.items.is_empty() {
            let _ = self.tx.send(std::mem::take(&mut self.items));
        }
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        self.send();
    }
}

/// What `scan_directory_to` does with a match.
enum Found<'a> {
    /// Builds its result and sends it to the printer.
    Send(Batch<'a>),
    /// Only counts it (`--count`): no path is copied, nothing is sent.
    Count(&'a mut usize),
}

pub fn scan_directory(
    task: Task,
    config: &SearchConfig,
    queue: &Queue<Task>,
    output_tx: &Sender<Vec<MatchResult>>,
    stats: &SearchStats,
) {
    let mut found = Found::Send(Batch {
        tx: output_tx,
        items: Vec::new(),
    });
    scan_directory_to(task, config, queue, &mut found, stats);
}

fn scan_directory_to(
    task: Task,
    config: &SearchConfig,
    queue: &Queue<Task>,
    found: &mut Found,
    stats: &SearchStats,
) {
    // `--max-depth N` follows `find`'s semantics: depth 0 is the root itself
    // (already tested by `check_root`, before this function is ever called),
    // depth 1 is the root's direct children, depth 2 their children, and so
    // on. `task.depth` is the depth of the directory *being scanned*, so once
    // it has reached the limit, its contents are one level too deep to
    // report and must not be examined at all — not read, not matched, and
    // not recursed into.
    if config
        .max_depth
        .is_some_and(|max_depth| task.depth >= max_depth)
    {
        return;
    }

    // Note: this directory itself is not counted here. It was already
    // counted in `stats.total_dirs` either by `check_root` (if it's the
    // search root) or by the entries loop of the parent directory that
    // discovered it (see the `is_dir` branch below) — both count a
    // directory the moment it's examined as a candidate, not when its
    // contents get read.

    // Computed once per directory (not per-entry) since it's constant for the
    // whole search.
    let match_options = glob::MatchOptions {
        case_sensitive: !config.case_insensitive,
        require_literal_separator: false,
        require_literal_leading_dot: false,
    };

    // A directory that can't be listed, and any entry that fails while it
    // is listed, counts as unreadable (see SearchStats::read_errors).
    let entries = match arcommon::fs::read_dir_entries(&task.path, |err| {
        stats.read_error(config, &task.path, &err)
    }) {
        Ok(entries) => entries,
        Err(err) => {
            stats.read_error(config, &task.path, &err);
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
            arcommon::ignore::stack_for_dir(&task.ignore_stack, &task.path, |name| {
                entries.iter().any(|e| e.file_name() == name)
            });
        if config.debug {
            for err in errors {
                eprintln!("{}", format!("arfind: {}", err).err_red());
            }
        }
        stack
    } else {
        Arc::clone(&task.ignore_stack)
    };

    // Subdirectories are queued together after the listing: one step
    // under the queue's lock instead of one per subdirectory.
    let mut subdirs = Vec::new();
    for entry in entries {
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };

        let is_symlink = file_type.is_symlink();
        let is_dir = file_type.is_dir();

        let os_file_name = entry.file_name();
        let file_name = os_file_name.to_string_lossy();

        if !config.hidden && file_name.starts_with('.') {
            continue;
        }

        let entry_path = entry.path();

        // --exclude: independent of .gitignore handling, so it also applies
        // with --no-ignore. Matched on the entry's own path only: for
        // `target/**`, `target` itself is still listed and entered.
        if let Some(exclude) = &task.root.exclude
            && exclude.matched(&entry_path, is_dir).is_ignore()
        {
            continue;
        }

        if config.respect_gitignore && is_ignored(&ignore_stack, &entry_path, is_dir) {
            continue;
        }

        if !is_dir {
            stats.total_files.fetch_add(1, Ordering::Relaxed);
        } else {
            // Counted here, at discovery, not when (or whether) we later
            // read its contents — see the note above `scan_directory`'s
            // max-depth check. A directory beyond `--max-depth` still gets
            // counted: it was genuinely examined as a candidate.
            stats.total_dirs.fetch_add(1, Ordering::Relaxed);
        }

        if name_matches(config, &file_name, match_options) {
            let type_matches = match &config.file_type {
                Some(t) => {
                    (t == "f" && !is_dir && !is_symlink)
                        || (t == "d" && is_dir)
                        || (t == "l" && is_symlink)
                }
                None => true,
            } && config.name_kind.matches(&file_name, is_dir);

            if type_matches {
                // Metadata is only fetched lazily, at most once per entry, and
                // reused by every check below.
                let mut metadata = LazyMetadata::new(&entry);

                // --empty: only pay the extra syscall (read_dir/metadata) when
                // the flag is actually set; previously this ran unconditionally
                // for every matched entry.
                if config.empty_only {
                    let is_empty = if is_dir {
                        // A directory is empty if it has no children
                        fs::read_dir(&entry_path)
                            .map(|mut d| d.next().is_none())
                            .unwrap_or(false)
                    } else {
                        metadata.get(config, stats).is_some_and(|m| m.len() == 0)
                    };

                    if !is_empty {
                        continue;
                    }
                }

                // --size: apply size filter to files only (dirs have no single size)
                let size_ok = if !is_dir && !is_symlink {
                    match &config.size_filter {
                        Some(f) => {
                            let len = metadata.get(config, stats).map_or(0, |m| m.len());
                            f.min.is_none_or(|min| len > min) && f.max.is_none_or(|max| len < max)
                        }
                        None => true,
                    }
                } else {
                    true // size filter does not apply to directories or symlinks
                };

                // --older-than / --newer-than: the entry's own mtime (a
                // symlink's, not its target's, like find without -L).
                let age_ok = !config.mtime.is_active() || {
                    let modified = metadata.get(config, stats).and_then(|m| m.modified().ok());
                    config.mtime.matches(modified)
                };

                // --owner / --group: the entry's own uid/gid, from the same
                // lstat as the filters above (fetched only if none of them
                // needed it).
                let owner_ok = !config.ownership.is_active()
                    || (size_ok && age_ok && {
                        config.ownership.matches(metadata.get(config, stats))
                    });

                if size_ok && age_ok && owner_ok {
                    match found {
                        Found::Count(count) => **count += 1,
                        Found::Send(batch) => {
                            stats.matched_count.fetch_add(1, Ordering::Relaxed);
                            // --sort size/time: read here, in the workers,
                            // and reuse what the filters above already
                            // fetched. DirEntry::metadata does not follow
                            // symlinks.
                            if config.collect_metadata {
                                metadata.get(config, stats);
                            }
                            batch.push(MatchResult::new(
                                entry_path.clone(),
                                EntryKind::of(file_type),
                                metadata.fetched(),
                                config.collect_metadata,
                            ));
                        }
                    }
                }
            }
        }

        if is_dir && !is_symlink {
            if config.ignore_dirs.contains(file_name.as_ref())
                || config
                    .ignore_dir_patterns
                    .iter()
                    .any(|p| p.matches(&file_name))
            {
                continue;
            }

            // -x: a directory on another device is a mount point (or another
            // APFS volume). It was listed above like any directory; it is
            // just not entered, as with find -xdev.
            if let Some(dev) = task.root.dev
                && LazyMetadata::new(&entry)
                    .get(config, stats)
                    .and_then(device_of_metadata)
                    != Some(dev)
            {
                if config.debug {
                    eprintln!(
                        "{}",
                        format!(
                            "arfind: {}: on another filesystem, not descending (--one-file-system)",
                            arcommon::display_path(&entry_path)
                        )
                        .err_yellow()
                    );
                }
                continue;
            }

            if config.max_depth.is_none_or(|d| task.depth < d) {
                subdirs.push(Task {
                    path: entry_path,
                    depth: task.depth + 1,
                    ignore_stack: Arc::clone(&ignore_stack),
                    root: Arc::clone(&task.root),
                });
            }
        }
    }
    queue.push_all(subdirs);
}

#[cfg(test)]
mod tests {
    use super::{
        Args, EntryKind, MatchResult, SortKey, default_jobs, path_order, root_match_name,
        sort_results,
    };
    use clap::Parser;
    use std::path::{Path, PathBuf};

    // ── --sort ───────────────────────────────────────────────────────────────

    #[test]
    fn sort_flags_parse() {
        let a = Args::try_parse_from(["arfind", ".", "--sort", "size", "--reverse"]).unwrap();
        assert_eq!(a.sort, Some(SortKey::Size));
        assert!(a.reverse);
        for (v, k) in [
            ("name", SortKey::Name),
            ("path", SortKey::Path),
            ("time", SortKey::Time),
        ] {
            let a = Args::try_parse_from(["arfind", ".", "--sort", v]).unwrap();
            assert_eq!(a.sort, Some(k));
            assert!(!a.reverse);
        }
        assert!(Args::try_parse_from(["arfind", ".", "--sort", "mtime"]).is_err());
        assert!(Args::try_parse_from(["arfind", ".", "--reverse"]).is_err());
        assert!(Args::try_parse_from(["arfind", ".", "--sort", "name", "-c"]).is_err());
        // Works with -0 and the exec options.
        assert!(Args::try_parse_from(["arfind", ".", "--sort", "name", "-0"]).is_ok());
        assert!(Args::try_parse_from(["arfind", ".", "--sort", "time", "--exec", "echo"]).is_ok());
    }

    #[test]
    fn only_size_and_time_need_metadata() {
        assert!(SortKey::Size.needs_metadata());
        assert!(SortKey::Time.needs_metadata());
        assert!(!SortKey::Name.needs_metadata());
        assert!(!SortKey::Path.needs_metadata());
    }

    fn bare(path: &str) -> MatchResult {
        MatchResult {
            path: PathBuf::from(path),
            kind: EntryKind::File,
            size: None,
            modified: None,
        }
    }

    fn paths(v: &[MatchResult]) -> Vec<&str> {
        v.iter().map(|m| m.path.to_str().unwrap()).collect()
    }

    #[test]
    fn name_sort_uses_the_file_name_and_breaks_ties_by_path() {
        let mut v = vec![bare("/r/b/x"), bare("/r/z/a"), bare("/r/a/x"), bare("/r/m")];
        sort_results(&mut v, SortKey::Name, false);
        assert_eq!(paths(&v), ["/r/z/a", "/r/m", "/r/a/x", "/r/b/x"]);
        // Reverse flips the names; equal names stay in path order.
        sort_results(&mut v, SortKey::Name, true);
        assert_eq!(paths(&v), ["/r/a/x", "/r/b/x", "/r/m", "/r/z/a"]);
    }

    #[test]
    fn path_order_agrees_with_path_cmp() {
        // Bytes just below and above '/', spaces, prefixes, multi-byte.
        let paths = [
            "/", "/a", "/a/b", "/a/b/c", "/a b", "/a!", "/a-b", "/a.b", "/a.b/c", "/a0", "/aB",
            "/a/x", "/a-b/x", "/ab", "/b", "/b/a", "/é", "/é/x", "/z", "/a/b-c", "/a/b.c/d",
        ];
        for a in paths {
            for b in paths {
                let (a, b) = (Path::new(a), Path::new(b));
                assert_eq!(path_order(a, b), a.cmp(b), "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn entry_kind_from_file_type() {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        std::fs::write(d.join("f"), "").unwrap();
        std::fs::create_dir(d.join("d")).unwrap();
        let kind = |name: &str| {
            EntryKind::of(std::fs::symlink_metadata(d.join(name)).unwrap().file_type())
        };
        assert_eq!(kind("f"), EntryKind::File);
        assert_eq!(kind("d"), EntryKind::Dir);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("d", d.join("l")).unwrap();
            assert_eq!(kind("l"), EntryKind::Symlink, "not followed");
            std::os::unix::net::UnixListener::bind(d.join("s")).unwrap();
            assert_eq!(kind("s"), EntryKind::Socket);
            let null = std::fs::symlink_metadata("/dev/null").unwrap().file_type();
            assert_eq!(EntryKind::of(null), EntryKind::CharDevice);
        }
    }

    #[test]
    fn keeps_size_and_time_only_when_asked() {
        let dir = tempfile::TempDir::new().unwrap();
        let f = dir.path().join("f");
        std::fs::write(&f, "abc").unwrap();
        let m = std::fs::symlink_metadata(&f).unwrap();
        let kept = MatchResult::new(f.clone(), EntryKind::File, Some(&m), true);
        assert_eq!(kept.size, Some(3));
        assert_eq!(kept.modified, m.modified().ok());
        let dropped = MatchResult::new(f, EntryKind::File, Some(&m), false);
        assert!(dropped.size.is_none() && dropped.modified.is_none());
    }

    #[test]
    fn path_sort_and_reverse() {
        let mut v = vec![bare("/r/b"), bare("/r/a/z"), bare("/r/a")];
        sort_results(&mut v, SortKey::Path, false);
        assert_eq!(paths(&v), ["/r/a", "/r/a/z", "/r/b"]);
        sort_results(&mut v, SortKey::Path, true);
        assert_eq!(paths(&v), ["/r/b", "/r/a/z", "/r/a"]);
    }

    #[test]
    fn missing_metadata_sorts_last_in_both_directions() {
        let dir = tempfile::TempDir::new().unwrap();
        let small = dir.path().join("small");
        let big = dir.path().join("big");
        std::fs::write(&small, "x").unwrap();
        std::fs::write(&big, "xxxxxxxx").unwrap();
        let with_meta = |p: &Path| {
            let m = std::fs::symlink_metadata(p).unwrap();
            MatchResult::new(p.to_path_buf(), EntryKind::File, Some(&m), true)
        };
        let mut v = vec![bare("/gone"), with_meta(&big), with_meta(&small)];
        sort_results(&mut v, SortKey::Size, false);
        assert_eq!(v[0].path, small);
        assert_eq!(v[1].path, big);
        assert_eq!(v[2].path, Path::new("/gone"));
        sort_results(&mut v, SortKey::Size, true);
        assert_eq!(v[0].path, big);
        assert_eq!(v[1].path, small);
        assert_eq!(v[2].path, Path::new("/gone"));
        sort_results(&mut v, SortKey::Time, true);
        assert_eq!(v[2].path, Path::new("/gone"));
    }

    // ── -j / --jobs boundary ─────────────────────────────────────────────────
    // `0` workers means the task queue is never drained. arfind additionally
    // prints the root before spawning any workers, so `-j 0` looks like it
    // did something even though traversal never runs — this must be
    // rejected at CLI parse time so all three tools behave identically.

    #[test]
    fn jobs_zero_is_rejected_at_parse_time() {
        let result = Args::try_parse_from(["arfind", ".", "-j", "0"]);
        assert!(result.is_err(), "-j 0 must be a CLI parse error");
    }

    #[test]
    fn jobs_one_is_accepted() {
        let args = Args::try_parse_from(["arfind", ".", "-j", "1"]).unwrap();
        assert_eq!(args.jobs, 1);
    }

    #[test]
    fn jobs_two_is_accepted() {
        let args = Args::try_parse_from(["arfind", ".", "-j", "2"]).unwrap();
        assert_eq!(args.jobs, 2);
    }

    #[test]
    fn jobs_default_is_cpu_aware() {
        let args = Args::try_parse_from(["arfind", "."]).unwrap();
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

    #[test]
    fn new_flags_parse() {
        let a = Args::try_parse_from([
            "arfind",
            ".",
            "-x",
            "--exclude",
            "*.log",
            "--exclude",
            "target/**",
            "--exclude-dir",
            "build*",
            "--ignore",
            "vendor",
            "--older-than",
            "30d",
            "--newer-than",
            "1y",
        ])
        .unwrap();
        assert!(a.one_file_system);
        assert_eq!(a.exclude, ["*.log", "target/**"]);
        assert_eq!(a.exclude_dir, ["build*", "vendor"]);
        assert_eq!(a.older_than.unwrap().text, "30d");
        assert_eq!(a.newer_than.unwrap().text, "1y");

        let a = Args::try_parse_from(["arfind", ".", "--one-file-system"]).unwrap();
        assert!(a.one_file_system && a.exclude.is_empty() && a.older_than.is_none());
    }

    #[test]
    fn type_and_extension_flags_parse() {
        let a = Args::try_parse_from([
            "arfind",
            ".",
            "--type",
            "rust",
            "--type",
            "toml",
            "--type-not",
            "markdown",
            "--extension",
            ".RS",
            "--extension",
            "tar.gz",
            "-t",
            "f",
        ])
        .unwrap();
        assert_eq!(a.types, ["rust", "toml"]);
        assert_eq!(a.type_not, ["markdown"]);
        assert_eq!(a.extension, ["rs", "tar.gz"]);
        assert_eq!(a.file_type.as_deref(), Some("f"));
        assert!(Args::try_parse_from(["arfind", ".", "--type", "cobol"]).is_err());
        assert!(Args::try_parse_from(["arfind", ".", "--type", "f"]).is_err());
        assert!(Args::try_parse_from(["arfind", ".", "--file-type", "f"]).is_ok());
    }

    #[test]
    fn type_list_parses_alone_only() {
        let a = Args::try_parse_from(["arfind", "--type-list"]).unwrap();
        assert!(a.type_list);
        assert!(!Args::try_parse_from(["arfind"]).unwrap().type_list);
        // It lists, it doesn't search: no PATH, no other options.
        for extra in [
            &["."][..],
            &["--type", "rust"],
            &["-t", "f"],
            &["--sort", "name"],
        ] {
            let mut argv = vec!["arfind", "--type-list"];
            argv.extend_from_slice(extra);
            assert!(Args::try_parse_from(&argv).is_err(), "{argv:?}");
        }
    }

    #[test]
    fn ambiguous_or_unitless_ages_are_rejected() {
        for bad in ["1m", "7", "1.5d", "soon"] {
            assert!(
                Args::try_parse_from(["arfind", ".", "--older-than", bad]).is_err(),
                "{bad}"
            );
            assert!(
                Args::try_parse_from(["arfind", ".", "--newer-than", bad]).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn root_match_name_current_dir_is_dot() {
        assert_eq!(root_match_name(Path::new(".")), Some(".".to_string()));
    }

    #[test]
    fn root_match_name_parent_dir_is_dotdot() {
        assert_eq!(root_match_name(Path::new("..")), Some("..".to_string()));
    }

    #[test]
    fn root_match_name_normal_relative_path() {
        assert_eq!(root_match_name(Path::new("foo")), Some("foo".to_string()));
        assert_eq!(root_match_name(Path::new("./foo")), Some("foo".to_string()));
    }

    #[test]
    fn root_match_name_absolute_path() {
        assert_eq!(
            root_match_name(Path::new("/tmp/foo")),
            Some("foo".to_string())
        );
    }

    #[test]
    fn root_match_name_trailing_dot_on_absolute_path() {
        // `Path::components()` normalizes away `.` components except when
        // they're the very first component of the path (documented Rust
        // behavior), so "/tmp/foo/." collapses to "/tmp/foo" before
        // `root_match_name` ever sees it — the trailing "." is gone, not
        // preserved as a literal name. This isn't the scenario the fix
        // targets (that's a bare "." or ".." as the whole argument, as
        // covered by the tests above); this test just documents that
        // Rust's own path parsing, not our matching logic, is what
        // resolves this particular edge case.
        assert_eq!(
            root_match_name(Path::new("/tmp/foo/.")),
            Some("foo".to_string())
        );
    }

    #[test]
    fn root_match_name_filesystem_root() {
        assert_eq!(root_match_name(Path::new("/")), Some("/".to_string()));
    }

    // ── build_dir_gitignore ──────────────────────────────────────────────────
    //
    // Presence must be determined by the caller (from a directory listing it
    // already has) rather than by attempting to open ".gitignore"/".ignore"
    // speculatively — most directories have neither file, so at scale that
    // was a wasted open() per directory plus, with --debug on, a flood of
    // harmless "No such file" noise.
}
