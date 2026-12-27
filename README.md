# fURL (`furl-cli`)

[![CI](https://github.com/ghimiresdp/furl-cli/actions/workflows/ci.yml/badge.svg)](https://github.com/ghimiresdp/furl-cli/actions/workflows/ci.yml)
[![Release](https://github.com/ghimiresdp/furl-cli/actions/workflows/release.yml/badge.svg)](https://github.com/ghimiresdp/furl-cli/actions/workflows/release.yml)

A fast, multithreaded CLI downloader built in Rust.

furl is a high-performance command-line tool designed to download files faster
by utilizing multiple threads to fetch chunks of data concurrently. Inspired by
the simplicity of cURL and the robustness of wget.

> [!Warning]
> This branch is usually ahead of the latest release. If something does not
> work as expected, consider checking out a specific release tag, or install
> a stable version via cargo or winget. For more, see the [Installation](#installation) section.

![Example image](res/images/example.png)

## ✨ Features

- **Smart Parallel Downloads**: Automatically splits large files into chunks and
  downloads them across multiple threads when needed and size is known. Also
  automatically shrinks the maximum length of chunk to 10MB for better resource
  utilization.
- **Modern Async**: Built on top of `tokio` and `reqwest` for maximum efficiency.
- **Visual Progress**: One bar for the whole file with speed and time left, plus
  a bar for each worker, that fit any terminal however large the file is.
- **Rust Powered**: Memory-safe and "fearless" concurrency.

## Installation

You can install `furl` using the install script, WinGet, Cargo, or by building
it from source.

### Quick Install (Linux, macOS, Windows)

The install script downloads the right pre-built binary for your OS/architecture
from the [latest release](https://github.com/ghimiresdp/furl-cli/releases/latest)
and puts it on your `PATH`. No Rust toolchain required. The Linux binary is
static, so it runs on any x86_64 distribution, including older ones.

Linux / macOS:

```shell
curl -LsSf https://github.com/ghimiresdp/furl-cli/releases/latest/download/install.sh | sh
```

Windows (PowerShell):

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://github.com/ghimiresdp/furl-cli/releases/latest/download/install.ps1 | iex"
```

### Windows (Recommended: WinGet)

For Windows users, WinGet is the recommended installation method.
Requirement: WinGet must be available on your system (included by default on modern Windows 10/11 setups).

```shell
winget install ghimiresdp.furl
```

### Crates.io

Use this method on any platform where Rust is installed.
Requirement: Rust toolchain and Cargo must be installed.
Install Rust from the official guide: <https://www.rust-lang.org/tools/install>

```shell
cargo install furl-cli
```

### From Source

Use this method if you want to build from the latest source code or contribute changes.
Requirement: Git, Rust toolchain, and Cargo must be installed.
Install Rust from the official guide: <https://www.rust-lang.org/tools/install>

```shell
git clone https://github.com/ghimiresdp/furl-cli.git
cd furl-cli
cargo build --release
```

### Pre-built Binaries

The [Quick Install](#quick-install-linux-macos-windows) script above is the
easiest way to get a pre-built binary. If you'd rather install one by hand
(or need a platform the script doesn't cover), download it from the
**Assets** section of the [latest release](https://github.com/ghimiresdp/furl-cli/releases/latest).

If you need an older version, browse all published releases in the [Releases](https://github.com/ghimiresdp/furl-cli/releases) section and check the **Assets** section for that release.

## 🛠 Usage

`furl` can be used in 2 modes `Library mode` and `Binary mode`.

### Binary Mode

You need to install the `furl-cli` and add it to the path before you can use it
in the binary mode. For more details, you can check the
[Installation](#installation) section.

#### Without output directory

When no output directory is passed, it automatically downloads the file in the
current terminal directory (PWD).

```bash
furl [URL]
```

**Example:**

```bash
furl https://raw.githubusercontent.com/ghimiresdp/furl-cli/refs/heads/main/res/images/example.png
```

#### With output directory

```bash
furl [URL] -o [path/to/the/directory]
```

**Example:**

```bash
furl https://raw.githubusercontent.com/ghimiresdp/furl-cli/refs/heads/main/res/images/example.png -o ./tmp -t 32
```

#### With Basic Authentication

Pass credentials for servers protected by HTTP Basic Authentication with
`-u`/`--user`, in the same `USER[:PASSWORD]` form as cURL. If you leave out
the password, `furl` prompts for it, which keeps it out of your shell history.
Credentials embedded in the URL (`https://user:pass@host/file`) also work.

```bash
# prompt for the password
furl https://example.com/private/file.zip -u alice

# pass the password inline (everything after the first `:` is the password)
furl https://example.com/private/file.zip -u alice:s3cret
```

Credentials are sent with every chunk request and are never saved to the
config file. `furl` warns when they would be sent over plain `http://`, and a
wrong or missing password fails with the server's `401 Unauthorized` instead
of saving the error page as the file.

#### Progress display

In a terminal, `furl` shows one bar for the whole file and one for each worker.
`--compact` shows only the bar for the whole file, which is also what terminals
narrower than 80 columns get. When stderr is not a terminal, such as in a CI
job, `furl` logs a line for every 10% instead.

```bash
furl https://example.com/file.zip --compact
```

#### Configuration

`furl` reads defaults for `download_dir`, `threads`, and `max_chunk_size` from
a config file at `~/.config/.furl/config.toml` (path varies by OS; resolved
via [`dirs::config_dir()`](https://docs.rs/dirs)). The file is created with
built-in defaults the first time `furl` runs, with each key preceded by a
comment explaining what it does, so it's safe to open and hand-edit. Any
`--out`, `--threads`, or `--chunksize` flag you pass on the command line
overrides the config file for that run only. `--chunksize`/`-c` accepts the
same format as `max_chunk_size` below: a plain byte count, or a
human-readable size (`512KB`, `5MB`, `1GB`).

Manage it with the `furl config` subcommand:

```bash
# list every value
furl config

# read a single value
furl config threads

# set and save a value
furl config threads 16

# max_chunk_size accepts a human-readable size (B, KB, MB, GB, TB) or a
# plain byte count
furl config max_chunk_size 5MB

# restore the built-in defaults
furl config --reset
```

### Library Mode

In library mode, you can just import the `Downloader` struct and use its
`download()` method to download files.

```rust
use furl_core::{DownloadConfig, Downloader};

// since Downloader::download() method is async, it needs to be implemented
// inside the async function. if it is main function, we can use
// `#[tokio::main]` macro.
#[tokio::main]
async fn main() {
    let url = "https://raw.githubusercontent.com/ghimiresdp/furl-cli/refs/heads/main/res/images/example.png";

    let config = DownloadConfig::default().set_max_chunk_size(5 * 1024 * 1024); // 5 MB

    let mut downloader = Downloader::new(url).with_config(config);

    if downloader.download(".", None, Some(4)).await.is_ok() {
        println!("Download completed successfully!");
    } else {
        println!("Download failed.");
    }
}

```

For runnable workspace examples that embed `furl-cli` as a library,
check the [examples/](examples) directory (e.g. [embedded-minimal](examples/embedded-minimal), [no-indicator](examples/no-indicator)).

## 🏗 Architecture Decisions

Project design decisions are documented as Architecture Decision Records
(ADRs) under [docs/adr](docs/adr). The ADR index is available at
[docs/adr/README.md](docs/adr/README.md).

## 📦 Examples

Implementation-oriented examples live in the [examples](examples)
directory. These are standalone workspace crates that show how to use
`furl-cli` as a library in real applications.

## 🗺 Roadmap

- [x] Multithreaded chunk downloading
- [x] Customize number of threads with arguments
- [x] Basic CLI argument parsing (clap)
- [x] Real-time progress bars
- [x] Smart Threading (Completely ignore threading for files smaller than 1 MB).
- [x] Package manager support (Windows: WinGet)
- [x] Linux and windows installation script (see [Quick Install](#quick-install-linux-macos-windows) section)
- [x] Examples
- [x] Config file support (`~/.config/.furl/config.toml`)
- [x] Basic Auth (`-u`/`--user`)
- [ ] Support for Proxy
- [ ] Resume interrupted downloads (Checkpoints)

## 🤝 Contributing

Contributions are welcome! Since this project is actively being developed,
please open an issue first to discuss the changes you'd like to make.

1. Fork the Project
2. Create your Feature Branch (`git checkout -b feature/AmazingFeature`)
3. Commit your Changes (`git commit -m 'Add some AmazingFeature'`)`
4. Push to the Branch (`git push origin feature/AmazingFeature`)
5. Open a Pull Request

For more details, please check [CONTRIBUTING.md](CONTRIBUTING.md).

## 📄 License

This project is licensed under the Apache License 2.0.
See the [LICENSE](LICENSE) file for details.

### Third-Party Licenses

This software uses several open-source components. You can view the full list of
dependencies and their licenses using `cargo-license`:

> [!NOTE]
> furl-cli (or fURL) is a successor to my previous project
> [ghimiresdp/rust-raid](https://github.com/ghimiresdp/rust-raid)'s
> [cget](https://github.com/ghimiresdp/rust-raid/tree/main/projects/cget) download manager.
> It incorporates refined logic and improved multithreading from that original
> implementation.
