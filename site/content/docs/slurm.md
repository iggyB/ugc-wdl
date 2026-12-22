+++
title = "Slurm"
description = "Run each task as a Slurm job: the miniwdl-slurm plugin, built in."
weight = 60
[extra]
group = "Backends"
+++

```ini
[scheduler]
container_backend = slurm_singularity
```

With `slurm_singularity`, each task is a Slurm batch job that runs it in
Singularity or Apptainer, as with the
[miniwdl-slurm](https://github.com/miniwdl-ext/miniwdl-slurm) plugin, which is
built in. Configurations written for miniwdl-slurm work unchanged.
`slurm_local` runs tasks as jobs without a container, for clusters where tools
are installed on the nodes.

## Resources and job options

Each job asks for what its task's runtime section says:

| Runtime key | `sbatch` option |
| --- | --- |
| `cpu` | `--cpus-per-task` |
| `memory` | `--mem` |
| `time_minutes` | `--time` |
| `gpuCount`, `gpuType` | `--gres=gpu:...` |
| `slurm_partition` (`slurm_partition_gpu`) | `--partition` |
| `slurm_account` (`slurm_account_gpu`) | `--account` |
| `slurm_constraint` | `--constraint` |

The `_gpu` variants apply to tasks that ask for GPUs (there is none for the
constraint, as in miniwdl-slurm). Anything else goes in
`[slurm] extra_args`, added to every `sbatch` command:

```ini
[slurm]
extra_args = --qos=normal --comment="ugc-wdl"
```

The [Singularity settings](@/docs/singularity.md) apply inside the job; set
an `image_cache` on a filesystem the nodes share.

## Following jobs

miniwdl-slurm waits on each job with `sbatch --wait`, which checks on it after
2 s, 10 s and then every 32 s, so a 3-second task takes 10 s and an 11-second
one 42 s. ugc-wdl follows all of a run's jobs with one `squeue` thread and
notices a finished job within half a second.

- Ctrl-C, or a failure with `fail_fast`, cancels the run's jobs with `scancel`.
- Jobs that time out or run out of memory fail with their Slurm state
  (`TIMEOUT`, `OUT_OF_MEMORY`) in the error. With
  [`memory_retry_multiplier`](@/docs/run.md#retrying-with-more-memory) set, a
  job that ran out of memory is retried asking for more, and with
  [`time_retry_multiplier`](#retrying-with-more-time) one that ran out of
  time.
- A job `sbatch` couldn't submit fails its task as a failed command with
  `sbatch`'s exit status, as with miniwdl-slurm, and the log says what
  `sbatch` said. The task's `returnCodes` can't accept that status, since
  the command never ran.
- A job that `squeue` no longer shows is looked up with `sacct`, and followed
  there until the accounting says how it ended. If neither knows the job, the
  task fails and the job is cancelled, in case it is still there.
- If the accounting goes on saying such a job is running, the task waits, with
  a warning in the log. `[slurm] lost_after = SECONDS` sets how long: after
  that the job is cancelled and the attempt fails as lost (and is retried if
  the task has `maxRetries`). Without it there is no limit.
- When the cluster keeps accounting, each job's CPU time and peak memory come
  from `sacct` into the [run report](@/docs/reports.md).
- The event stream records each job's state and why it waits, so the
  [TUI](@/docs/tui.md) shows pending jobs with Slurm's reason, and can
  `scancel` a run's jobs if the runner itself has died.

`[slurm] wait = true` goes back to one `sbatch --wait` per task, as
miniwdl-slurm does.

## Scratch on the node

A task's container has its `/tmp` in the task's directory, which is on the
file system the nodes share, and Apptainer's `--containall` hides the job's
own `TMPDIR` from it. So a tool's temporary files (a sort's spill files, say)
go over the network. To keep them on the node's own disk:

```ini
[slurm]
scratch_env = TMPDIR      # or SNIC_TMP, or whatever your site sets for a job
scratch_mount = /mnt/scratch
```

Where a job's scratch directory is, is only known on its node, so the job
script looks: if the variable names a writable directory there that isn't in
memory (tmpfs), the directory is bound into the container at `scratch_mount`
and the container's `TMPDIR` points to it. The script says what it found in
the job's output (`slurm-<job>.out` in the task's directory):

```
[ugc-wdl] scratch: /scratch/local/1234567 -> /mnt/scratch (TMPDIR)
```

or `scratch: none (...)`, with the reason, in which case the task runs as it
would without the setting. This is for `slurm_singularity`; a `slurm_local`
task sees the job's environment as it is.

## Where to run it

Run `ugc-wdl` on a login node (or in a small job of its own) in a directory
the compute nodes can see. With `run --tui` it runs in the background, so a
dropped ssh session doesn't stop it, and `ugc-wdl tui` reattaches from any
login node.

A run keeps a log or two open for every call that is going, so with hundreds
of jobs at once it needs more open files than the usual limit of 1024.
`ugc-wdl` raises its own limit as far as the hard limit allows (to 65536
at most); the jobs it submits, and commands it runs itself, keep the limit it
was started with.

## Retrying with more time

A task whose job Slurm ended for its time limit can ask for more on its next
attempt. It's off by default. To turn it on, set a multiplier above 1:

```ini
[slurm]
time_retry_multiplier = 2.0
time_minutes_max = 4320
```

Then, when an attempt's job ends `TIMEOUT` and the task has retries left
(`runtime.maxRetries`), the retry asks for the multiplier times the
`time_minutes` that attempt had: with 2.0, a task with 12 hours that may be
retried twice goes to 24 and then 48. `time_minutes_max` is the most a retry
asks for (0, the default, for no limit): set it to what the partition allows,
or `sbatch` refuses a job that asks for more.

- A task without `time_minutes` (from its `runtime`, the
  `[task_runtime] defaults` or the [hook](@/docs/hooks.md)) has nothing to
  multiply: its retry is submitted as it was.
- The log says "out of time; the retry asks for more", and the `retrying`
  event carries `timed_out` and the new `time_minutes`.
- Only `TIMEOUT` counts. A job cancelled by someone, or ended at a `DEADLINE`,
  is retried as it was.

miniwdl-slurm has no such setting: its retries ask for the same time.
