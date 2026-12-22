# ugc-wdl

[![Check](https://github.com/iggyB/ugc-wdl/actions/workflows/check.yml/badge.svg)](https://github.com/iggyB/ugc-wdl/actions/workflows/check.yml)
[![Release](https://img.shields.io/github/v/release/iggyB/ugc-wdl)](https://github.com/iggyB/ugc-wdl/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

A fast, single-binary WDL runner, built as a drop-in replacement for
[miniwdl](https://github.com/chanzuckerberg/miniwdl), with Slurm built in.

**[Documentation](https://iggyb.github.io/ugc-wdl/docs/)** ·
[Install](https://iggyb.github.io/ugc-wdl/docs/install/) ·
[Quickstart](https://iggyb.github.io/ugc-wdl/docs/quickstart/) ·
[Switching from miniwdl](https://iggyb.github.io/ugc-wdl/docs/from-miniwdl/)

- **Drop-in for miniwdl 1.15:** the same commands, flags, `miniwdl.cfg`
  settings, run directories and caches, for WDL 1.0, 1.1 and 1.2. Before every
  release both runners are run on miniwdl's test corpus and the WDL specs'
  examples, and a difference holds the release back.
- **Runs where you do:** Docker, Podman, udocker, Singularity or Apptainer,
  Slurm (the miniwdl-slurm plugin, built in), or plain processes on the host.
- **One file:** static Linux builds (x86_64, arm64), with nothing else to
  install.
- **Faster:** a 1,000-way scatter in Docker takes 126 s against miniwdl's
  398 s, and Slurm jobs are noticed within half a second
  ([benchmarks](https://iggyb.github.io/ugc-wdl/benchmarks/)).
- **More to work with:**
  - a terminal UI that watches and cancels runs;
  - each task's CPU and peak memory, with an HTML report;
  - `check -i` and `run --dry-run`, to find mistakes before anything runs;
  - a retry with more memory for a task killed for running out of it;
  - a hook, a program of yours, that sets each task's resources and Slurm
    options;
  - on Slurm, the node's own scratch disk for a task's temporary files;
  - `cleanup` for old runs.

## Install

Linux x86_64 is shown here. The
[install page](https://iggyb.github.io/ugc-wdl/docs/install/) has the
commands for arm64.

```sh
f=ugc-wdl-v0.3.2-x86_64-unknown-linux-musl
curl -L --remote-name-all \
  https://github.com/iggyB/ugc-wdl/releases/download/v0.3.2/$f.tar.gz{,.sha256}
sha256sum -c $f.tar.gz.sha256
tar xzf $f.tar.gz && install $f/ugc-wdl ~/.local/bin/
```

To use it in place of miniwdl, link it under that name:

```sh
ln -s "$(command -v ugc-wdl)" ~/.local/bin/miniwdl
```

## Quick start

Save this as `hello.wdl`:

```wdl
version 1.1

task greet {
  input {
    String who
  }
  command <<<
    echo "Hello, ~{who}!"
  >>>
  output {
    String greeting = read_string(stdout())
  }
  runtime {
    docker: "ubuntu:24.04"
  }
}
```

Check it, then run it:

```txt
$ ugc-wdl check hello.wdl
hello.wdl
    task greet

$ ugc-wdl run hello.wdl who=world
...
{
  "dir": "/home/me/20261008_201500_greet",
  "outputs": {
    "greet.greeting": "Hello, world!"
  }
}
```

Each run gets its own directory, with the logs, each call's files and links to
the outputs. `run --tui` runs the workflow in the background and watches it
in the terminal. Without Docker, set
`MINIWDL__SCHEDULER__CONTAINER_BACKEND=local` to run tasks on the host.

The [Quickstart](https://iggyb.github.io/ugc-wdl/docs/quickstart/) goes
further.

## Documentation

The documentation is at
**[iggyb.github.io/ugc-wdl](https://iggyb.github.io/ugc-wdl/docs/)**
(source in [`site/`](site/)):

- [Running workflows](https://iggyb.github.io/ugc-wdl/docs/run/): inputs,
  outputs, retries, source archives
- Backends:
  [Docker](https://iggyb.github.io/ugc-wdl/docs/docker/),
  [Podman and udocker](https://iggyb.github.io/ugc-wdl/docs/podman/),
  [Singularity](https://iggyb.github.io/ugc-wdl/docs/singularity/),
  [Slurm](https://iggyb.github.io/ugc-wdl/docs/slurm/),
  [local](https://iggyb.github.io/ugc-wdl/docs/local/)
- [Watching a run](https://iggyb.github.io/ugc-wdl/docs/tui/) and
  [reports](https://iggyb.github.io/ugc-wdl/docs/reports/)
- [Configuration](https://iggyb.github.io/ugc-wdl/docs/config/) and the
  [command-line reference](https://iggyb.github.io/ugc-wdl/docs/cli/)
- [Compatibility with miniwdl](https://iggyb.github.io/ugc-wdl/docs/compatibility/):
  what CI compares, and the known differences

Changes are listed in [CHANGELOG.md](CHANGELOG.md). Found a bug, or a place
where ugc-wdl and miniwdl differ? Please
[open an issue](https://github.com/iggyB/ugc-wdl/issues).

## Why ugc-wdl

ugc-wdl was written at Uppsala Genome Center, where WDL pipelines run on HPC
clusters whose nodes have no internet access. The pipelines were built for
miniwdl, which needs a Python environment, a plugin to talk to Slurm, and a
network to install them from.

ugc-wdl keeps miniwdl's behaviour, so pipelines and the tooling around their
run directories stay as they are. What it changes is what was in the way: it
is one static file to copy to a cluster, it submits and follows Slurm jobs
itself, and it shows and records what a long run is doing.

## Building from source

```sh
cargo build --release
./target/release/ugc-wdl --help
```

`--no-default-features` leaves out the terminal UI. See
[Build from source](https://iggyb.github.io/ugc-wdl/docs/install/#build-from-source)
for a static Linux build. `cargo test --workspace` runs the tests, which need
no containers, Slurm or network.

## License

MIT, see [LICENSE](LICENSE). The projects it's ported from (miniwdl,
ruamel.yaml and others) are credited, with their licenses, in
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md). The Rust crates the released
executables are built with, and their licenses, are in
[THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md); both files are in every
release archive.
