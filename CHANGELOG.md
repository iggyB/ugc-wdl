# Changelog

Each release's section here is its release notes.

## v0.3.1

- **Dependencies updated past their advisories:** `serde_json` to 1.0.157
  (RUSTSEC-2026-0649, -0650 and -0659), `rustix` to 1.1.6
  (RUSTSEC-2026-0486), and `serde` to 1.0.230 (1.0.229 was yanked). ugc-wdl
  uses `serde_json` only for its own configuration values and ShellCheck's
  output, never for WDL documents, input files or `read_json()`, and doesn't
  call the `rustix` functions concerned, so v0.3.0 wasn't exposed by what a
  run reads. Updating is still the right thing to do.
- **`--version` under the name `miniwdl`** prints
  `miniwdl v1.15.0 (ugc-wdl 0.3.1 …)`: the miniwdl version ugc-wdl stands in
  for, as miniwdl writes it, and then its own version and commit. Before, it
  printed `ugc-wdl 0.3.0 (…)` under any name, in which a script that reads a
  miniwdl version found none. Run as `ugc-wdl`, nothing changes.

## v0.3.0

The first public release.

ugc-wdl runs WDL 1.0, 1.1 and 1.2 workflows the way
[miniwdl](https://github.com/chanzuckerberg/miniwdl) 1.15.0 does: the same
commands and options, `miniwdl.cfg` and `MINIWDL__` variables, run
directories, call and download caches, output and error JSON, and exit
statuses. It is one static executable, with nothing else to install.

**Where tasks run**

- Docker (the default), Podman and udocker.
- Singularity or Apptainer.
- Slurm, each task a batch job: `slurm_singularity`, as the miniwdl-slurm
  plugin does it and with its settings, and `slurm_local` without containers.
- The host itself, as plain processes (`local`).

**Beyond miniwdl**

- A terminal UI that follows a run and can cancel it: `run --tui`, and `tui`
  to pick a run up again.
- Each task's CPU time and peak memory, with an HTML report and a table:
  `report`, `run --report`.
- `check -i` and `run --dry-run`, which find mistakes in inputs and show the
  calls a run would make, before anything runs.
- A retry with more memory for a task killed for running out of it
  (`[task_runtime] memory_retry_multiplier`).
- A task hook: a program of yours, in any language, that sets each task's
  resources and scheduler options (`[task_runtime] hook`).
- On Slurm, a job's scratch directory on its node for the task's temporary
  files (`[slurm] scratch_env`).
- `input-template --describe`: every input and output of a workflow as JSON.
- `cleanup`, which deletes old run directories and keeps what newer runs and
  the call cache still use.

**Not the same as miniwdl**

- Python plugins don't load. miniwdl-slurm is built in, and the task hook
  does what a task plugin is most used for.
- draft-2 documents (those without a `version` statement) aren't supported.
- The other known differences are listed in the
  [documentation](https://iggyb.github.io/ugc-wdl/docs/compatibility/).

**Downloads**

Static Linux builds for x86_64 and arm64. The arm64 build is cross-compiled
and we haven't run it on arm64 hardware ourselves: please report how it does.
There are no macOS builds; ugc-wdl builds from source there. Each archive has
the executable, the license, and the licenses of the code it is ported from
and of the Rust crates it is built with.
