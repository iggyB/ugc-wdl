+++
title = "Watching a run"
description = "The terminal UI: calls, logs, Slurm jobs, runs, config, and cancelling."
weight = 80
[extra]
group = "Watching runs"
+++

```sh
ugc-wdl run --tui workflow.wdl ...   # start a run in the background and watch it
ugc-wdl tui [RUN_DIR]                # watch a run, going or finished
```

`ugc-wdl tui` opens a terminal view of a run, by default the latest one
(`_LAST`) in the current directory. It follows the run's event stream
(`.ugc/events.jsonl`) rather than talking to the runner, so it works from
another login node, after a dropped ssh session, and on runs that finished
long ago.

`run --tui` starts the run in the background (its log goes to
`.ugc/runner.log` in the run directory) and opens the view on it. Quitting the
view, or losing the terminal, leaves the run going.

{{ shot(name="calls", alt="The Calls pane during a run, with the align scatter unfolded: finished, running and queued shards.") }}

The header shows the run's progress, whether the runner is alive (from its
heartbeats), and five panes, `1` to `5`.

## Calls

The workflow's calls in order, with scatters folded into one row with a
progress bar. `Space` unfolds a scatter, `g` shows its shards as a grid: a
mark for each, in tens, whose shape says its state with or without colors
(`●` done, `◐` running, `○` waiting to start, `×` failed, `◌` cancelled). The
arrow keys move over the shards, and `Enter` shows the details of the one in
brackets. The progress bars are made of the same marks, with dots for what
hasn't started, and the counts under the run's bar name them.
`QUEUED` calls wait for a task slot, and `PENDING` ones for the CPUs and
memory they asked for, their image, their Slurm job to start (with Slurm's
reason), or another run that is computing the same call (with
[claims on the call cache](@/docs/caching.md#runs-that-start-together));
calls not started yet are `WAITING`.

{{ shot(name="grid", alt="A scatter's shards as a grid of marks, shaped and coloured by state.") }}

`Enter` shows a call's details: why it failed (with `OUT_OF_MEMORY` and the
like from `sacct` on Slurm), what it used (CPU time and peak memory, against
the memory it asked for), the command that reruns just that task (`r` copies
it), and the end of its `stderr.txt`. The details take four fifths of the
pane, or all of a small one, and the stderr fills what the rest leaves, so a
larger terminal shows more of it. For the whole run, see
[Reports](@/docs/reports.md). `f` shows only failed calls, `/`
searches, `o` sorts. A failed run opens on its failed calls, at the first
task that failed.

{{ shot(name="failed", alt="A failed run: the failed call's details, its stderr and the command to rerun it.") }}

## Logs

A call's `stderr.txt`, `stdout.txt`, `task.log`, `command`, inputs and outputs
(`Tab` switches), followed as they grow (`F`), searchable (`/`, `n`), with `[`
and `]` for the previous and next call. `w` shows the run's own log. For a
task that was tried again, the standard error and output shown, here and in
its details, are those of its latest try (`stderr2.txt`, `stderr3.txt`...).

{{ shot(name="logs", alt="The Logs pane showing a call's task.log.") }}

## Slurm jobs, runs and config

- **Slurm jobs**: the run's jobs, their state, why they wait and for how long.
- **Runs**: the runs in the same directory, newest first; `Enter` opens one.
  miniwdl's run directories, which have no event stream, open in a reduced
  view built from their files.
- **Config**: the run's configuration, with where each value came from (the
  defaults, a cfg file, a `MINIWDL__` variable or the command line).

{{ shot(name="config", alt="The Config pane: every setting and where its value came from.") }}

## Cancelling

`Ctrl+D` cancels the selected call, scatter or Slurm job, and `X` the whole run
(after you type `yes`). The TUI asks the runner through the run's
`.ugc/control/` directory, so this works from any machine that sees the run
directory. The prompt first says what will happen, including whether
`fail_fast` fails the run. If the runner has died, the TUI offers to `scancel`
the run's Slurm jobs that are still queued or running.

## Other keys

`y` copies a call's directory to the terminal's clipboard (over ssh too, with
OSC 52). `?` lists every key. `NO_COLOR` or `--no-color` turns colours off.

## Building without it

The TUI is a default cargo feature; `cargo build --release
--no-default-features` builds ugc-wdl without it.
