# ADR-0003: Interactive downloader

**Date decided:** 2026-12-01
**Status:** Proposed
**Author:** Sudip Ghimire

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
  `max_chunk_size` makes ~100 bars, which floods the terminal. There is
  no overall bar, speed, or ETA.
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
`furl-cli` only. `furl-core` gains no new dependencies; control state
uses `tokio::sync` primitives it already depends on. This keeps
ADR-0001's promise of a lean core.

### Layer 1: Split probing from fetching (furl-core)

`download()` becomes a thin wrapper over two public steps:

```rust
/// What the server told us, before anything is written to disk.
pub struct RemoteFile {
    pub url: String,                  // final url after redirects
    pub suggested_name: Option<String>, // Content-Disposition, then url path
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

### Layer 2: Aggregate progress and richer events

New `ProgressReporter` hooks get **default no-op bodies**, so existing
implementors (including `examples/`) keep compiling:

```rust
pub trait ProgressReporter: Send + Sync {
    fn on_start(&self, chunk_index: usize, total_bytes: u64);
    fn on_progress(&self, chunk_index: usize, bytes_downloaded: u64);
    fn on_finish(&self, chunk_index: usize);

    // new, all defaulted
    fn on_plan(&self, _remote: &RemoteFile, _chunks: usize, _workers: usize) {}
    fn on_retry(&self, _chunk_index: usize, _attempt: u32, _err: &str) {}
    fn on_state(&self, _state: DownloadState) {} // Running/Paused/Cancelling/Done
}
```

The CLI's reporter becomes a dashboard rather than a stack of bars:

```shell
 furl  ubuntu-26.04-desktop-amd64.iso
 ───────────────────────────────────────────────────────────────
 ████████████████████████░░░░░░░░░░░░░░  2.31 / 3.80 GiB   60.8%
 48.2 MiB/s   ETA 0:31   workers 8/8   chunks 231/389   retries 1

 #1 ██████████████░░░  7.9/10.0 MiB   #5 ████░░░░░░░░░░░  2.6/10.0 MiB
 #2 ███████░░░░░░░░░░  4.1/10.0 MiB   #6 ███████████████  9.8/10.0 MiB
 #3 ████████████████░  9.2/10.0 MiB   #7 █░░░░░░░░░░░░░░  0.4/10.0 MiB
 #4 ██████████░░░░░░░  5.9/10.0 MiB   #8 ████████░░░░░░░  4.7/10.0 MiB

 [p] pause  [c] cancel  [q] quit, keep partial  [?] help
```

- One **total** bar, with speed, ETA, and counters, is always shown.
- **Worker lanes** (one per *worker*, not per chunk) show what is in
  flight. Their number is bounded by `threads`. A lane is reused when
  its worker pulls the next chunk.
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
- In-flight bytes stay buffered in memory.
- If the server drops the idle connection, the chunk retries from
  `start + downloaded`.

#### Cancel (`c` / `q` / Ctrl+C)

- Workers stop pulling new indices and drop their streams.
- With `keep_partial`, the file and resume state are kept (see
  Layer 4).
- Without it, the existing cleanup path deletes the file.

#### Retry (automatic)

- A failed chunk is retried up to N times with exponential backoff, and
  `on_retry` fires on each attempt.
- The download fails only after the last retry, replacing today's abort
  on the first error.

The CLI reads keys with `crossterm::event::EventStream` in a
`tokio::select!` alongside the download future. Keys are enabled only
when stdin **and** stderr are TTYs and `--no-input` is not set.

**Raw-mode caveats** (these must be handled, not discovered later):

- Raw mode stops the terminal from turning `\n` into `\r\n`. Any stray
  `println!` produces staircase output. This is one more reason Layer 1
  removes the engine's prints.
- Raw mode disables SIGINT, so Ctrl+C arrives as a key event. Map it to
  `cancel(keep_partial = true)`.
- Raw mode must be restored on every exit path: a guard type with
  `Drop`, plus a panic hook.

### Layer 4: Resume (furl-core)

Next to `file.iso`, a sidecar `file.iso.furl` (TOML, reusing
`toml_edit`/`serde` from the CLI side, or a tiny hand-written format in
core) records:

```toml
url = "https://…"
size = 4080218112
etag = "\"5f3a…\""
last_modified = "Tue, 10 Nov 2026 …"
max_chunk_size = 10485760
completed = [0, 1, 2, 5, 6, 9]   # chunk indices fully written
```

- The sidecar is written after each chunk's `write_all` + `flush`.
  Resume works at **chunk granularity**, which matches the engine
  buffering each chunk in memory before writing.
- On resume, re-probe with `If-Range: <etag or last_modified>`. If the
  validator or size changed, restart from scratch and tell the user.
- The sidecar is deleted on success.
- Resume needs `accepts_ranges`. Without range support, "resume"
  quietly falls back to "overwrite".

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
- If basic auth is needed, a 401 on the probe offers a username prompt
  plus the existing `rpassword` prompt, instead of failing.
- Without `-i`, nothing prompts, except the existing-file conflict on a
  TTY. In non-TTY contexts the conflict follows `--on-existing
  {resume,rename,overwrite,fail}`, which defaults to `fail` so files are
  never silently clobbered. This is a behaviour change from today and
  needs a release note.

`arg_required_else_help(true)` stays. Bare `furl` still prints help,
and only `furl -i` starts the wizard without a URL.

### Layer 5: Download history (furl-cli only)

Two new commands let users find downloads again, wherever they were
saved:

```shell
$ furl list
ID      STATUS       PROGRESS         FILE                              UPDATED
a3f9c2  running      2.31/3.80 GiB    ~/Downloads/ubuntu-26.04.iso      just now
7c1e08  paused       1.02/2.00 GiB    /mnt/c/Users/me/data.tar.zst      just now
91e4aa  interrupted  412/900 MiB      ~/.someAppData/cache/model.bin    2 h ago
04bd17  completed    45.0 MiB         ~/Downloads/report.pdf            yesterday

