# argrep

Fast parallel text search utility — a drop-in alternative to `grep`.

## Installation

```
curl -fsSL https://artools.io/install.sh | bash -s -- argrep
```

Or build from source:

```
cargo build --release --bin argrep
```

The installer also adds the manual page: `man argrep`. From a build, `argrep --generate-man > argrep.1` writes it.

## Usage

```
argrep [OPTIONS] QUERY [PATH]...
```

Give as many `PATH`s as you like, files or directories: `argrep TODO src tests README.md` searches all of them with one pool of workers. A `PATH` that doesn't exist is reported by name (`argrep: missing: No such file or directory`); the others are still searched and the exit code is `1` (`2` with `-q`). A file under two given paths (`argrep TODO src src/lib`) is searched once for each, as with `grep -r`. `-` reads stdin, on its own only.

Matches are reported under each `PATH` as you typed it, like `grep`: `argrep TODO src` prints `src/main.rs:…`, `argrep TODO .` prints `./src/main.rs:…`, and a named file is printed as named. A symlinked `PATH` is reported under the link, and an absolute one stays absolute. With no `PATH` (`argrep --files`), paths have no `./` prefix, except in `-0` output, where it is kept so a file named `-rf` reaches `xargs -0` as `./-rf`. `--json` paths follow the same rule.

