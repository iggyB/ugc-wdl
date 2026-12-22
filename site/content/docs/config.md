+++
title = "Configuration"
description = "miniwdl.cfg, MINIWDL__ variables, and the settings ugc-wdl reads."
weight = 85
[extra]
group = "Reference"
+++

ugc-wdl reads miniwdl's configuration: an INI file, `miniwdl.cfg`, plus
environment variables, with the same section and key names and defaults.

## Where it comes from

In order of precedence, highest first:

1. The command line (`--runtime-defaults`, `--no-cache`, `--env`, ...).
2. Environment variables `MINIWDL__SECTION__KEY`, for example
   `MINIWDL__SCHEDULER__CONTAINER_BACKEND=local` or
   `MINIWDL__CALL_CACHE__GET=true`.
3. The configuration file: `--cfg FILE`, else `$MINIWDL_CFG`, else
   `miniwdl.cfg` in `$XDG_CONFIG_HOME` (usually `~/.config/`) or
   `$XDG_CONFIG_DIRS`.
4. The built-in defaults, which are miniwdl's except where noted below.

`ugc-wdl configure --show` prints the settings that differ from the
defaults. Without a configuration file (or with `--force`),
`ugc-wdl configure` asks miniwdl's questions about the call cache, the
download cache and AWS credentials, and writes `miniwdl.cfg`. In the [TUI](@/docs/tui.md), the Config pane shows every setting of
a run and where its value came from.

Values can use `$VAR`, `${VAR}` and `~`, and `%(key)s` to refer to another
key in the same section, as in Python's `configparser`.

## Sections

| Section | What it sets |
| --- | --- |
| `[scheduler]` | `container_backend`, `task_concurrency`, `download_concurrency`, `subworkflow_concurrency`, `fail_fast`, `scatter_tag_max` |
| `[task_runtime]` | `defaults` (runtime defaults for every task) and `download_defaults` (for the downloaders), `cpu_max`, `memory_max`, `memory_limit_multiplier`, `as_user`, `allow_privileged`, `command_shell`, `command_preamble`, `env`, `placeholder_regex`, `old_command_dedent`, and ugc-wdl's `memory_retry_multiplier` (see [Retrying with more memory](@/docs/run.md#retrying-with-more-memory)) and `hook` and `hook_retries` (see [Task hook](@/docs/hooks.md)) |
| `[file_io]` | `root`, `copy_input_files`, `copy_input_files_for`, `allow_any_input`, `chown`, `output_hardlinks`, `use_relative_output_paths`, `delete_work`, `mount_tmpdir`, `mount_tmpdir_for` |
| `[call_cache]` | `put`, `get`, `dir`, `backend`, and ugc-wdl's `claim` and `claim_stale_after` (see [Call cache](@/docs/caching.md)) |
| `[download_cache]` | `put`, `get`, `dir`, `enable_patterns`, `disable_patterns`, `ignore_query`, `flock` (see [Inputs](@/docs/inputs.md)) |
| `[download_aria2c]`, `[download_awscli]`, `[download_gsutil]` | the downloaders' images, and `host_credentials` for the AWS CLI |
| `[podman]`, `[udocker]` | `exe`, and `run_options` for udocker (see [Podman and udocker](@/docs/podman.md)) |
| `[singularity]` | `exe`, `run_options`, `image_cache` (see [Singularity](@/docs/singularity.md)) |
| `[slurm]` | `extra_args`, and ugc-wdl's `wait`, `lost_after`, `scratch_env`, `scratch_mount`, `time_retry_multiplier` and `time_minutes_max` (see [Slurm](@/docs/slurm.md)) |
| `[logging]` | `json` (as `--log-json`) |
| `[docker_swarm]` | `allow_networks` (the networks a task's `runtime.docker_network` may name). The rest of the section is for Swarm and is ignored |
| `[plugins]` | accepted and ignored |

These mean what they mean in miniwdl, whose
[default configuration](https://github.com/chanzuckerberg/miniwdl/blob/v1.15.0/WDL/runtime/config_templates/default.cfg)
describes each. Other keys in these sections are accepted and ignored.

## Different defaults

- `[scheduler] container_backend` defaults to `docker` (miniwdl's is
  `docker_swarm`, which ugc-wdl treats as `docker`).
- `[call_cache] dir` defaults to `~/.cache/ugc-wdl`. Set it to
  `~/.cache/miniwdl` to [share the cache](@/docs/caching.md#sharing-with-miniwdl).

## An example

```ini
# ~/.config/miniwdl.cfg
[scheduler]
container_backend = slurm_singularity
task_concurrency = 200

[singularity]
image_cache = /shared/$USER/sif

[slurm]
extra_args = --qos=normal

[call_cache]
put = true
get = true
dir = ~/.cache/miniwdl
```
