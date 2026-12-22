+++
title = "Reports and resource usage"
description = "Each task's time, CPU and peak memory, an HTML timeline report and a trace table."
weight = 82
[extra]
group = "Watching runs"
nav = "Reports"
+++

```sh
ugc-wdl run --report workflow.wdl ...   # write the report when the run ends
ugc-wdl report [RUN_DIR]                # write it for a run, going or finished
```

## What each task used

Each attempt of a task records its wall time, CPU time and peak memory, as a
`usage` event in the run's `.ugc/events.jsonl`. How it's measured depends on
the backend:

| Backend | Measured with |
| --- | --- |
| local, Singularity/Apptainer, udocker | the process tree's resource usage (`wait4`): CPU time, and the largest resident set of any of its processes |
| Docker, Podman | the container's cgroup counters (`memory.peak` and `cpu.stat`, or cgroup v1's `memory.max_usage_in_bytes` and `cpuacct.usage`), read by the container's shell once the command ends |
| Slurm | `sacct` (`MaxRSS`, `TotalCPU`, `ElapsedRaw`), when the cluster keeps accounting |

A cgroup's memory includes the page cache, so a task that reads large files
can show more than its resident set. A container killed for memory shows its
limit. On Slurm, how close `MaxRSS` comes depends on the cluster's
`JobAcctGatherFrequency`, and on some clusters it counts the page cache too:
if task after task peaks at just what it asked for and none is killed, that
is the cache filling the job's allowance, not what the tasks need.

The [TUI](@/docs/tui.md) shows a call's usage in its details.

## The report

`ugc-wdl report` writes `report.html` and `trace.tsv` into the run
directory. Without `RUN_DIR` it uses the latest run, and `-o` and `--trace`
write the files elsewhere. `run --report` writes them when the run ends.

The report is one self-contained page with:

- the run's summary;
- a timeline of every attempt: time waiting for a slot, an image or
  resources, then running, coloured by how it ended;
- a table per task: median and longest time, CPU use, and peak memory against
  what the task asked for, flagged at 90% or more;
- every attempt, sortable.

{{ report_shot(alt="The report of the demo run behind the TUI screenshots: the summary, a timeline with each attempt's wait in grey and its run in blue, and each task's time, CPU and memory.") }}

`trace.tsv` has one row per attempt, for a spreadsheet or pandas:

| Columns | What they hold |
| --- | --- |
| `call`, `task`, `attempt`, `state` | which attempt, and how it ended |
| `queued`, `start`, `end` | when it was queued, started and ended (local time) |
| `wait_seconds`, `wall_seconds` | time spent waiting, and running |
| `cpu_seconds`, `cpu_percent` | CPU time, and as a share of wall time (200% is two CPUs busy) |
| `peak_memory_bytes` | peak memory, measured as above |
| `cpu_requested`, `memory_requested_bytes` | what the task's runtime section asked for |
| `usage_source` | how it was measured: `rusage`, `cgroup` or `sacct` |
| `slurm_job`, `nodes` | the Slurm job and the nodes it ran on |

Tasks that run out of memory can ask for more on their next attempt; see
[Retrying with more memory](@/docs/run.md#retrying-with-more-memory).
