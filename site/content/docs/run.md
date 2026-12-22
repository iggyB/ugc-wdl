+++
title = "Running workflows"
description = "Inputs, outputs, run directories, retries and failures."
weight = 40
[extra]
group = "Running workflows"
+++

```sh
ugc-wdl run WORKFLOW.wdl [key=value ...] [-i INPUTS.json] [options]
```

`run` runs a WDL 1.0, 1.1 or 1.2 workflow, or one task of a document with
`--task NAME`, as `miniwdl run` does. The document can be a local file, an
`http(s)://` URL, or a source archive made by [`zip`](@/docs/cli.md#zip)
(as a `.zip` file, its URL or the unpacked directory).

## Inputs

- `key=value` on the command line, with the key as in the input template
  (`who=world`, or `call.input=value` for a call's input). Repeat a key for
  an array: `samples=a samples=b`.
- `-i FILE` with a JSON or YAML file (or its URL), `-i '{"who": "world"}'` with inline JSON,
  or `-i -` to read standard input. File inputs can be paths or
  `https://`, `s3://` or `gs://` URIs (see [Inputs](@/docs/inputs.md)).
- `--empty KEY` sets a string or array input to empty, `--none KEY` sets an
  optional input to `None`, overriding a default.
- `-j` prints the inputs as JSON and stops, without running anything.

When required inputs are missing, `run` lists them with their types and
defaults. `ugc-wdl input-template WORKFLOW.wdl` prints a JSON template to
fill in.

## Outputs

On success, standard output gets the run directory and the outputs:

```json
{
  "dir": "/home/me/20261002_083704_hello",
  "outputs": {"hello.greeting": "Hello, world!"}
}
```

`-o FILE` writes it to a file instead. On failure, `--error-json` prints the
error as JSON, and the exit status is the failed command's. `-d DIR` puts the
timestamped run directory under `DIR`; `-d DIR/.` runs in `DIR` itself.

## Concurrency, retries and failures

- `[scheduler] task_concurrency` limits how many tasks run at once (by default,
  as many as the host has CPUs). Each task's `cpu` and `memory` are counted
  against the host's, so big tasks wait for room.
- `[scheduler] subworkflow_concurrency` limits how many calls of subworkflows
  run at once at each depth of nesting (by default, as many as
  `task_concurrency` or the host's CPUs, whichever is more). The others wait
  their turn, without a run directory yet.
- A task with `maxRetries` in its runtime section is retried when its command
  fails.
- Expressions are evaluated by the scheduler itself, one at a time, and no
  task is started or taken as finished meanwhile. That's milliseconds, unless
  an expression reads something large: a `read_json()` of tens of megabytes
  takes seconds. When one takes more than a second the log says so, in the
  task's or the workflow's name: `slow evaluation held up the scheduler ::
  of: "task outputs", seconds: 5.7` (also `"task inputs and command"` and
  `"workflow expressions"`).
- When a call fails, the rest of the run stops (`[scheduler] fail_fast`, on by
  default). With it off, calls already running finish first.
- Ctrl-C stops every running task, containers and Slurm jobs included. A
  command gets ten seconds to finish after its SIGTERM before it, and anything
  it started, is killed; a second Ctrl-C kills them at once. SIGTERM and
  SIGHUP do the same as Ctrl-C, except that under `nohup` the SIGHUP is
  ignored, as it's meant to be.

### Retrying with more memory

A task killed for running out of memory can ask for more on its next attempt.
It's off by default. To turn it on, set a multiplier above 1:

```ini
[task_runtime]
memory_retry_multiplier = 2.0
```

Then, when an attempt is killed for memory and the task has retries left
(`runtime.maxRetries`), the retry asks for the multiplier times what that
attempt asked for: with 2.0, a task that asks for 32 GB and may be retried
twice goes to 64 GB and then 128 GB. "Killed for memory" means Slurm's
`OUT_OF_MEMORY`, or a container whose cgroup counted an OOM kill. The new
amount is capped at `[task_runtime] memory_max` or the host's memory; on
Slurm there is no host to cap it, so set `memory_max` to what a node can
give, or `sbatch` refuses a job that asks for more.

- A command that uses `task.memory` (WDL 1.2) sees the new value.
- The log says "out of memory; the retry asks for more", and the `retrying`
  event carries `out_of_memory` and the new `memory_bytes`.
- Docker only enforces memory when `memory_limit_multiplier` is set, so with
  Docker set that too.

miniwdl has no such setting and ignores it.

## Source archives

`ugc-wdl zip WORKFLOW.wdl` packs a document and everything it imports into
one `.zip` (or `.tar`) file with a `MANIFEST.json`, as `miniwdl zip` does:

- Imports from outside the document's directory, or by URL, go under
  `__outside_wdl/`, with the import statements rewritten.
- `-i` adds default inputs.
- `-a` adds files, directories or globs at their places relative to the
  documents.

`run` runs the archive as a `.zip` file, its URL or the unpacked directory,
with its default inputs unless `-i` replaces them.

## Watching

`run --tui` starts the run in the background and opens the
[terminal UI](@/docs/tui.md) on it, and `run --report` writes a
[report](@/docs/reports.md) of each task's time and memory when it ends.

Every run also writes to `.ugc/` in its run directory:

- `events.jsonl`, an event stream that the TUI (or your own tooling) can
  follow. A run in a directory that was used before (`-d DIR/.`) starts the
  stream over;
- `run.json`, how the run was started, and its configuration with where each
  value came from.

## Backends

Where tasks run is `[scheduler] container_backend`:

| Backend | Runs each task |
| --- | --- |
| `docker` (default) | in a Docker container ([Docker](@/docs/docker.md)) |
| `podman`, `udocker` | in Podman or udocker ([Podman and udocker](@/docs/podman.md)) |
| `singularity` | in Singularity or Apptainer ([Singularity](@/docs/singularity.md)) |
| `slurm_singularity` | as a Slurm job, in Singularity or Apptainer ([Slurm](@/docs/slurm.md)) |
| `slurm_local` | as a Slurm job, without a container ([Slurm](@/docs/slurm.md)) |
| `local` | as a process on the host ([Local](@/docs/local.md)) |