`QUERY` is required and is matched as a **regular expression** by default (Rust's [`regex`](https://docs.rs/regex) crate — a similar dialect to `grep -E`/PCRE, without backreferences or lookaround). Two exceptions: with `--files` (see below), `QUERY` is dropped entirely — `argrep --files [PATH]`, not `argrep --files QUERY [PATH]` — and with `-e`/`--regexp` or `-f`/`--file` (see below), patterns are supplied via repeated `-e` flags or pattern files instead of the positional `QUERY`.

Use `-e`/`--regexp` to search for more than one pattern at once — a line matches if it matches **any** of them (combined via alternation, not required to match all), same semantics as `grep`/`ripgrep`'s multiple `-e`:

```
argrep -e 'TODO' -e 'FIXME' -e 'HACK' .
argrep -e 'error' -e 'panic' src/
```

`-e` is repeatable, and once it's given at all, the positional `QUERY` is **not** treated as an additional pattern — the same rule GNU grep follows once `-e`/`-f` is used. This means `QUERY` becomes optional with `-e`, exactly like it does with `--files`: `argrep -e 'TODO' .`, not `argrep -e 'TODO' QUERY .`. Every positional is then a `PATH`, as with `grep -e`: `argrep -e TODO src tests` searches `src` and `tests`. To search for a second pattern, add another `-e`.

Use `-f`/`--file FILE` to read patterns from a file, one per line, like `grep -f`/`rg -f`. It's handy for long lists, rules shared between scripts, or generated lists:

```
# patterns.txt
TODO
FIXME
HACK

argrep -f patterns.txt src/
argrep -f patterns.txt -f more.txt . --type rust
argrep -f patterns.txt -e 'XXX' src/          # mix with -e
argrep -F -f exact-strings.txt /var/log       # every line is a literal
argrep -f forbidden.txt . --type rust -q && echo clean   # CI check
generate-rules | argrep -f - src/             # patterns from stdin
```

- **Format:** one pattern per line. `\n` and `\r\n` endings both work. Lines are taken verbatim (leading and trailing spaces included) and `#` has no special meaning.
- **Blank lines are skipped**, including whitespace-only ones. This deliberately differs from GNU grep and ripgrep, where an empty line is an empty pattern that matches *every* line, so a stray blank line at the end of a rule list would make everything match. To search for whitespace, use `-e`.
- **Combining:** `-f` is repeatable and mixes with `-e`. A line matches if it matches any pattern from any source. `-F`, `-i`, `-S`, `-w`, `-x` and `-r` apply to the whole set, exactly as with several `-e`.
- **Positionals:** as with `-e`, `QUERY` is not a pattern then, so `argrep -f p.txt src/` searches `src/`.
- **`-f -`** reads the patterns from stdin. The text to search must then come from `PATH` (default `.`), never from stdin, and `-f - -` is an error.
- **Errors** stop the search before it starts:
  - a missing or unreadable file, or one that isn't UTF-8
  - a file with no patterns at all (unless `-e` adds some)
  - an invalid regex, reported with the file and line: `bad.txt:2: Invalid pattern '(unclosed' ...`

  Exit status is `1`, or `2` with `-q`, so a broken rule list never looks like "no matches" in CI.
- **The rule file is searched too.** Searching a directory that contains the pattern file finds the patterns in the file itself, just as with `grep -rf`. Exclude it (`--exclude forbidden.txt`) or narrow the search (`--type rust`, a `src/` path) for CI checks.

Use `-F`/`--fixed-strings` to search for `QUERY` literally instead, e.g. when it contains characters like `.`, `*`, `(` that you don't want interpreted as regex syntax:

```
argrep -F 'foo.bar' .          # matches the literal text "foo.bar"
argrep -F 'connection refused' /var/log
```

Use `-w`/`--word-regexp` to only match whole words (the pattern is wrapped in `\b(?:...)\b`), and `-x`/`--line-regexp` to only match whole lines (wrapped in `^(?:...)$`) — same semantics as `grep -w`/`grep -x`. With multiple `-e` patterns, the whole combined alternation is wrapped once (`\b(?:(?:p1)|(?:p2))\b`), not each pattern separately — same as GNU grep's own `-w`/`-x` combined with multiple `-e`:

```
argrep -w cat .                # matches "cat" and "the cat sat", not "category"
argrep -x ERROR .              # matches a line that is exactly "ERROR", not "ERROR: disk full"
```

Use `-S`/`--smart-case` to pick case sensitivity automatically from how `QUERY` (or, with `-e`, all of your patterns together) is written: entirely lowercase searches case-insensitively, and a pattern with even one uppercase letter searches case-sensitively — the classic `ripgrep` behavior:

```
argrep -S 'error' .     # behaves like -i (all lowercase)
argrep -S 'Error' .     # case-sensitive (has an uppercase letter)
```

With multiple `-e` patterns, `-S` looks at **all of them together**, not each one independently: a single uppercase letter in any one pattern makes the whole search case-sensitive, since the final compiled regex has one shared case-sensitivity setting, not a separate one per pattern. `-S` conflicts with `-i`/`--ignore-case` rather than following `ripgrep`'s "last flag on the command line wins" rule — a deliberate simplification: order-sensitive flag resolution adds real complexity for what's otherwise a simple boolean choice, and it's easy enough to just not pass both.

Use `-q`/`--quiet` to suppress all output and rely on the exit code alone — the search stops as soon as one match is found instead of scanning the rest of the tree, and (unlike the tool's default exit-code contract below) follows grep's own convention: `0` = at least one match, `1` = no match, `2` = a CLI/config error occurred:

```
if argrep -q 'TODO' src/; then
  echo "TODO found"
fi
```

Use `-o`/`--only-matching` to print only the matched text instead of the whole line — same as `grep -o`. Each occurrence gets its own output line, so a line with multiple matches prints multiple lines:

```
echo 'foo bar foo' | argrep -o 'foo'
# foo
# foo
```

How `-o` interacts with other flags:

- **`-n`**: still works — the same line number is repeated once per occurrence on that line.
- **`-c`**: unaffected — `-c` counts matching *lines*, not individual occurrences, same as real grep.
- **`-l`**: unaffected — `-l` stops at the filename, before `-o` would ever apply.
- **`-v`**: rejected as a CLI error (`-o` and `-v` can't be combined) — `-v` selects whole lines that *don't* contain a match, so there'd be nothing for `-o` to extract.
- **`-A`/`-B`/`-C`**: have no effect and print a warning, same as GNU grep — context doesn't make sense when only the matched fragment (not the surrounding line) is being printed.

Use `-r`/`--replace` to see matching lines with every match replaced, like `rg --replace` or `sed 's/…/…/g'` limited to matching lines. **Only the output changes: files are never written.**

```
argrep 'unwrap\(\)' src/ --type rust -r 'expect("...")'   # preview a refactor
argrep -F 'http://' . -r 'https://'                        # literal text
argrep '(\w+)@(\w+)' . -r '$2 at $1'                       # capture groups
cat app.log | argrep 'ERROR' -r 'WARN'                     # pipeline filter
argrep 'debug!\(' src/ -r ''                               # delete the match
```

In the replacement (same syntax as ripgrep):

| Write        | Inserts                                       |
|--------------|-----------------------------------------------|
| `$0`         | the whole match                               |
| `$1`, `$2` … | a capture group                               |
| `${name}`    | a named group `(?P<name>…)`                    |
| `${1}x`      | group 1 followed by `x` (`$1x` would mean a group named `1x`) |
| `$$`         | a literal `$`                                 |

Every non-overlapping match on the line is replaced. A reference to a group the pattern doesn't have, such as `$5` in `-r 'cost $5'` or `$1a`, is an error rather than a silent blank, and the message tells you to write `$$5` or `${1}a`.

How `-r` interacts with other flags:

- **`-o`**: prints each match's replacement on its own line (`argrep '(\w+)@(\w+)' -o -r '$2'` lists the hosts).
- **`-n`, `-i`, `-w`, `-x`, `-F`, `-e`, `-m`**: work as usual. With several `-e` patterns, group numbers count across all of them, left to right.
- **`-A`/`-B`/`-C`**: matching lines are replaced, context lines are shown as they are (like ripgrep).
- **`-l`, `-L`, `-c`, `-v`, `-q`, `--files`**: rejected, since none of them prints the matched content.
- Replaced lines are printed exactly, without trimming trailing spaces, so a deleted match at the end of a line stays visible.
- Exit codes don't change.

Coming from GNU grep, note that `-r` here is **replace**, not recursive (argrep is always recursive). `argrep -r foo .` reads as "replace with `foo` every match of `.`". It only ever changes what is printed, but the output won't be what you expected.

Use `-L`/`--files-without-match` to print only the files that contain **no** match at all — the opposite of `-l`. Useful for finding files missing a required header, checking a migration is complete, CI checks, or spotting files that don't yet conform to a rule:

```
argrep -L 'TODO' src/
```

How `-L` interacts with other flags:

- **`-l`**: rejected as a CLI error — a file can't be reported as both "has a match" and "has no match", so the two are mutually exclusive.
- **`-c`**: rejected as a CLI error, same reasoning as `-l`/`-c` above — `-L` stops reading a file the moment it finds *any* match, so it never finishes counting matches in files that do have one, and a per-line count is meaningless for files that have none.
- **`-q`**: prints nothing either way, exit code only — same as every other output mode under `-q`. No exit-code special case is needed: `-q`'s exit status already reflects "was any line matched anywhere," which is independent of `-l`/`-L`.
- **Unreadable files**: never reported by `-L`, in either direction. A file that fails to open isn't counted as "no match" (it was never actually searched), and neither is a file that fails partway through a read — only files that are opened successfully and read to EOF with zero matches are reported.
- **`-v`**: not rejected — combining them means "files where every selected line matched", i.e. files with zero non-matching lines. A narrow but coherent combination, so it's allowed rather than forbidden.

Use `-0`/`--null` with `-l`, `-L` or `--files` to end each file name with a NUL byte instead of a newline, for pipelines that must survive any file name:

```
argrep -l0 'TODO' src/ | xargs -0 sed -i 's/TODO/DONE/'
argrep --files -0 --type rust . | xargs -0 wc -l
```

File names can contain spaces and even newlines, so a newline-separated list can't be split back into names reliably; NUL is the one byte a path can't contain. With `-0`, names are printed exactly as stored (no `\xHH` escaping, no color), since the reader is a program, not a terminal. Without `-0`, names stay escaped and newline-separated as usual (see Binary file handling). `-0` with any other output mode (matching lines, `-c`, `-o`) is a usage error rather than a silent no-op. Same flag as ripgrep's `-0`/`--null` and GNU grep's `-Z`.

Use `-m`/`--max-count` to stop searching a file after `NUM` matching lines — useful for large logs and CI, where you often just need to know *whether* something matched, not every occurrence:

```
argrep -m 1 'panic!' src/
```

How `-m` interacts with other flags (matching GNU grep's own documented behavior):

- **`-v`**: counts non-matching (selected) lines instead of matching ones — the limit always applies to whatever lines are actually being *selected* for output.
- **`-c`**: the printed count is capped at `NUM`, even if the file actually has more matches.
- **`-o`**: the limit is on matching *lines*, not individual occurrences — a line with several matches still only counts once, but every occurrence on that line is still printed.
- **`-A`/`-B`/`-C`**: any pending trailing context is still printed after the limit is reached, before the file search actually stops.
- `NUM` must be `>= 1`; `-m 0` is rejected as invalid rather than replicating GNU grep's own corner-case behavior for it.

Use `--exclude PATTERN` to skip files by name — the opposite of `--include`, same glob syntax, repeatable:

```
argrep 'TODO' . --exclude '*.min.js'
argrep 'password' . --exclude '*.lock'
```

**`--include`/`--exclude` glob syntax is not the same thing as the `QUERY` regex.** `*`, `?`, and `[...]` in `--include`/`--exclude`/`--exclude-dir` are shell-style glob wildcards matched against a filename or directory name — nothing to do with the regex engine used for `QUERY` (see the `-F` section above). `argrep '*.rs' .` searches file contents for the literal regex `*.rs` (almost certainly not what you want — `*` is invalid at the start of a regex); `argrep 'fn main' . --include '*.rs'` searches `.rs` files for `fn main`.

If a file matches both `--include` and `--exclude`, **`--exclude` wins** — this is a deliberate simplification of GNU grep's actual precedence rule, which is order-dependent ("the last matching one wins", tracking the position of each `--include`/`--exclude` flag on the command line). Replicating that exactly would need argrep to track flag order across two different options, which isn't worth the complexity for what's usually a non-overlapping pair of filters in practice; "exclude always wins" is simpler to reason about and matches what most other tools with include/exclude filters do.

Use `--type NAME` to only search files of a built-in type — a shorthand for a common set of `--include`-style globs, without having to spell them out:

```
argrep 'unwrap' . --type rust
argrep 'TODO' . --type python
argrep 'console.log' . --type-not javascript
```

Built-in types (deliberately a small, hand-picked starter set rather than `ripgrep`'s much larger type database):

| Type         | Extensions                        |
|--------------|-----------------------------------|
| `rust`       | `*.rs`                            |
| `python`     | `*.py`, `*.pyi`                   |
| `javascript` | `*.js`, `*.jsx`, `*.mjs`, `*.cjs` |
| `typescript` | `*.ts`, `*.tsx`                   |
| `json`       | `*.json`                          |
| `yaml`       | `*.yaml`, `*.yml`                 |
| `toml`       | `*.toml`                          |
| `markdown`   | `*.md`                            |
| `shell`      | `*.sh`, `*.bash`, `*.zsh`         |
| `go`         | `*.go`                            |
| `java`       | `*.java`                          |
| `c`          | `*.c`, `*.h`                      |
| `cpp`        | `*.cpp`, `*.cc`, `*.cxx`, `*.hpp` |
| `html`       | `*.html`, `*.htm`                 |
| `css`        | `*.css`                           |
| `sql`        | `*.sql`                           |
| `xml`        | `*.xml`                           |

`*.h` is under `c` only, not `cpp` — a bare `.h` file is far more commonly plain C in practice (C++ headers more often use `.hpp`/`.hh`/`.hxx`). If a codebase mixes both, `--type c --type cpp` together covers it.

`--type-list` prints this table from the command line, one type per line, so you don't need the README to look up a name or its globs. It takes no QUERY or PATH and can't be combined with other options:

```
argrep --type-list                 # all built-in types
argrep --type-list | grep rust     # rust: *.rs
argrep --type rust 'fn ' .         # search only *.rs
```

`--type` and `--type-not` are both repeatable:

```
argrep 'TODO' . --type rust --type python   # rust OR python files
```

How `--type`/`--type-not` interact with `--include`/`--exclude` and each other:

- **`--type` + `--include`**: **ANDed** — a file must satisfy both (unlike `--type`'s own multiple globs, or multiple `--type` flags, which are OR'd against each other).
- **`--type-not` + `--exclude`**: checked together, either one excludes a file — same "any negative filter excludes" rule `--exclude` already follows.
- **`--type` + `--type-not` on the same file**: `--type-not` wins, same "exclude wins" precedent as `--include`/`--exclude`.
- An unknown type name (e.g. `--type cobol`) is a CLI parse-time error listing the known types (and pointing to `--type-list` for their globs), not a silently-empty filter.

`--type-add` (define your own types) and `--type-clear` (remove a built-in type) are intentionally not included yet — happy to add them if they'd be useful, but didn't want to build out a config-file-style type system before there's a real need for one.

Use `--exclude-dir PATTERN` to skip whole directories during traversal — matched against the directory's **basename only** (not the full path), same as GNU grep's `--exclude-dir`, and applied *before* a matching directory is ever handed to a worker thread, so excluded subtrees cost no traversal time:

```
argrep 'TODO' . --exclude-dir node_modules
argrep 'TODO' . --exclude-dir target
argrep 'TODO' . --exclude-dir 'build*'
```

Repeatable, and accepts both plain names (`node_modules`) and glob patterns (`build*`) — plain names are matched directly, patterns are compiled as globs, and a directory is skipped if it matches *any* given `--exclude-dir`. `--exclude-dir` is the same mechanism as the older `--ignore` flag (kept as an alias for compatibility) merged with the built-in defaults (`.git`, `node_modules`, `__pycache__`, disabled via `--no-ignore`).

`PATH` defaults to `.` (current directory) if not specified, and can be given more than once.

`argrep` also reads from **stdin** when used in a pipeline — no path argument needed.

Use `--hidden` to search hidden files and directories (names starting with `.`, e.g. `.env`, `.github`, `.config`) that are skipped by default:

```
argrep 'TODO' . --hidden
```

**`--hidden` and `--no-ignore` are independent filtering layers**, same as `ripgrep`: "hidden" (dot-prefixed name) and "ignored" (matched by a `.gitignore`/`.ignore` pattern, or one of the built-in default-ignored directory names) are different concepts, and a path can be one, the other, both, or neither.

- `--hidden` alone reveals dotfiles and dot-directories, but `.git`'s contents stay excluded — `.git` is also one of the built-in default-ignored directories, a separate layer `--hidden` doesn't touch.
- `--no-ignore` alone disables `.gitignore`/`.ignore` rules and the built-in defaults, but still skips dotfiles — that's `--hidden`'s job, not `--no-ignore`'s.
- To search literally everything, including `.git`'s own contents, combine both:

```
argrep 'TODO' . --hidden --no-ignore
```

A hidden path given directly as `PATH` (e.g. `argrep 'TODO' .config`) is always searched regardless of `--hidden` — the flag only affects paths *discovered* while walking a directory, the same convention `grep`/`ripgrep` use for explicitly-named arguments.

Use `--stats` to print a clean summary of the search to stderr after it finishes — useful for sanity-checking a run, or benchmarking throughput:

```
argrep 'TODO' . --stats
```

```
=== Search Statistics ===
Files discovered:   1042
Files searched:     861
Files skipped:      181
Directories:        94
Bytes read:         8391204
Workers:            8
Matches:            37
Elapsed:            142.31ms
```

- **Files discovered**: every file `argrep` walked past, before any filtering.
- **Files searched**: files actually opened and read (this includes binary files, which are opened and sniffed before being abandoned — a different, content-based skip from the name/path-based one below).
- **Files skipped**: files filtered out by name/path rules (hidden, `.gitignore`/`.ignore`, `--exclude`, `--include`, `--type`, `--type-not`) *before* ever being opened. `Files discovered` always equals `Files searched` + `Files skipped` when nothing failed to open (an unreadable file is neither — see Exit codes below).
- **Bytes read**: total bytes read from file contents (or from stdin, approximated per line). Mainly useful for a throughput figure alongside `Elapsed`.

`--stats` is independent of `--debug`: `--debug` prints this same block *plus* a line for every individual file/directory that failed to read, as it happens, which is useful for diagnosing a specific failure but is noise for a quick summary or a benchmark script. Use whichever fits — or both together, since they're not mutually exclusive.

**`--stats` combined with `-q`/`--quiet` will undercount `Files discovered`/`Files searched`/`Files skipped`.** `-q` stops the entire search as soon as one match is found anywhere, so the counts reflect only however much of the tree was walked before that happened, not the full tree. For an accurate benchmark, leave `-q` off (or search for something with zero matches, where `-q`'s early-exit never triggers).

Use `--files` to list the files a search would look at, without actually reading their content — a debugging view of the traversal engine itself. Every filter still applies exactly as it would for a real search:

```
argrep --files .
argrep --files --hidden .
argrep --files --no-ignore .
argrep --files --type rust .
argrep --files --exclude '*.generated.rs' .
```

QUERY isn't needed in `--files` mode: it's `argrep --files .`, not `argrep --files QUERY .`. Every positional is a `PATH` (there's nothing for a query to do here), so `argrep --files src tests` lists both.

`--files` conflicts with every flag that only makes sense once content is actually being searched: `-l`/`-L`/`-c`/`-v`/`-o`/`-n`/`-A`/`-B`/`-C`/`-m`/`-q`. `-i`/`-F`/`-w`/`-x`/`-S`/`-e` are accepted but have no effect, since they only configure how `QUERY`/`-e`'s patterns become a regex and `--files` never builds a real one.

`--files` pairs naturally with `--stats`: `argrep --files --stats . > /dev/null` gives you the discovered/searched/skipped breakdown for a filter combination without printing a single filename, which is often exactly what you want when you're trying to understand *why* a file is or isn't being picked up.

Use `-z`/`--search-compressed` to search inside gzip-compressed files (by extension: `.gz` or `.tgz`) without decompressing them yourself first:

```
argrep -z 'ERROR' /var/log/
argrep -z 'OutOfMemory' app-*.log.gz
```

This is aimed squarely at rotated logs — `logrotate` compresses old logs as gzip by default, so `app.log.1.gz`, `app.log.2.gz`, etc. are exactly what `-z` is for. Without `-z`, a `.gz` file is just opaque compressed bytes as far as `argrep` is concerned, and gets skipped by the ordinary [binary-file detection](#binary-file-handling) like any other binary file — `-z` is what tells `argrep` to decompress first, search the result, and still apply that same binary check to the *decompressed* content (so a gzip-compressed binary file is still correctly skipped, not suddenly "searchable" just because it decompresses).

A gzip file can hold several compressed parts, called members, one after another: `gzip -c more.log >> app.log.gz` appends one, and some compressors write them in parallel. `-z` searches all of them, in order, as one text, as `gzip -d` and `zcat` do. Line numbers run on across members, and `--max-decompressed-size` counts them together. Anything after the last member that isn't another member, such as the zero padding some tools add to fill a block, is ignored.

**Currently gzip (`.gz`) is the only supported compression format.** `.xz`, `.bz2`, and `.zst` aren't decompressed yet: unlike gzip (which this project vendors a pure-Rust decoder for, for zero extra build dependencies), decompressing those formats well typically means linking a system C library (`liblzma`, `libbz2`, `libzstd` respectively), which isn't something to take on without a clear need. If you rely on one of those formats for logs, we'd like to hear about it — for now, the `zcat`/`xzcat`/`bzcat`/`zstdcat | argrep` pipeline still works fine for anything `-z` doesn't cover yet.

**`.tar.gz`/`.tgz` files are not treated as archives.** `-z` matches on the `.gz` or `.tgz` extension and only decompresses the gzip layer — it does not unpack tar members. `argrep -z 'foo' archive.tar.gz` (or `archive.tgz`) decompresses the gzip stream and searches the raw tar bytes underneath (headers, padding, and all), the same way it would search any other gzip-compressed content; it does not iterate the files a `tar` tool would extract. Full archive support (searching each member of a `.tar.gz`/`.zip`/etc. as its own file) is a different, larger feature this project isn't taking on here.

`-z` has no effect combined with `--files`, since content — compressed or not — is never read in that mode either way.

## JSON output

`--json` prints results as JSON Lines (NDJSON): one JSON object per line, streamed, for CI, scripts and tooling. No parsing of `path:line:text`:

```bash
argrep 'TODO' src/ --json | jq -c 'select(.type == "match") | {path, line_number}'
argrep 'TODO' src/ --json | jq -s 'last | .matched_lines'      # the summary is always last
argrep -l 'deprecated' . --json | jq -r 'select(.type == "file") | .path'
```

```json
{"type":"begin","path":"src/main.rs"}
{"type":"match","path":"src/main.rs","line_number":12,"lines":{"text":"    // TODO: fix"},"submatches":[{"start":7,"end":11,"match":{"text":"TODO"}}]}
{"type":"end","path":"src/main.rs","matched_lines":1}
{"type":"summary","schema_version":1,"mode":"content","matched_lines":1,"files_with_matches":1,"files_searched":42,"bytes_read":81920,"errors":0,"elapsed_ms":3}
```

Event and field names follow `rg --json` where they overlap, so filters carry over in spirit, but fields are flat (no `data` wrapper) and `lines.text` has no trailing newline.

### Schema (`schema_version: 1`)

| `type`    | When | Fields |
|-----------|------|--------|
| `begin`   | Before a file's first event | `path` |
| `match`   | A selected line | `path`, `line_number`, `lines.text`, `submatches` |
| `context` | A `-A`/`-B`/`-C` line | same as `match` |
| `end`     | After a file's last event | `path`, `matched_lines` |
| `file`    | `-l`, `-L`, `--files`: one per listed file | `path` |
| `summary` | Always the last line | `schema_version`, `mode`, `matched_lines`, `files_with_matches`, `files_searched`, `bytes_read`, `errors`, `elapsed_ms`; with `--max-filesize` also `files_skipped_size` |

- `submatches` lists every match on the line: `start` and `end` are byte offsets into `lines.text`, `match.text` is the matched text. With `-r`, each submatch also has `replacement.text`, and `lines.text` stays the original line, so nothing is lost.
- `mode` is `content` (default), `count` (`-c`: a `begin`/`end` pair per file with its count in `matched_lines`, no `match` events), `files_with_matches` (`-l`), `files_without_match` (`-L`) or `files` (`--files`).
- `files_with_matches` is `null` with `-L` and `--files`, which never list the files that matched.
- A file's events always appear together, from its `begin` to its `end`, even with many workers; files appear in no particular order (see [Output order](#output-order)).
- Text and paths are exact: control characters are escaped by JSON (`\u001b`), never terminal-escaped, so a decoder gets the real bytes back. Invalid UTF-8 becomes U+FFFD. stdin is reported with the path `<stdin>`.
- `schema_version` changes only for incompatible changes; new fields may be added without a bump.

Combinations: `-o` adds nothing (every match is already under `submatches`) and is ignored, which also keeps `-A/-B/-C` working. `-q` and `-0` are rejected. Colour never appears. Exit codes are the same as without `--json` (see Exit codes).

## Options

| Flag                    | Short | Default           | Description                                                                                                                                              |
|-------------------------|-------|-------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------|
| `--ignore-case`         | `-i`  | —                 | Case-insensitive matching                                                                                                                                |
| `--smart-case`          | `-S`  | —                 | Case-insensitive only if every pattern is entirely lowercase; conflicts with `-i`                                                                        |
| `--regexp PATTERN`      | `-e`  | —                 | An additional pattern to search for (OR'd with others); repeatable; QUERY not required or used as a pattern once given                                   |
| `--file FILE`           | `-f`  | —                 | Read patterns from `FILE`, one per line (blank lines skipped); repeatable; OR'ed with `-e`; `-f -` reads stdin |
| `--fixed-strings`       | `-F`  | —                 | Treat QUERY as a literal string instead of a regex                                                                                                       |
| `--word-regexp`         | `-w`  | —                 | Match only whole words (wraps QUERY in `\b(?:...)\b`)                                                                                                    |
| `--line-regexp`         | `-x`  | —                 | Match only whole lines (wraps QUERY in `^(?:...)$`)                                                                                                      |
| `--line-number`         | `-n`  | —                 | Show line numbers in output                                                                                                                              |
| `--before-context NUM`  | `-B`  | —                 | Show NUM lines of leading context before matches (max 100,000)                                                                                           |
| `--after-context NUM`   | `-A`  | —                 | Show NUM lines of trailing context after matches (max 100,000)                                                                                           |
| `--context NUM`         | `-C`  | —                 | Show NUM lines of leading and trailing context around matches (max 100,000)                                                                              |
| `--invert`              | `-v`  | —                 | Print lines that do NOT match the query (conflicts with `-o`)                                                                                            |
| `--only-matching`       | `-o`  | —                 | Print only the matched text, one occurrence per line (conflicts with `-v`; no effect with `-A`/`-B`/`-C`, warns)                                         |
| `--replace TEXT`        | `-r`  | —                 | Print matching lines with every match replaced by `TEXT` (`$1`, `${name}`, `$$`); output only, files are never changed |
| `--max-count NUM`       | `-m`  | unlimited         | Stop searching a file after NUM matching lines (must be >= 1)                                                                                            |
| `--files-with-matches`  | `-l`  | —                 | Print only filenames of files containing a match (conflicts with `-c`, `-L`)                                                                             |
| `--files-without-match` | `-L`  | —                 | Print only filenames of files containing NO match (conflicts with `-l`, `-c`)                                                                            |
| `--json`                | —     | —                 | Print results as JSON Lines (begin/match/context/end, file, summary); see JSON output                                                                     |
| `--null`                | `-0`  | —                 | With `-l`, `-L` or `--files`: end each name with NUL instead of a newline, unescaped (for `xargs -0`)                                                     |
| `--color WHEN`          | —     | `auto`            | `auto` (terminal only), `always` or `never`, decided separately for stdout and stderr; see Colors                                                       |
| `--count`               | `-c`  | —                 | Print count of matching lines per file (conflicts with `-l`, `-L`)                                                                                       |
| `--include PATTERN`     | —     | —                 | Only search files matching this glob (e.g. `"*.rs"`, `"*.log"`)                                                                                          |
| `--exclude PATTERN`     | —     | —                 | Skip files matching this glob (e.g. `"*.min.js"`, `"*.lock"`); repeatable; wins over `--include` on overlap                                              |
| `--type NAME`           | —     | —                 | Only search files of this built-in type (e.g. `"rust"`, `"python"`); repeatable (OR'd); ANDed with `--include`                                           |
| `--type-not NAME`       | —     | —                 | Skip files of this built-in type; repeatable; wins over `--type`/`--include` on overlap                                                                  |
| `--type-list`           | —     | —                 | Print the built-in types and their globs (`rust: *.rs`), one per line, and exit; no QUERY needed                                                         |
| `--exclude-dir PATTERN` | —     | built-in defaults | Skip directories matching this name or glob (e.g. `"node_modules"`, `"build*"`), matched by basename; repeatable; alias: `--ignore`                      |
| `--no-ignore`           | —     | —                 | Disable the built-in directory defaults (`.git`, `node_modules`, `__pycache__`) — explicit `--exclude-dir`/`--ignore` still applies                      |
| `--hidden`              | —     | —                 | Search hidden files/directories (dot-prefixed names), independent of `--no-ignore` (see Usage above)                                                     |
| `--jobs N`              | `-j`  | CPU-aware         | Number of parallel worker threads (1–128; default is half the available cores, clamped to 1–16)                                                          |
| `--debug`               | `-d`  | —                 | Print the --stats summary plus a line for every file/dir that failed to read, as it happens                                                              |
| `--stats`               | —     | —                 | Print a clean search summary (files discovered/searched/skipped, directories, bytes read, workers, matches, elapsed) to stderr; independent of `--debug` |
| `--files`               | —     | —                 | List files that would be searched, without reading them; QUERY not required; conflicts with content-search flags (see Usage above)                       |
| `--search-compressed`   | `-z`  | —                 | Decompress gzip (`.gz`/`.tgz`) files before searching; no effect combined with `--files`                                                                 |
| `--max-line-size`       | —     | `4M`              | Skip lines longer than SIZE (K/M/G suffixes; `0` = unlimited) with a warning instead of buffering them whole                                       |
| `--max-decompressed-size` | —   | `1G`              | With `-z`, stop after SIZE decompressed bytes per file (gzip-bomb protection; `0` = unlimited)                                                     |
| `--max-filesize`        | —     | unlimited         | Skip files larger than SIZE (e.g. `10M`, `50MB`) without opening them; with `-z` the compressed size on disk counts (see Resource limits)           |
| `--line-buffered`       | —     | —                 | Write each output line at once even to a pipe or file (default there: buffered), for readers that want each match as soon as it is found |
| `--quiet`               | `-q`  | —                 | No output; exit code alone reports match/no-match/error (see Exit codes below). Overrides -l/-c/-n if also set — nothing is printed either way.          |

`-l`, `-L`, and `-c` cannot be combined with each other — they imply mutually incompatible output contracts (`filename` matched vs `filename` unmatched vs `filename: count`), so combining any two of them (`argrep foo . -c -l`, `argrep foo . -l -L`, etc.) is a CLI error rather than one silently overriding the other.

## Default ignores

The following directories are skipped unless `--no-ignore` is given, the same defaults as arfind and ardisk:

- `.git`
- `node_modules`
- `__pycache__`

Build output such as Cargo's `target/` is **not** skipped by name: a directory called `target` is real source in some trees (the Linux kernel's `drivers/target` and `include/target`). Projects already list their build directories in `.gitignore` (`cargo new` writes `/target`), and argrep honours that. To skip such a directory where no `.gitignore` covers it, use `--exclude-dir target`.

Hidden files and directories (names starting with `.`) are also skipped by default — pass `--hidden` to include them (see Usage above for how this interacts with `--no-ignore`).

### Special files

While walking a directory, argrep searches only regular files. FIFOs (named pipes), sockets and device nodes are skipped. Opening a FIFO blocks until something writes to it, so a single stray `mkfifo` used to hang the whole search. Symlinks found during traversal are not followed either. Skipped special files show up under "Files skipped" in `--stats`, and `--debug` names each one.

A path you name explicitly is read as given, whatever it is: `argrep needle /path/to/pipe` reads from the FIFO (waiting for a writer), just like grep.

## Binary file handling

`argrep` automatically skips binary files: a file with a NUL byte is binary. No flag needed — compiled binaries, images, and media files are silently ignored.

The first 1024 bytes are checked before anything is searched, and every later byte as it is read: a file that starts as text and has a NUL further on (a log with binary data appended, an archive with a text header) is binary too. Its output is held until the file is done (see [Output order](#output-order)), so it is normally dropped as if the file had been recognized at once: no lines, no `-c` count, no `-L` entry. Two cases have printed part of the file before the NUL turns up: a single file named on its own, whose lines are printed as they are found, and a file with more than about 1 MiB of output. Those lines stay, the rest of the file is not searched, and a note on stderr says so (`argrep: FILE: binary data at line N; the rest of the file was not searched`).

`-l`, `-q` and `-m` stop reading a file at a match, so they don't see a NUL that comes after it: such a file is still listed by `-l`, and counts as a match for `-q`.

Text files with invalid UTF-8 (a stray byte from a legacy encoding, a corrupted line, etc.) are still searched in full: an invalid sequence becomes `U+FFFD` in that one line rather than ending the scan partway through the file. This matches how tools like `ripgrep` treat non-UTF-8 text by default.

### Resource limits

`--max-filesize SIZE` (no limit by default) skips any file larger than SIZE **before it is opened**, so huge logs, SQL dumps and minified bundles cost one `stat` instead of a full read:

```bash
argrep 'TODO' . --max-filesize 10M
argrep 'error' /var/log --max-filesize 50M --max-line-size 4M
```

- The size is the file's length as the filesystem reports it; a file of exactly SIZE is still searched. Under `-z` that is the **compressed** size on disk; `--max-decompressed-size` then still limits how much one file may expand to.
- It applies to every mode that reads content (`-l`, `-L`, `-c`, `-q`, `--json`, ...). `-L` does not list a skipped file, since it was never searched. Plain `--files` lists files without reading them, so the limit does not apply there.
- Skipping is not an error: files found while walking are skipped quietly (with `--debug`, each is reported), counted under "Files skipped" in `--stats` (`Files skipped: 3 (2 over --max-filesize)`) and as `files_skipped_size` in the `--json` summary. A file you name explicitly (`argrep TODO big.log --max-filesize 1M`) is skipped with a one-line warning on stderr, so it can't be mistaken for "no match". A named symlink is measured by its target, as it is searched.
- Only regular files are measured; an explicitly named FIFO or device is read as before. `0` means no limit, as for the other size flags.

While reading, argrep never holds more than one line per worker thread in memory, and that line is capped (results waiting to be printed take up to about 1 MiB more per worker, see [Output order](#output-order)):

- `--max-line-size SIZE` (default `4M`): a line longer than this is skipped (its bytes are read and discarded, never stored) and a warning is printed once per file. Without this cap, a single newline-free file would be buffered entirely in memory.
- `--max-decompressed-size SIZE` (default `1G`): under `-z`, reading stops once a file has produced this many decompressed bytes. gzip compresses repetitive data roughly 1000:1, so a ~2 MB `.gz` can otherwise expand to gigabytes. Applies only to compressed files.

All three size flags accept `K`/`M`/`G`/`T` suffixes (binary multiples) with an optional `B` (`512K` = `512KB`, `100B` = `100`), and `0` for unlimited. A file that hit either limit was **not fully searched**: it counts toward the "could not be read" total (so the exit status reflects it), and `-L` will not list it as "no match". Raise the limit, or pass `0`, if you need to search such files, e.g. `argrep --max-line-size 64M 'token' dist/`.

With `-z`/`--search-compressed` (see Usage above), the binary sniff runs on the *decompressed* content, not the raw compressed bytes on disk — a gzip-compressed binary file is still correctly skipped, the same as an uncompressed one would be. Sniffing a decompressed (or otherwise non-seekable) stream works a little differently under the hood than sniffing a plain file: since it generally can't be rewound, the sniffed bytes are held onto and replayed ahead of the rest of the stream instead of seeking back to the start. This has one small side benefit worth calling out: it also means a FIFO/named pipe can now be searched at all, where it previously failed outright (rewinding after the sniff read isn't possible on a pipe either).

The null-byte sniff only catches files that are binary *in that specific way* — plenty of non-NUL content still isn't meant to be printed as text (cache files, compiled artifacts without embedded NULs, etc.), and a search run with `--hidden --no-ignore` deliberately walks into exactly that kind of content. So as a second, independent layer of protection: any control character in a matched or context line — bell, escape, carriage return, and the rest of the C0 control range plus DEL — is escaped as visible `\xHH` text before printing (C1 controls U+0080–U+009F as `\u{9b}` and so on), rather than being sent to the terminal raw. Without this, a match landing inside such a file could ring the terminal bell, overwrite the current line, or in principle inject arbitrary ANSI sequences into your terminal. This only affects what gets *printed*: the query still matches against the original, unescaped content, so a pattern that's meant to match a real control byte still works exactly as before.

File names get the same treatment. A name can contain ESC and other control bytes too, so every path argrep prints (matches, `-l`/`-L`/`-c`, `--files`, and `--debug` messages on stderr) is escaped the same way, with tab and newline escaped as well so one name can't pose as several lines. A file named `x<ESC>]0;PWNED<BEL>.txt` is shown as `x\x1b]0;PWNED\x07.txt`.

## Colors

On a terminal, file names are magenta, line numbers green and each match bold red; errors and warnings on stderr are red and yellow.

- **`--color auto`** (the default) colors a stream only when it goes to a terminal. stdout and stderr are decided separately, so `argrep … 2>err.log` gets no escape codes in the log while results on the terminal stay colored, and `argrep … | less` keeps colored error messages on the terminal.
- **`--color always`** colors even into a pipe or file, e.g. `argrep TODO . --color always | less -R`. **`--color never`** turns color off everywhere. `--colour` works too.
- **Environment**, for `auto` only: `NO_COLOR` (any non-empty value) or `CLICOLOR=0` turns color off, and `CLICOLOR_FORCE=1` turns it on in a pipe. An explicit `--color always|never` beats both.
- `-0` and `--json` output are never colored, whatever `--color` says. Unlike `--bar` in ardisk, `--color` always takes a value (`--color never`, or `--color=never`), so `argrep --color never TODO` can't mistake `never` for the pattern.

## Examples

### Basic search

```
# Search for a term in current directory
argrep "TODO" .

# Search with line numbers
argrep "error" /var/log -n

# Case-insensitive search
argrep "todo" ./src -i -n

# Smart-case: insensitive because it's all lowercase
argrep -S "todo" ./src -n

# Smart-case: sensitive because of the capital T
argrep -S "Todo" ./src -n

# Multiple patterns — matches TODO, FIXME, or HACK
argrep -e "TODO" -e "FIXME" -e "HACK" ./src
```

### Filtering

```
# Only search Rust files
argrep "unwrap" . --include "*.rs"

# Only search log files
argrep "error" /var/log --include "*.log"

# Search multiple levels with specific extension
argrep "panic" . --include "*.rs" -n -i

# Search hidden config files too
argrep "API_KEY" . --hidden --include ".env*"

# Search absolutely everything, including .git's own contents
argrep "TODO" . --hidden --no-ignore

# Only Rust files, using --type instead of --include
argrep "unwrap" . --type rust

# Rust or Python files
argrep "TODO" . --type rust --type python

# Everything except JavaScript
argrep "console.log" . --type-not javascript
```

### Output modes

```
# List only filenames that contain a match
argrep "TODO" . -l

# Count matching lines per file
argrep "error" /var/log --include "*.log" -c

# Invert — show lines that don't contain the query
argrep "ok" ./results.txt -v

# List files missing a required header/marker
argrep -L '^// SPDX-License-Identifier' . --include "*.rs"

# Hand matching files to another command, safe for any file name
argrep -l0 "deprecated_api" src/ | xargs -0 git add
```

### Stdin / pipeline mode

When piped from another command, `argrep` reads from stdin automatically:

```
# Filter process list
ps aux | argrep "rust"

# Filter log output
tail -f /var/log/system.log | argrep "error"

# Chain with other tools
cat access.log | argrep "404" | argrep -v "bot"

# Count matches from stdin
cat app.log | argrep "panic" -c
```

### Combined flags

```
# Find files containing TODOs, case-insensitive, Rust files only
argrep "todo" . -i -l --include "*.rs"

# Show line numbers for errors in logs, count per file
argrep "error" /var/log -c --include "*.log"

# Search with 8 workers on a large codebase
argrep "deprecated" /large/project -j 8 --include "*.py" -n

# Quick benchmark: how much did this run touch? (avoid -q here — it
# stops the whole search at the first match, which would undercount
# the file totals below)
argrep "TODO" /large/project --stats -l

# Debug why a file isn't showing up in results: does the traversal
# engine even see it?
argrep --files --hidden --no-ignore . | grep 'suspect_file'

# Search rotated logs without decompressing them by hand
argrep -z 'OutOfMemoryError' /var/log/app/*.log.gz
```

## Comparison with `grep`

| Task                   | `grep`                                         | `argrep`                                      |
|------------------------|------------------------------------------------|-----------------------------------------------|
| Recursive search       | `grep -r "query" .`                            | `argrep "query" .`                            |
| Case-insensitive       | `grep -ri "query" .`                           | `argrep -i "query" .`                         |
| Smart case             | *(no equivalent — always explicit)*            | `argrep -S "query" .`                         |
| Multiple patterns      | `grep -e "p1" -e "p2" .`                       | `argrep -e "p1" -e "p2" .`                    |
| Patterns from a file   | `grep -rf patterns.txt .`                      | `argrep -f patterns.txt .`                    |
| Fixed string           | `grep -rF "query" .`                           | `argrep -F "query" .`                         |
| Whole word             | `grep -rw "query" .`                           | `argrep -w "query" .`                         |
| Whole line             | `grep -rx "query" .`                           | `argrep -x "query" .`                         |
| Replace in output      | `grep -r "old" . \| sed 's/old/new/g'`         | `argrep "old" . -r "new"`                     |
| Quiet (exit code only) | `grep -rq "query" .`                           | `argrep -q "query" .`                         |
| Only matched text      | `grep -rho "query" .`                          | `argrep -o "query" .`                         |
| Limit matches          | `grep -rm 1 "query" .`                         | `argrep -m 1 "query" .`                       |
| Exclude files          | `grep -r --exclude='*.min.js' "query" .`       | `argrep --exclude '*.min.js' "query" .`       |
| Exclude directories    | `grep -r --exclude-dir=node_modules "query" .` | `argrep --exclude-dir node_modules "query" .` |
| Show line numbers      | `grep -rn "query" .`                           | `argrep -n "query" .`                         |
| Context lines          | `grep -C 2 "query" .`                          | `argrep -C 2 "query" .`                       |
| Files only             | `grep -rl "query" .`                           | `argrep -l "query" .`                         |
| Files without match    | `grep -rL "query" .`                           | `argrep -L "query" .`                         |
| NUL-separated names    | `grep -rlZ "query" . \| xargs -0 …`            | `argrep -l0 "query" . \| xargs -0 …`          |
| Machine-readable       | *(no equivalent)*                              | `argrep --json "query" .`                     |
| Search hidden files    | `grep -r "query" .` (no flag needed) *         | `argrep --hidden "query" .`                   |
| Count per file         | `grep -rc "query" .`                           | `argrep -c "query" .`                         |
| Invert match           | `grep -rv "query" .`                           | `argrep -v "query" .`                         |
| File type filter       | `grep -r --include="*.rs" "query" .`           | `argrep --include "*.rs" "query" .`           |
| Named file type        | *(no equivalent — spell out the glob)*         | `argrep --type rust "query" .`                |
| List files, no search  | `find . -type f` **                            | `argrep --files .`                            |
| Search gzip files      | `zgrep "query" file.log.gz`                    | `argrep -z "query" file.log.gz`               |
| Skip binary files      | `grep -rI "query" .`                           | automatic                                     |
| Skip node_modules      | `grep -r --exclude-dir=node_modules`           | automatic                                     |
| Pipe from stdin        | `cmd \| grep "query"`                          | `cmd \| argrep "query"`                       |

\* GNU `grep` never skips dotfiles on its own — `argrep` does, by default, so `--hidden` is the flag that makes it behave like plain `grep` in this one respect.

\*\* `find . -type f` lists every file unconditionally — it doesn't know about `argrep`'s own filters (`.gitignore`, `--hidden`'s default skip, `--type`, etc.), so it's the closest single-command equivalent rather than a like-for-like match. `argrep --files` is really `ripgrep`'s `rg --files` under a different name.

## Key advantages over `grep`

- **Parallel traversal** — scales with CPU cores, significantly faster on large codebases
- **Binary skipping** — no `-I` flag needed, binaries are automatically detected and skipped
- **Smart ignores** — `.git/`, `node_modules/`, `.gitignore`d build output (such as Cargo's `target/`) and dotfiles skipped automatically (opt back in with `--no-ignore` and/or `--hidden`)
- **stdin support** — works as a drop-in in pipes without any special flags
- **Colored output** — matched filenames in magenta, line numbers in green, query highlighted in red; `--color` decides per stream, so `2>err.log` never gets escape codes

## How searching works

Each worker reads a file in 256 KiB blocks and runs the regex over a whole block of complete lines at once, which lets the regex engine use its fast literal scanning (SIMD where the CPU has it). Lines before the first hit in a block are skipped after only counting their newlines (for line numbers); the line with a hit, and the ones after it, go through the per-line search, so every output mode behaves exactly as before. Searches with few matches are several times faster than line by line (on an 850 MB tree, 2.9 s became 0.6 s).

The per-line search is still used for the whole file with `-v` and with context (`-A`/`-B`/`-C`), with `--max-line-size` set below 256K, and for patterns using `\A`, `\z` or `(?-m)`. Within a block, skipping also stops before a line with invalid UTF-8, and, if the pattern has `$`, before a line ending in `\r\n`, since those lines are matched slightly differently on their own.

### Output order

Files are searched in parallel, but each file's results are printed together, as one block: lines of different files are never mixed, in text output (with or without `-C`/`-A`/`-B`) as in `--json`. Within a file, lines come out in order; the files themselves come out in no particular order (`argrep ... | sort` for a stable order).

To keep them together, a worker holds a file's results until the file is done, up to about 1 MiB of output. A file with more output than that is then printed as it is searched, while the other workers' files wait for it. A single file is always printed as it is searched, as is a FIFO or device named as a `PATH`, which may never end.

### Output buffering

When stdout is a pipe or a file, argrep collects its output in a 64 KiB buffer instead of writing every line on its own: a search printing 383,273 lines used to make one `write` call per line, and now makes about 400, which more than halved its time (1.21 s → 0.53 s on a 258 MB file). Everything is written out before `--stats`/`--debug` output and before argrep exits, so nothing is lost or reordered.

Output is still written line by line to a terminal, and when argrep reads stdin, which is often a live stream (`tail -f app.log | argrep ERROR | ...`). To get the same when searching files into a pipe whose reader wants each line as soon as it is found, pass `--line-buffered`, as with grep and ripgrep.

## Exit codes

| Code | Meaning                                                                                                                                                 |
| ---- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `0`  | Success — every file was read, matches or not                                                                                                           |
| `1`  | A `PATH` does not exist, a file or directory could not be read (permission denied, I/O error), an invalid regex `QUERY`, or another config error (e.g. invalid `--include` glob) |
| `2`  | Invalid CLI usage — bad or missing flag (e.g. `-j 0`, missing `QUERY`)                                                                                  |

**Closed output.** When the reader of stdout goes away (`argrep ... | head`), argrep stops at once and exits with `0`, quietly: that is a normal way to cut output short. If writing fails for another reason (disk full, an I/O error on a redirected file), argrep prints `error: cannot write output: ...` and exits with `1`.

A nonzero exit from an unreadable file doesn't mean the search stopped: every file that *could* be read is still searched and its matches printed. Run with `--debug` to see which paths failed and why; without it you still get a one-line summary and the nonzero exit code, so it can't be mistaken for "no matches found".

**With `-q`/`--quiet`, the exit-code meaning changes** to match grep's own convention instead of the table above:

| Code | Meaning (only when `-q` is set)                                                                    |
|------|----------------------------------------------------------------------------------------------------|
| `0`  | At least one match was found                                                                       |
| `1`  | No matches were found (no error)                                                                   |
| `2`  | An error occurred — invalid regex, invalid `--include` glob, or a file/directory could not be read |
