# ADR-0003: Interactive downloader

**Date decided:** 2026-12-01
**Status:** Proposed
**Author:** Sudip Ghimire
**Related issues:**
[#7](https://github.com/ghimiresdp/furl-cli/issues/7) (resume),
[#43](https://github.com/ghimiresdp/furl-cli/issues/43) (progress bars cut off)

---

## Context

Today `furl` is fire-and-forget. `main.rs` parses arguments, builds a
`Downloader`, calls `download()`, and waits. While it runs, the user
can only watch or press Ctrl+C. Several current behaviours get in the
way of an interactive experience:

- **No preview before the transfer.** `Downloader::download()` probes
  the server (`Range: bytes=0-0`), picks a filename, and creates the
  file in one call. The caller never sees the name, size, or range
  support before the file is written, so it cannot ask the user
  anything.
- **Existing files are silently overwritten.** `File::create` truncates
  any file that already has the target name.
- **The engine prints to stdout.** `engine.rs` calls `println!` for
  "Downloading …", "file size: …", "Created N chunks …", and other
  messages. That is wrong for embedders (ADR-0001's goal) and breaks a
  live terminal UI, whose redraws get mixed with stray lines.
- **One progress bar per chunk.** `GraphicalProgressReporter` adds one
  bar per chunk to a `MultiProgress`. A 1 GB file at the default 10 MB
  `max_chunk_size` makes ~100 bars, and those beyond the terminal height
  are never shown ([#43](https://github.com/ghimiresdp/furl-cli/issues/43)).
  There is no overall bar, speed, or ETA.
- **No control while running.** The user cannot pause, cancel cleanly,
  or change the thread count. A failed chunk aborts the whole download
  and `fetch_into` deletes the file, so all progress is lost.
- **No record of past downloads.** Once pause and resume exist, a user
  who quits with a partial file has no way to find it again, short of
  remembering where it was saved.

The engine's worker pool already has a useful shape: a fixed number of
workers pull the next chunk index from a shared `AtomicUsize`. That
queue makes pause and cancel cheap, because workers can check a shared
control state between chunks.

---

## Decision

An interactive downloader is built in five layers. Each layer ships on
its own, and each one depends only on the layers before it. Layers 1–4
touch the engine; Layer 5 (download history) lives entirely in
`furl-cli`.

```
┌───────────────────────────────────────────────────────────┐
│ furl-cli                                                  │
│   prompts (dialoguer)   live view (indicatif)   keys      │
│          │                     ▲                (crossterm)│
│          ▼                     │ events          │         │
├──────────┼─────────────────────┼─────────────────┼─────────┤
│ furl-core│                     │                 ▼         │
│   probe() ──► DownloadPlan ──► fetch(plan, control) ◄─ DownloadControl
│                                   │                        │
│                          ProgressReporter (+ new hooks)    │
└───────────────────────────────────────────────────────────┘
```

Terminal libraries (`dialoguer`, `crossterm`) are dependencies of
`furl-cli` only. `furl-core` gains no new dependencies, which keeps
ADR-0001's promise of a lean core. Some `tokio` features must be declared
where they are used: `sync` and `time` in `furl-core` (today they are on
only because `reqwest` enables them), and `signal` and `time` in
`furl-cli`.

### Layer 1: Split probing from fetching (furl-core)

`download()` becomes a thin wrapper over two public steps:

```rust
/// What the server told us, before anything is written to disk.
pub struct RemoteFile {
    pub url: String,                  // as requested, not the redirect target;
                                      // credentials removed
    pub suggested_name: Option<String>, // Content-Disposition, then url path;
                                        // already a safe, bare file name
    pub size: Option<u64>,
    pub accepts_ranges: bool,         // 206 + Content-Range on the probe
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// What the caller decided to do with it.
pub struct DownloadPlan {
    pub dest: PathBuf,                // full path, already conflict-resolved
    pub threads: u8,
    pub max_chunk_size: u64,
    pub on_existing: ExistingFile,    // Overwrite | Resume | Fail
    pub resume: Option<ResumeState>,  // see Layer 4; None for a fresh download
}

impl Downloader {
    pub async fn probe(&self) -> Result<RemoteFile, Error>;
    pub async fn fetch(&mut self, remote: &RemoteFile, plan: DownloadPlan,
                       control: DownloadControl) -> Result<Summary, Error>;

    // unchanged signature, now: probe → default plan → fetch
    pub async fn download(&mut self, path: &str, filename: Option<String>,
                          threads: Option<u8>) -> Result<(), Error>;
}
```

All `println!` calls leave the engine. The information moves into
`RemoteFile`, the `Summary` return value, and reporter events. The CLI
decides what to print.

**Every request goes to the original URL**, as today, and follows its
redirects again. The redirect target is never requested directly or
saved, for two reasons:

- Basic Authentication credentials would be sent to whatever host the
  redirect points to.
- Redirect targets are often signed links that expire. A GitHub release
  asset, for example, redirects to a link that is valid for about an
  hour, so a later retry or resume would fail.

**Errors get a type.** Today they are plain strings, so the CLI cannot
tell a `401` (ask for a password) from a dropped connection (offer to
resume). `Error` above stays `Box<dyn std::error::Error + Send + Sync>`,
so signatures do not change, but the engine boxes a public type that
callers can get back with `downcast_ref`:

```rust
#[non_exhaustive]
pub enum DownloadError {
    Status { code: u16, url: String }, // 4xx/5xx
    Network(String),                   // connection failed, dropped, timed out
    BadRange(String),                  // not the byte range that was requested
    FileChanged,                       // the server's file has changed
    Exists(PathBuf),                   // ExistingFile::Fail
    Cancelled,
    Io(std::io::Error),
}
```

**Later layers must not break the API.** `RemoteFile`, `DownloadPlan`,
and `Summary` are `#[non_exhaustive]`, and `DownloadPlan::new(dest)`
fills in defaults, so Layer 4 can add `resume` without a breaking
release. `fetch` takes a `DownloadControl` from the start, although it
does nothing before Layer 3.

### Layer 2: Aggregate progress and richer events

New `ProgressReporter` hooks get **default no-op bodies**, so existing
implementors (including `examples/`) keep compiling:

```rust
pub trait ProgressReporter: Send + Sync {
    fn on_start(&self, chunk_index: usize, total_bytes: u64);
    fn on_progress(&self, chunk_index: usize, bytes_downloaded: u64);
    fn on_finish(&self, chunk_index: usize);

    // new, all defaulted
    fn on_plan(&self, _remote: &RemoteFile, _layout: &ChunkLayout) {}
    fn on_retry(&self, _chunk_index: usize, _attempt: u32, _err: &str) {}
    // Running/Paused/Cancelling/Done/Failed
    fn on_state(&self, _state: DownloadState) {}
}

#[non_exhaustive]
pub struct ChunkLayout {
    pub chunks: usize,
    pub chunk_size: u64,
    pub workers: usize,
    pub resumed: u64,     // bytes already in the file (Layer 4)
}
```

`on_plan` fires once, before the file is created. `on_retry` and
`on_state` are added together with Layer 3, and `resumed` with Layer 4,
because nothing would report them before that.

`on_finish` already fires only after the chunk has been written and
flushed. That becomes a documented guarantee, so resume (Layer 4) needs
no extra hook to know what is in the file.

The dashboard is a new reporter in `furl-cli`. The simpler
`GraphicalProgressReporter` in `furl-core` (behind the `progress`
feature) stays as it is for library users.

The CLI's reporter becomes a dashboard rather than a stack of bars:

```shell
 furl  ubuntu-26.04-desktop-amd64.iso
 ───────────────────────────────────────────────────────────────
 ████████████████████████░░░░░░░░░░░░░░  2.31 / 3.80 GiB   60.8%
 48.2 MiB/s   ETA 0:31   workers 8/8   chunks 231/390   retries 1

 #1 ███████████████████████████████████████░░░░░░░░  7.9/10.0 MiB
 #2 ████████████████████░░░░░░░░░░░░░░░░░░░░░░░░░░░  4.1/10.0 MiB
 #3 ██████████████████████████████████████████░░░░░  9.2/10.0 MiB
 …
 #8 ██████████████████████░░░░░░░░░░░░░░░░░░░░░░░░░  4.7/10.0 MiB

 [p] pause  [c] cancel  [q] quit, keep partial  [?] help
```

- One **total** bar, with speed, ETA, and counters, is always shown.
- **Worker lanes** (one per *worker*, not per chunk) show what is in
  flight. Their number is bounded by `threads`. Reporter events carry
  chunk indices, not worker ids, so the reporter keeps a pool of lanes:
  `on_start` takes a free lane for the chunk and `on_finish` releases
  it. At most `threads` chunks run at once, so the pool never runs out
  and the engine does not need to change. A retried chunk keeps its lane:
  the engine calls `on_retry`, not `on_start` again.
- **Lanes never use more rows than the terminal has.** `-t` allows up to
  255 workers, so only the first lanes that fit are shown. The total bar is
  at the top and always counts every worker.
- The total bar starts at `resumed`, so a resumed download continues
  where it stopped instead of at 0%.
- When the size is unknown, `on_start` reports a total of `0`. The
  dashboard then shows a spinner, the bytes received, and the speed.
- On a terminal narrower than ~80 columns, or with `--compact`, only
  the total bar is shown.
- When stderr is not a TTY, the output is plain line logging (no
  redraws), which is friendly to CI and pipes.

### Layer 3: Runtime control (furl-core + CLI keys)

```rust
#[derive(Clone)]
pub struct DownloadControl { /* tokio::sync::watch<ControlState> */ }

impl DownloadControl {
    pub fn pause(&self);
    pub fn resume(&self);
    pub fn cancel(&self, keep_partial: bool);
}
```

The worker count is fixed for the lifetime of a download. It is chosen
up front with `-t`, the config file, or the `-i` wizard (see
Alternative D for why it cannot be changed while running).

How the engine honours each action:

#### Pause (`p`)

- Each worker waits on the `watch` before its next `stream.next()` read.
- The engine writes received data to the file every 1 MB, so a paused
  worker holds at most about 1 MB in memory.
- If the server drops the idle connection, the chunk is requested again
  from `start + downloaded` and writing continues at that position.
- A download without range support (unknown size, single stream)
  cannot continue from the middle. If its connection drops while
  paused, it restarts from zero, and the user is told.

#### Cancel (`c` / `q` / Ctrl+C)

- Workers stop pulling new indices. A worker in the middle of a chunk
  leaves it through `tokio::select!` on the control `watch` and drops
  its stream. The chunk counts as not downloaded, even though part of it
  may already be in the file.
- With `keep_partial`, the file and resume state are kept (see
  Layer 4).
- Without it, the existing cleanup path deletes the file.
- Outside a terminal there is no raw mode, so Ctrl+C arrives as a
  normal signal. The CLI handles it with `tokio::signal::ctrl_c()` and
  maps it to `cancel(keep_partial = true)` too.

#### Retry (automatic)

- A failed chunk is retried up to N times with exponential backoff, and
  `on_retry` fires on each attempt.
- The download fails only after the last retry, replacing today's abort
  on the first error. The other workers are then stopped.
- Network errors, 5xx, `408`, and `429` are retried, and `Retry-After` is
  respected. Other 4xx responses are not.
- **A stalled connection counts as a failure.** Without a read timeout,
  a server that stops sending keeps a worker waiting forever and no retry
  ever starts. The engine limits each read to 30 seconds with
  `tokio::time::timeout`; time spent paused does not count.
- **A chunk's last write and its flush must happen under one file lock.**
  `tokio`'s `File` writes in the background and reports a failed write to
  whoever uses the file next. Today the lock is released in between, so
  chunk A's failed write can be reported to chunk B while A's own flush
  succeeds. That is harmless while any error fails the whole download,
  but with retries or resume, A would count as complete with its data
  missing. The simplest fix is to flush inside `write_at`.

#### What a failure leaves behind

Today `fetch_into` deletes the file on any error, so that an error page
(for example a `401` body) is never saved as the download. An error page
still never reaches the file, because error responses, and responses
without the requested range, are rejected before anything is written.
What happens to the file depends on what is in it:

- **No chunk has finished**: the file and its resume state are deleted,
  as today.
- **At least one chunk has finished**, now or in an earlier run: the
  partial file and resume state are kept, whatever the error was. A
  mistyped password on `furl resume` or an expired link must not destroy
  hours of progress.

The CLI reads keys with `crossterm::event::EventStream` in a
`tokio::select!` alongside the download future. Keys are enabled only
when stdin **and** stderr are TTYs and `--no-input` is not set.

**Raw-mode caveats** (these must be handled, not discovered later):

- On Linux and macOS, crossterm's raw mode also turns off output
  processing, so the terminal stops turning `\n` into `\r\n`. Any stray
  `println!` produces staircase output, which is one more reason Layer 1
  removes the engine's prints. On Windows, raw mode only changes input.
- **indicatif is not affected**, as far as tested. indicatif 0.18.6 drew
  a three-line `MultiProgress` correctly on Linux with output processing
  (`OPOST`) off. macOS and the real dashboard still have to be checked at
  the start of Layer 3. If either breaks, there are two options:
  - turn `OPOST` back on after enabling raw mode, on Unix only; or
  - skip full raw mode and turn off only line buffering and echo
    (`ICANON`, `ECHO`). This keeps output processing and leaves Ctrl+C
    as a normal signal.
- Full raw mode disables SIGINT, so Ctrl+C arrives as a key event. Map
  it to `cancel(keep_partial = true)`.
- Raw mode must be restored on every exit path: a guard type with
  `Drop`, plus a panic hook.

### Layer 4: Resume (engine in furl-core, file in furl-cli)

Resuming is split so that `furl-core` stays free of new dependencies:
the engine knows *how* to resume, and the CLI decides *where* the state
is saved.

**In furl-core**, the engine takes the saved state as plain data and
reports progress through a hook. It never reads or writes the file
itself:

```rust
pub struct ResumeState {
    pub size: u64,
    pub chunk_size: u64,            // chunk size of the original run
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub completed: Vec<usize>,      // chunk indices fully written
}
```

- `DownloadPlan::resume` carries it. The engine skips the completed
  chunks and downloads the rest.
- The file is opened without truncating it.
- `on_finish(index)` tells the caller which chunks are in the file.
- **The saved `chunk_size` is reused, never recomputed.** Chunk size
  depends on the thread count
  (`min(file_size / threads, max_chunk_size)`), so resuming with a
  different `-t` would otherwise map the saved chunk indices to
  different byte ranges and corrupt the file. Only the number of
  workers changes on resume.
- Resume works at **chunk granularity**: a chunk that was only partly
  downloaded is downloaded again. See Alternative C.

**In furl-cli**, a sidecar `file.iso.furl` next to `file.iso` stores the
state as TOML, using the `toml_edit`/`serde` the CLI already has:

```toml
url = "https://…"                # original url, credentials removed
size = 4080218112
chunk_size = 10485760
etag = "\"5f3a…\""
last_modified = "Tue, 10 Nov 2026 …"
completed = [0, 1, 2, 5, 6, 9]   # chunk indices fully written
```

- **The first sidecar is written in `on_plan`, before the file exists.**
  The engine creates the file at its full size, so after a crash a
  partial file without a sidecar would look like a finished download.
- The CLI rewrites the sidecar on each `on_finish` (temp file + rename,
  as in Layer 5).
- The sidecar is deleted on success, and together with the partial file.
- `user:pass@` is removed from the URL, as in the history (Layer 5). A
  URL can still hold a token in its query string, so on Unix the sidecar
  is readable only by its owner (`0600`).

**Checking that the server's file has not changed:**

- On resume, the CLI sends a **normal probe** and compares its size,
  ETag, and Last-Modified with the sidecar. If any of them changed, the
  download restarts from scratch and the user is told.
- `If-Range` is **not** sent on the probe. The probe asks for
  `bytes=0-0`, and with a changed file the server would answer `200`
  and start sending the whole file.
- Each chunk request carries `If-Range: <etag>` as a guard, but **only
  with a strong ETag**. Weak ones (`W/"…"`) are not allowed in `If-Range`
  (RFC 9110, section 13.1.5): a server may answer `200` every time, which
  would look like a changed file on every attempt.
- The total size in each chunk response, and its ETag and Last-Modified
  if it has them, are compared with the probe. This also covers servers
  without a strong ETag.
- Only `206` is accepted for a chunk, or `200` when that chunk is the
  whole file. If the file changed, the engine stops with `FileChanged` and
  the CLI starts over **once**. If it changes again, the download fails
  instead of looping.
- Resume needs `accepts_ranges` and a sidecar. Without either, the file
  is handled like any other existing file (see `--on-existing` below).
  "Resume" never turns into "overwrite" on its own.

### Interactive pre-flight (CLI)

`furl -i [URL]` (`--interactive`) runs a short wizard built with
`dialoguer` (from the same `console` family as `indicatif`, so the
styling is consistent):

```shell
? URL › https://releases.example.com/ubuntu-26.04-desktop-amd64.iso
  ✔ 3.80 GiB · application/x-iso9660-image · ranges supported

? Save as › ubuntu-26.04-desktop-amd64.iso
? Directory › ~/Downloads              (from config: download_dir)
? Workers › 8                          (from config: threads)

! ~/Downloads/ubuntu-26.04-desktop-amd64.iso already exists (1.2 GiB, partial)
? What now? ›
❯ Resume (31% done, same ETag)
  Rename to ubuntu-26.04-desktop-amd64 (1).iso
  Overwrite
  Skip
```

Rules:

- Every prompt is pre-filled from CLI flags, then the config file, then
  the probe result. Pressing Enter all the way through behaves exactly
  like non-interactive `furl URL`.
- A flag passed explicitly (for example `-t 16`) skips its prompt.
- The probe runs once and its result is shown *before* anything is
  written.
- A file is offered as "partial" when it has a sidecar. Its progress
  comes from there, because the file itself already has its full size.
- `~` is expanded in the directory prompt and in `download_dir`, where no
  shell does it.
- If basic auth is needed, a 401 on the probe offers a username prompt
  plus the existing `rpassword` prompt, instead of failing.
- Without `-i`, nothing prompts, except the existing-file conflict on a
  terminal: stdin **and** stderr are TTYs and `--no-input` is not set, the
  same rule as for the keys in Layer 3.
- Otherwise the conflict follows `--on-existing
  {resume,rename,overwrite,fail}`. The default is `resume` when the file
  has a sidecar for the same URL, so a script can simply be run again
  after an interruption, and `fail` in every other case, so files are
  never silently clobbered. This is a behaviour change from today and
  needs a release note.

Only `furl -i` starts the wizard without a URL. A bare `furl` shows the
home screen described in Layer 5.

### Layer 5: Download history (furl-cli only)

Two new commands let users find downloads again, wherever they were
saved:

```shell
$ furl list
ID      PROGRESS          STATUS       SIZE        FILE                              UPDATED
a3f9c2  ██████░░░░   61%  running      3.80 GiB    ~/Downloads/ubuntu-26.04.iso
7c1e08  █████░░░░░   51%  paused       2.00 GiB    /mnt/c/Users/me/data.tar.zst
91e4aa  ████░░░░░░   45%  interrupted  900 MiB     ~/.someAppData/cache/model.bin    2 h ago
04bd17  ██████████  100%  completed    45.0 MiB    ~/Downloads/report.pdf            yesterday

$ furl resume 91e4aa
```

Rows use the same format as the home screen (see "Row format" below).
`furl list` shows every record; the home screen shows only the ones
that need attention.

`furl resume <id>` re-runs the download with the record's URL and
destination, and Layer 4's sidecar does the rest. IDs can be shortened
to any unique prefix, as with git. IDs are 6 hex characters hashed from
the destination and start time with std's hasher, so no random-number
crate is needed; a clash with an existing record is simply rehashed.

For a download that used Basic Authentication, the record keeps the
**username only**. `furl resume` asks for the password again with the
existing `rpassword` prompt.

This layer belongs to the `furl` binary only. `furl-core` does not
change: the CLI builds its records from the Layer 2 reporter events.
Programs that embed the library keep their own records. Only programs
that run the `furl` binary are recorded.

#### Storage: one file per download

Records live in one central folder per user, found with
`dirs::data_local_dir()`:

```text
~/.local/share/furl/downloads/     (Linux; %LOCALAPPDATA%\furl\downloads on Windows)
  a3f9c2.toml
  7c1e08.toml
```

`data_local_dir()` is used rather than `data_dir()` because on Windows
the latter is the *roaming* AppData folder, which can follow a user to
other machines, while these paths only make sense on this one.

```toml
id = "a3f9c2"
url = "https://releases.example.com/ubuntu-26.04-desktop-amd64.iso"
dest = "/home/me/Downloads/ubuntu-26.04-desktop-amd64.iso"
state = "running"     # running | paused | stopped | completed | failed | cancelled
size = 4080218112     # omitted when unknown
accepts_ranges = true # whether it can be resumed
downloaded = 2480000000
username = "alice"    # only when Basic Authentication was used; never a password
pid = 48213
started_at = 1764583331   # Unix seconds
updated_at = 1764583420   # Unix seconds
error = ""            # set when state = "failed"
```

Timestamps are Unix seconds rather than TOML date-times. Writing a
date-time from `SystemTime`, and showing "2 h ago", would otherwise need
a date crate such as `time` or `chrono`; with plain seconds, both are a
few lines of arithmetic.

- Each `furl` process writes **only its own file**, so concurrent
  downloads never write the same file.
- Every write goes to a temp file that is then renamed over the record,
  so a crash never leaves a half-written record.
- A running download rewrites its record about every 2 seconds, which
  gives `furl list` live progress.
- **A running download holds a lock**, through `File::try_lock` from std
  (Rust 1.89 or later), on a `.lock` file in the same folder. The file is
  named after a hash of the destination's real path, so two `furl`
  processes of one user cannot write to the same file, however they were
  started. The lock is taken even with `--no-history`.
- `furl list` reads the folder and sorts by `updated_at`. It never
  searches the filesystem, so it stays fast no matter where files went.
- Uses `toml_edit` and `serde`, which `furl-cli` already depends on. No
  new dependencies.
- Access goes through a small `DownloadStore` trait (`list`, `get`,
  `upsert`, `remove`). If a queue, daemon, or search is added later,
  SQLite can replace the folder without touching the commands.

#### Statuses

The stored `state` is what the process last wrote. The status shown by
`furl list` is worked out when the list is read, because a process
cannot report its own crash:

- **running / paused**: `state` is `running` or `paused`, and the lock is
  held.
- **interrupted**: `state` is `stopped` (the user quit and kept the
  partial file), or it is `running`/`paused` but nobody holds the lock
  (the process crashed or was killed). Resumable.
- **completed**, **failed**, **cancelled**: shown as stored.
- **missing**: a completed download whose file no longer exists.
- **not resumable**: an interrupted download whose partial file or
  sidecar no longer exists, or whose server does not support ranges.
- A **failed** download that kept its partial file (see Layer 3) can
  also be picked up with `furl resume`.

The operating system releases the lock when a process ends, however it
ends. The alternatives are less reliable: process IDs are reused, and a
timestamp that has not changed for a while may just mean that the
process is suspended (Ctrl+Z, a sleeping laptop). Resuming that download
would put two processes on the same file. `pid` is kept for display and
debugging only.

#### Downloads in different locations

The record stores where the file went, so a download under `/home`,
`/mnt/c`, or `~/.someAppData` is just a path inside a record.

- **Paths are made absolute once, at start.** `-o .`, `-o ~/x`, and
  relative paths are resolved before the record is written, so
  `furl resume` works from any folder.
- **Moved or deleted files are not tracked.** furl does not watch the
  filesystem. `furl list` checks each path when it runs and shows
  `missing` or `not resumable`.
- **Records are never removed because a file is missing.** A drive that
  comes and goes (`/mnt/usb`, a network share, `/mnt/c` while WSL is
  stopped) may only be unreachable for now. Records are removed only by
  age (completed ones after ~30 days) or by `furl list --clear`.
- **The same destination twice.** If an unfinished record already points
  to the same path, furl reuses it and resumes instead of creating a
  duplicate. If that download is still running or paused, furl stops with
  an error that names its ID. The same goes for `furl resume <id>`.
- **WSL and Windows keep separate lists.** Linux `furl` in WSL uses
  `~/.local/share/furl`, Windows `furl.exe` uses `%LOCALAPPDATA%\furl`, and
  neither can use the other's paths. This is documented, not fixed.
- **`sudo furl` writes to root's list**, not the user's. Documented.

#### Privacy

The list is effectively a log of everything downloaded and where it
went.

- `user:pass@` is removed from URLs before they are saved. Passwords
  from `-u` are never written to disk, as today.
- On Unix, the list folder is created readable only by its owner
  (`0700`). On Windows, the user-profile folder's default permissions
  already limit it to the user.
- Tokens in a query string cannot be recognised reliably and are saved
  with the URL. Documented.
- `--no-history` and a `history = false` config option skip recording,
  for scripts and apps that call the `furl` binary.

#### Configuration

`history` and `home` (see below) are settings of the CLI, not of the
engine. Today the config file is `furl-core`'s `DownloadConfig`, and
`furl config <key> <value>` writes back only the three keys it knows, so
it would delete these two. `furl-cli` gets its own config type that
contains a `DownloadConfig` plus the CLI's keys. The file format does not
change.

#### Bare `furl`: home screen

A bare `furl` is the first thing many new users type, and it is where
furl can stand apart from curl and wget, which answer with a terse usage
line. Instead of clap's `arg_required_else_help`, `main` prints a **home
screen**: a static snapshot, like `git status`. It prints once and
exits. It is not a TUI, nothing updates, and there are no key controls.

The screen has two states. Both start with the same one-line header and
end with the same footer, so help is always one command away.

**Nothing needs attention** (first run, or every download finished):
the header, clap's short help with examples, and the footer.

```shell
$ furl
 furl 0.11.0 · fast, resumable downloads

Usage: furl [OPTIONS] [URL] [COMMAND]

Commands:
  config  view or manage furl's configuration
  list    show downloads
  resume  continue an interrupted download

Options:
  -o, --out <OUT>                output directory
  -f, --filename <FILENAME>      output filename
  -t, --threads <THREADS>        number of threads
  -c, --chunksize <CHUNKSIZE>    maximum size of a download chunk
  -u, --user <USER[:PASSWORD]>   HTTP Basic Authentication
  -i, --interactive              guided download
  -h, --help                     print help
  -V, --version                  print version

Examples:
  furl https://example.com/file.iso
  furl https://example.com/file.iso -o ~/Downloads
  furl -i

Run `furl --help` for full descriptions of every option.
```

**Downloads need attention** (running, paused, or interrupted): the
header, those downloads, suggested next commands, and the footer.

```shell
$ furl
 furl 0.11.0 · fast, resumable downloads

 a3f9c2  ██████░░░░  61%  running      ubuntu-26.04.iso
 7c1e08  █████░░░░░  51%  paused       data.tar.zst
 91e4aa  ████░░░░░░  45%  interrupted  model.bin          2 h ago

 furl resume 91e4aa    pick up where it stopped
 furl list             all downloads, including completed
 furl <URL>            start a new download

Run `furl --help` for usage and options.
```

When more than five downloads need attention, the first five are shown,
followed by `…and N more, run furl list`.

Rules:

- **The help is generated, never hand-written.** The short help comes
  from clap's `print_help` (one-line summaries), so it cannot drift from
  the real flags. `furl --help` keeps `print_long_help` (full
  descriptions), so the footer points to something more detailed.
- **Examples live in clap's `after_help`.** They are defined once and
  appear both on the home screen and in `furl --help`.
- **The download list replaces the help; it is not stacked above it.**
  Stacking would push the downloads off the top of a normal terminal.
  The footer covers help.
- **Only downloads that need attention are listed.** Completed, failed,
  and cancelled downloads stay in `furl list`. This keeps the screen
  short and limits how much history is on display.
- **New users never see an empty table.** With nothing to list, they
  get the help and examples.
- **Scripts are unaffected.** When stdout is not a terminal, a bare
  `furl` prints the standard usage to stderr and exits with code 2. A
  script that runs `furl $URL` with an empty `$URL` must fail, not
  print a home screen and succeed.
- **On a terminal the home screen exits with code 0.** It is a normal
  command, not a usage error.
- **It can be turned off.** `history = false` drops the download list
  (the help state is always shown). `home = "help"` in the config
  restores plain help for users who prefer it.

#### Row format

The home screen and `furl list` share one row format:

```shell
 a3f9c2  ██████░░░░  61%  running      ubuntu-26.04.iso
 7c1e08  █████░░░░░  51%  paused       data.tar.zst
 91e4aa  ████░░░░░░  45%  interrupted  model.bin          2 h ago
```

- **Bar, percentage, then one status word**, aligned as a column. The
  word makes it clear the row is a saved state, not a live bar.
- **Words, not emoji.** Emoji such as `⏸️` take one or two columns
  depending on the terminal, which misaligns the file names. Some fonts
  and Windows consoles also show them as boxes, and they read poorly in
  bug reports, logs, and screen readers.
- **Colour on the status word only**: running in cyan, paused in
  yellow, interrupted in red. The word carries the meaning, so colour is
  optional.
- **Plain fallback.** With `NO_COLOR` set, or on a terminal without
  Unicode, colour is dropped and the bar becomes `######----`. The
  `console` crate that comes with `indicatif` detects both.
- **Age only on rows that are not live**, such as `2 h ago` on an
  interrupted row. Running and paused rows update every few seconds, so
  an age would only add noise.
- **Unknown size**: the bar and percentage are replaced by the bytes
  downloaded so far, for example `412 MiB`.

---

## Consequences

### Positive

- Users see what they are about to download and where it will go before
  any byte is written.
- Large downloads become readable (one total bar plus bounded lanes),
  controllable (pause, cancel), and survivable (retries and
  resume).
- `furl-core` gets cleaner. It no longer prints, it exposes
  `probe`/`fetch`/`DownloadControl` that GUI and game-engine embedders
  can use too, and it adds no dependencies.
- Paused and interrupted downloads can always be found again with
  `furl list` and picked up with `furl resume`, wherever they were
  saved.
- A bare `furl` gives new users help and examples, and regular users the
  state of their downloads, without breaking scripts.
- Every layer is additive: `download()` and the existing three
  reporter methods keep working.

### Negative / trade-offs

- Two new CLI dependencies (`dialoguer`, `crossterm`), which increase
  binary size and build time. `console` also becomes a direct dependency;
  `indicatif` already brings it in.
- Terminal raw mode is fiddly across platforms (Windows console, tmux,
  and so on) and needs manual testing on each target in `release.yml`.
- Pausing holds open connections, and about 1 MB of memory per worker.
- The default for existing files moves from "overwrite" to "fail" (or
  "resume" for a partial file) when not on a TTY. This is a visible
  behaviour change.
- The history folder records URLs and paths, which some users will
  consider sensitive. Mitigated by owner-only permissions, credential
  stripping, and `--no-history`.
- History is per OS user and per environment (WSL and Windows do not
  share it).
- A bare `furl` on a terminal now depends on saved state and exits with
  code 0 instead of clap's 2. Scripts (non-terminal stdout) keep the
  old behaviour.

---

## Alternatives considered

### A: Full-screen TUI with `ratatui`

This allows richer layouts (chunk heat-map, log pane, queue).
**Rejected for now.** It needs an alternate screen and its own event
loop, replaces `indicatif` entirely, and is more than a single-file
downloader needs. The Layer 2 event hooks would let a `ratatui` front
end be added later without engine changes.

### B: Make interactive mode the default on a TTY

**Rejected.** `furl URL` should stay predictable and scriptable.
Passive key controls are always on in a TTY because they never block.
Prompts that wait for the user are opt-in with `-i`.

### C: Resume inside a chunk

The engine writes to the file every 1 MB, so a resumed download could
continue in the middle of a chunk instead of starting that chunk again.
**Deferred.** The sidecar would need a position for every active chunk
and an update for every 1 MB written, on top of a flush each time.
Chunk-level resume loses at most `threads × max_chunk_size` of work,
which is 40 MB with the defaults. Someone who sets a very large
`--chunksize` loses more. If that turns out to matter, the positions can
be added to the sidecar later without changing the rest of the design.

### D: Changing the worker count while downloading (`+`/`-` keys)

New workers would join the shared `AtomicUsize` queue, and surplus
workers would exit before pulling their next chunk index.
**Rejected.** It costs more than it gives:

- **Adding workers often does nothing.** The chunk size is fixed when
  the download starts:
  `chunk_size = min(file_size / threads, max_chunk_size)`. A file under
  `threads × max_chunk_size` (40 MB with the defaults) gets about
  `threads` chunks, so every chunk already has a worker and a new one
  finds an empty queue.
- **Removing workers takes effect late.** A worker can only exit
  between chunks, so the change shows up after up to one full chunk
  (10 MB by default), which feels broken.
- **Users can't really pick the right number.** A slow download is
  usually limited by the server or the network. More connections can
  make it worse when a server throttles or rejects clients that open
  many of them.
- **It adds complexity.** It needs workers started mid-download, a
  count of active workers, progress lines that appear and disappear,
  an extra reporter hook, careful interaction with pause and cancel,
  and tests for all of these.

If live tuning is needed later, it should be **automatic**: add workers
while throughput keeps rising and back off when the server throttles.
That requires splitting the remaining chunks during the download, and
belongs in its own ADR.

### E: A database for download history

Several `furl` processes can run at once, each updating its own
progress, and that rules out the usual simple options:

- **Embedded databases (sled, redb, PoloDB)**: each locks its file for
  a single process, so a second `furl` could not open it. **Rejected.**
- **One shared history file** (all downloads in one TOML or JSON
  file): every process rewrites the whole file, so concurrent processes
  overwrite each other's updates. The problem is the single shared
  file, not its format. **Rejected.**
- **SQLite**: handles several processes correctly, but brings a bundled
  C dependency, schema migrations, and more code than a few hundred
  small records need. **Deferred.** The `DownloadStore` trait leaves room
  to switch if history grows into a queue, a daemon, or search.

### F: A sidebar listing all downloads

**Rejected for now.** A sidebar only makes sense in a long-running
program that manages several downloads, either a full-screen TUI
(Alternative A) or a background daemon. `furl list` gives the same
information with today's one-download-per-run model, and a future TUI
can read the same records.

### G: What a bare `furl` shows

- **Plain help only** (clap's default). Predictable and familiar, but
  it is what curl and wget already do, and it leaves regular users
  without a quick view of paused and interrupted downloads.
  **Rejected.**
- **Always a dashboard.** Quick for regular users, but first-time users
  see an empty table, URLs and paths are shown on every bare run, and it
  duplicates `furl list`. **Rejected.**
- **A hand-written getting-started guide when nothing needs attention.**
  Shorter than clap's help, but it drifts from the real flags as they
  change. **Rejected** in favour of clap's generated short help plus
  `after_help` examples.
- **A live, auto-refreshing list.** Belongs with the full-screen TUI
  (Alternative A). If wanted, it can come later as an opt-in
  `furl list --watch`, reusing the history records and the Layer 3
  terminal handling. **Deferred.**

---

## Suggested delivery order

1. **Layer 1**: `probe`/`fetch` split, remove engine `println!`s. No
   user-visible change; unblocks everything else.
2. **Layer 2**: aggregate dashboard reporter. The most visible win on
   its own.
3. **`--on-existing` + conflict prompt**: closes the silent-overwrite
   gap.
4. **Layer 3**: `DownloadControl`, key handling, chunk retries. Start
   by repeating the raw-mode check on macOS (see the Layer 3 caveats),
   since its result decides how keys are read.
5. **Layer 4 + `-i` wizard**: `ResumeState` in the engine, the sidecar
   in the CLI, and the full pre-flight.
6. **Layer 5**: download history, `furl list`, and `furl resume`. Needs
   Layer 4 for anything to be resumable.
7. **Home screen**: bare `furl` behaviour and the shared row format.
   Needs Layer 5 for the download list; the help state alone could ship
   earlier.

Steps 1–5 can be tested against the existing in-process HTTP server in
`crates/furl-core/tests/` (pause/resume, cancel with and without
`keep_partial`, retry on an injected 5xx, `429`, or stalled connection,
what is kept when a chunk fails before and after the first finished
chunk, skipping completed chunks from a `ResumeState`, resuming with a
different thread count, weak ETags, a file that changes once and one that
changes every time, and credentials that never follow a redirect to
another host).
The sidecar round-trip and steps 6 and 7 are tested in `furl-cli`
against a temporary folder (status derivation with and without the lock,
a second process for the same destination, missing files, credential
stripping in records and sidecars, config keys surviving `furl config`,
which home-screen state is chosen, and the non-terminal exit code).
