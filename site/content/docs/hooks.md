+++
title = "Task hook"
description = "A program of yours that sets each task's resources and scheduler settings."
weight = 88
[extra]
group = "Reference"
+++

miniwdl's plugins are Python, so they can't be loaded into ugc-wdl. For
what a task plugin is most used for, changing how a task runs without changing
the workflow, there is a hook: a program of yours, in any language, that
ugc-wdl runs for each task and that answers with the settings to change.

```ini
[task_runtime]
hook = ["/opt/site/bin/task-policy"]
```

The value is a JSON list: the program and its arguments.

## When it runs

Once for each task, after the task's `runtime` section is evaluated and capped
(`[task_runtime] cpu_max`, `memory_max`), and before its first attempt. It
doesn't run for a task whose outputs come from the call cache, and what it
changes is never part of a cache key: the hook can move a task to another
partition or give it more memory without anything being run again.

It isn't run for the tasks that download input files.

With

```ini
[task_runtime]
hook_retries = true
```

it also runs before each retry of a task (`runtime.maxRetries`, or
`preemptible` after an interruption), once the attempt before has failed and
ugc-wdl's own adjustments are made (more memory after running out of it, more
time after a Slurm time limit, if those are set). It's then told how that
attempt ended, and has the last word on what the retry asks for, or on whether
there is a retry at all.

## What it's given

One JSON object on its standard input:

```json
{
  "hook": "task",
  "version": 1,
  "task": "align",
  "call": "call-align-3",
  "call_path": "call-sample-0/call-align-3",
  "run_dir": "/runs/20261119_101500_wf/call-sample-0/call-align-3",
  "attempt": 1,
  "previous": null,
  "runtime": {"docker": "ubuntu:22.04", "cpu": 8, "memory_reservation": 17179869184},
  "limits": {"cpu": null, "mem_bytes": null},
  "config": {"scheduler": {"task_concurrency": "50"}, "site": {"policy": "/opt/site/policy.tsv"}}
}
```

- `task` is the task's name in its WDL document, and `call` the call's
  directory name; `call_path` is that directory relative to the run's.
- `attempt` is the attempt the task is about to make, from 1. Before a retry
  (`hook_retries`) it's 2 or more and `previous` says how the attempt before
  ended: the members of that attempt's error as in `error.json` (`error`, the
  class; for a failed command `exit_status`, `stderr_file` and `stdout_file`;
  with Slurm `slurm_job` and `slurm_state`), and `out_of_memory` and
  `timed_out`, true if it was killed for memory or ended for its time limit.
  For example:

  ```json
  "attempt": 2,
  "previous": {"error": "CommandFailed", "exit_status": 1, "slurm_job": "4711",
               "slurm_state": "TIMEOUT", "out_of_memory": false, "timed_out": true}
  ```
- `runtime` holds the evaluated values under miniwdl's names for them:
  `docker`, `cpu`, `memory_reservation` and `memory_limit` (bytes),
  `maxRetries`, `preemptible`, `returnCodes`, and for Slurm `time_minutes`,
  `slurm_partition`, `slurm_account`, `slurm_constraint`, `gpuCount`,
  `gpuType` and the `_gpu` variants of the partition and the account. A value
  the task doesn't have is left out.
- `limits` are the host's CPUs and memory, or `null` where there is no limit
  (with Slurm).
- `config` is every option of the configuration that has a value, as text,
  with `MINIWDL__SECTION__KEY` variables and command-line options applied.
  A section of your own is there too, so the hook can have its settings in
  the same file, and a run can change one through the environment.

## What it answers

One JSON object on its standard output, or nothing at all:

```json
{
  "runtime": {"cpu": 16, "time_minutes": 720, "slurm_partition": "long", "gpuType": null},
  "log": [
    {"level": "notice", "message": "site policy applied", "fields": {"summary": "cpu 8 -> 16"}}
  ]
}
```

- Each member of `runtime` replaces that value; `null` takes it away. These
  can be set: `cpu`, `memory_reservation`, `memory_limit`, `maxRetries`,
  `preemptible`, `docker`, `time_minutes`, `slurm_partition`,
  `slurm_partition_gpu`, `slurm_account`, `slurm_account_gpu`,
  `slurm_constraint`, `gpuCount` and `gpuType`.
- Before a retry, `"retry": false` ends the retries: the task fails with the
  error of the attempt before, as it would have with none left, and the log
  says `task hook: the task is not retried` with the answer's `"reason"`. Use
  it for a failure that more of the same can't cure, such as a request the
  cluster refuses. Before the first attempt it's ignored.
- Each record of `log` becomes a line of the task's log, and so of
  `workflow.log` and, with `--log-json`, `workflow.log.json`, with its
  `fields`. The levels are `debug`, `verbose`, `info` (the default),
  `notice`, `warning` and `error`.

If the hook exits with a status other than zero, the task fails with what the
hook wrote to its standard error. So does an answer that can't be read, or
that sets a value that can't be set.

The values are applied as given: the hook is the last word, after the caps.
The task's command has been written by then, so a WDL 1.2 command that uses
`task.cpu` or `task.memory` sees the values from before the hook.

A hook written in shell should print what it read with `printf '%s'`, not
`echo`, which in some shells turns the `\n` of a JSON string into a line
break.
