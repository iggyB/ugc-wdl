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