$ furl resume 91e4aa
```

`furl resume <id>` re-runs the download with the record's URL and
destination, and Layer 4's sidecar does the rest. IDs can be shortened
to any unique prefix, as with git.

This layer belongs to the `furl` binary only. `furl-core` does not
change: the CLI builds its records from the Layer 2 reporter events.
Programs that embed the library keep their own records. Only programs
that run the `furl` binary are recorded.

#### Storage: one file per download

Records live in one central folder per user, found with `dirs`:

```text
~/.local/share/furl/downloads/     (Linux; %APPDATA%\furl\downloads on Windows)
  a3f9c2.toml
  7c1e08.toml
```

```toml
id = "a3f9c2"
url = "https://releases.example.com/ubuntu-26.04-desktop-amd64.iso"
dest = "/home/me/Downloads/ubuntu-26.04-desktop-amd64.iso"
state = "running"     # running | paused | stopped | completed | failed | cancelled
size = 4080218112     # omitted when unknown
downloaded = 2480000000
pid = 48213
started_at = "2026-12-01T10:02:11Z"
updated_at = "2026-12-01T10:03:40Z"   # heartbeat
error = ""            # set when state = "failed"
```

- Each `furl` process writes **only its own file**, so concurrent
  downloads never write the same file.
- Every write goes to a temp file that is then renamed over the record,
  so a crash never leaves a half-written record.
- A running download rewrites its record about every 2 seconds. This
  heartbeat also gives `furl list` live progress.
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

- **running / paused**: `state` is `running` or `paused`, and
  `updated_at` is less than ~10 seconds old.
- **interrupted**: `state` is `stopped` (the user quit and kept the
  partial file), or it is `running`/`paused` but the heartbeat is stale
  (the process crashed or was killed). Resumable.
- **completed**, **failed**, **cancelled**: shown as stored.
- **missing**: a completed download whose file no longer exists.
- **not resumable**: an interrupted download whose partial file or
  sidecar no longer exists.

A stale heartbeat is used instead of checking whether `pid` is alive,
because the OS reuses process IDs. `pid` is kept for display and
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
  duplicate. The full path identifies an active download.
- **WSL and Windows keep separate lists.** Linux `furl` in WSL uses
  `~/.local/share/furl`, Windows `furl.exe` uses `%APPDATA%\furl`, and
  neither can use the other's paths. This is documented, not fixed.
- **`sudo furl` writes to root's list**, not the user's. Documented.

#### Privacy

The list is effectively a log of everything downloaded and where it
went.

- `user:pass@` is removed from URLs before they are saved. Passwords
  from `-u` are never written to disk, as today.
- The list folder is created readable only by its owner (`0700`).
- `--no-history` and a `history = false` config option skip recording,
  for scripts and apps that call the `furl` binary.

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
- Every layer is additive: `download()` and the existing three
  reporter methods keep working.

### Negative / trade-offs

- Two new CLI dependencies (`dialoguer`, `crossterm`), which increase
  binary size and build time.
- Terminal raw mode is fiddly across platforms (Windows console, tmux,
  and so on) and needs manual testing on each target in `release.yml`.
- Pausing holds open connections, and buffered chunks keep their memory
  (up to `threads × max_chunk_size`) while paused.
- The default for existing files moves from "overwrite" to "fail" when
  not on a TTY. This is a visible behaviour change.
- The history folder records URLs and paths, which some users will
  consider sensitive. Mitigated by owner-only permissions, credential
  stripping, and `--no-history`.
- History is per OS user and per environment (WSL and Windows do not
  share it).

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

### C: Byte-level resume (write streamed bytes immediately)

This gives finer resume granularity, but it changes `get_chunk` from
"buffer, then write" to per-read seek+write under the file mutex, which
causes more lock contention. **Deferred.** Chunk-level resume loses at
most `threads × max_chunk_size` of work, which is acceptable.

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

---

## Suggested delivery order

1. **Layer 1**: `probe`/`fetch` split, remove engine `println!`s. No
   user-visible change; unblocks everything else.
2. **Layer 2**: aggregate dashboard reporter. The most visible win on
   its own.
3. **`--on-existing` + conflict prompt**: closes the silent-overwrite
   gap.
4. **Layer 3**: `DownloadControl`, key handling, chunk retries.
5. **Layer 4 + `-i` wizard**: resume sidecar and the full pre-flight.
6. **Layer 5**: download history, `furl list`, and `furl resume`. Needs
   Layer 4 for anything to be resumable.

Steps 1–5 can be tested against the existing in-process HTTP server in
`crates/furl-core/tests/` (pause/resume, cancel with and without
`keep_partial`, retry on an injected 5xx, sidecar round-trip). Step 6
is tested in `furl-cli` against a temporary history folder (status
derivation from stale heartbeats, missing files, duplicate
destinations, credential stripping).
