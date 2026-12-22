+++
title = "Install"
description = "Download the single ugc-wdl file for Linux."
weight = 10
[extra]
group = "Getting started"
+++

Each release is one executable file per platform, with nothing else to
install. The builds are static (musl), so the same file runs on any Linux
distribution, old HPC login nodes included. There are no macOS downloads at
present; there, [build from source](#build-from-source).

| Platform | Release target |
| --- | --- |
| Linux, x86_64 | `x86_64-unknown-linux-musl` |
| Linux, arm64 | `aarch64-unknown-linux-musl` |

Download the archive for your platform with its checksum, check it, unpack it
and put `ugc-wdl` on your `PATH`:

{{ install() }}

Then check it runs:

```sh
ugc-wdl --version
```

It prints the version and the commit the binary was built at, as in
`ugc-wdl 0.3.1 (1a2b3c4)`: builds between two releases have the same
version, and the commit tells them apart. (A build from a source archive,
outside the repository, has no commit to name.)

`ugc-wdl run-self-test` goes further. It checks and runs miniwdl's
self-test workflow: a scatter of tasks in a container, with a file downloaded
from GitHub and a directory from S3. That shows the machine is set up to run
workflows. `--dir DIR` says where to run it.

To run tasks in containers you need Docker, Podman, udocker, or Singularity or
Apptainer; see
[Backends](@/docs/docker.md). Without either, tasks can run directly on the
host with the [local backend](@/docs/local.md).

## Use it as `miniwdl`

ugc-wdl answers to the same commands as miniwdl, so scripts and pipelines
that call `miniwdl` can use it unchanged:

```sh
ln -s "$(command -v ugc-wdl)" ~/.local/bin/miniwdl
```

Under that name `--version` says which miniwdl it stands in for, and then what
it is: `miniwdl v1.15.0 (ugc-wdl 0.3.1 1a2b3c4)`. A script that reads the
miniwdl version from the start of that line finds one, and a record of the
line shows what really ran.

## Build from source

With Rust 1.88 or newer (with [rustup](https://rustup.rs), `cargo` fetches the
version the repository pins by itself):

```sh
git clone https://github.com/iggyB/ugc-wdl
cd ugc-wdl
cargo build --release
./target/release/ugc-wdl --help
```

The terminal UI is the default `tui` feature; `cargo build --release
--no-default-features` leaves it out. A static Linux build:

```sh
rustup target add x86_64-unknown-linux-musl
RUSTFLAGS="-C linker=rust-lld" cargo build --release --target x86_64-unknown-linux-musl
```
