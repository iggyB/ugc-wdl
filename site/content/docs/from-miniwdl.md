+++
title = "Switching from miniwdl"
description = "What is the same, what is extra, and what isn't there yet."
weight = 30
[extra]
group = "Getting started"
+++

ugc-wdl is meant to replace miniwdl without changing anything else: link it
as `miniwdl` and your commands, input files, configuration and tooling built on
run directories keep working.

```sh
ln -s "$(command -v ugc-wdl)" ~/.local/bin/miniwdl
```

## The same

- **Commands and flags**: `run`, `check`, `input-template`, `eval`, `zip`,
  `localize`, `run-self-test` and `configure`, with miniwdl's options (see the
  [command-line reference](@/docs/cli.md)).
- **Configuration**: `miniwdl.cfg`, found in the same places (`--cfg`,
  `MINIWDL_CFG`, then `XDG_CONFIG_HOME` and `XDG_CONFIG_DIRS`), and
  `MINIWDL__SECTION__KEY` environment variables. See
  [Configuration](@/docs/config.md).
- **Run directories**: the same layout, file names and `_LAST` link, the same
  paths inside the container (`/mnt/miniwdl_task_container/work`).
- **Results**: the same output JSON, error JSON (`--error-json`) and exit
  statuses.
- **Caches**: the call cache and the download cache use miniwdl's keys and
  entries, so both runners can share them. See [Caching](@/docs/caching.md).
- **miniwdl-slurm**: built in, with the same backend name
  (`slurm_singularity`), runtime keys and `[slurm] extra_args`. See
  [Slurm](@/docs/slurm.md).

None of this is taken on trust: before every release miniwdl and ugc-wdl are
run side by side and must give the same results. See
[Compatibility](@/docs/compatibility.md).

## Different

- **Docker**: tasks run with `docker run`, one container per task, rather
  than as Docker Swarm services. Results are the same; Swarm settings
  (`[docker_swarm]`) are accepted and ignored, and `container_backend =
  docker_swarm` means `docker`.
- **Singularity**: without an `image_cache`, each image is pulled once per run
  (miniwdl pulls it for every task), and `apptainer` is used when `singularity`
  isn't installed.
- **Slurm**: one thread follows all of a run's jobs with `squeue` instead of an
  `sbatch --wait` per task, so short tasks finish when their jobs do.
- **Plugins**: Python plugins (`[plugins]`) can't load into ugc-wdl.
  miniwdl-slurm, the one most people use, is built in, and a
  [task hook](@/docs/hooks.md), a program of yours in any language, does what
  a task plugin is most used for: setting each task's resources and scheduler
  options.
- **Extras**: none of these change what miniwdl's commands do.
  - The [local backend](@/docs/local.md): tasks as plain processes, no
    container.
  - The [terminal UI](@/docs/tui.md).
  - Each task's CPU time and peak memory, with an HTML
    [run report](@/docs/reports.md) (`report`, `run --report`).
  - [`check -i` and `run --dry-run`](@/docs/checking.md).
  - [Retrying with more memory](@/docs/run.md#retrying-with-more-memory)
    after an out-of-memory kill.
  - [`cleanup`](@/docs/cleanup.md) for old run directories.
  - On Slurm, a job's [scratch directory on its node](@/docs/slurm.md#scratch-on-the-node)
    for the task's temporary files.
  - [`input-template --describe`](@/docs/inputs.md#listing-the-inputs): every
    input and output of a workflow as JSON, without miniwdl's Python package.
  - An event stream in each run directory (`.ugc/`).
- **Logs** are close to miniwdl's but not identical.

## Not yet

- draft-2 documents (those without a `version` statement).

If you depend on them, please
[open an issue](https://github.com/iggyB/ugc-wdl/issues).
