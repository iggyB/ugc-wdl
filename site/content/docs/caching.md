+++
title = "Call cache"
description = "Reuse finished calls between runs, and share them with miniwdl."
weight = 44
[extra]
group = "Running workflows"
+++

```ini
[call_cache]
put = true
get = true
```

With the call cache on, `run` stores each successful call's outputs and reuses
them for any later call of the same task or workflow with the same inputs, as
long as the files involved haven't changed since. Rerunning a workflow after
fixing its last step reruns only that step.

- `put` stores results, `get` looks them up. `--no-cache` skips the lookup for
  one run.
- Entries are kept under `[call_cache] dir`, by default
  `~/.cache/ugc-wdl`.

## Runs that start together

The cache is looked up before a call runs and stored to after it. Two runs
started at the same moment that share a call (the same task with the same
inputs: a reference being indexed, a catalog being prepared) each find
nothing, and each compute it. With

```ini
[call_cache]
put = true
get = true
claim = true
```

a run claims a call's cache key before computing it, and a run that finds
another's claim waits for that result instead:

- The claim is a small file beside the entry, `<key>.claim`, naming the host
  and process that hold it. It's removed when the task ends.
- The run that waits logs `call cache: waiting for the run that is computing
  this call`, and then takes the result as any cache hit. In the
  [TUI](@/docs/tui.md) its call is `PENDING (another run is computing it)`.
- If the other run's task fails, every run that waited for it runs the call
  itself, at once: a call that fails is not tried by one run after another. A
  note of the failure, `<key>.failed`, stays beside the entry until a result
  is stored for the call.
- If the other run is stopped before the call ends (it was cancelled, or
  another of its calls failed), one of the runs that waited claims the call
  and the rest wait for that one.
- A run that is killed leaves its claims behind. The holder of a claim keeps
  the file's modification time fresh; one not refreshed for
  `claim_stale_after` seconds (120 by default) is taken over.
- Only tasks are claimed, not whole workflows, and only with `put` and `get`
  both on. A call that waits holds its place among `task_concurrency`.
- Nothing depends on the claim for correctness: at worst a call is computed
  twice, which is what happens without it.

miniwdl has no claims and doesn't see them: a miniwdl run started beside a
ugc-wdl run on the same cache computes the call, and stores the same entry.

## Sharing with miniwdl

The cache keys and entries are miniwdl's own, so the two runners can use one
cache. Point both at the same directory, for example miniwdl's default:

```ini
[call_cache]
put = true
get = true
dir = ~/.cache/miniwdl
```

Then a call miniwdl finished is reused by ugc-wdl, and the other way round.
Every release is checked for this: that each runner reuses the other's
entries, and that both compute the same keys for every task and workflow in
miniwdl's test corpus.

The [download cache](@/docs/inputs.md#the-download-cache) is shared the same
way.
