+++
title = "Cleaning up runs"
description = "Delete old run directories, keeping what later runs and the call cache still need."
weight = 48
[extra]
group = "Running workflows"
nav = "Cleaning up"
+++

```sh
ugc-wdl cleanup [DIR] [--keep N] [--keep-cached] [-n] [-y]
```

Run directories pile up during development. `cleanup` deletes old ones under
a directory of runs (the current directory by default).

It keeps:

- the newest successful run, or the newest `N` with `--keep N`;
- the run `_LAST` points to;
- runs still going. A run in progress holds a lock on its top-level log, as
  it does with miniwdl.

A kept run whose calls came from the [call cache](@/docs/caching.md) points
at files in the runs that made them, and so does a run that was given another
run's output as an input. Those calls' directories are kept, with the links
under `out/` that lead to them, and the rest of those runs is deleted. What's
left of such a run has a `.ugc-pruned` file in it, and no longer counts as a
successful run to keep. A run that a kept run was given whole, as a Directory,
is kept whole.

With `--keep-cached`, whatever the call cache's entries point at is kept too,
so later runs can still reuse them. The call cache is the one the
configuration names (`--cfg`, as for `run`); `cleanup` says so if there is
none there.

`--dry-run` (`-n`) shows what would be deleted and how much space it would
free. Otherwise `cleanup` asks before deleting, unless you give `--yes` (`-y`),
and looks at the runs again once you've answered: what has come into use in
the meantime is left alone. The space is the files' sizes, with a file that
has hard links elsewhere (as with `output_hardlinks`) counted only if all of
them go.

A run that can't be deleted whole (files owned by another user, say) stays
under its name with a `.ugc-pruned` file, and the next `cleanup` tries again.
