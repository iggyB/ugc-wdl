+++
title = "Singularity and Apptainer"
description = "Run tasks in Singularity or Apptainer, as on most HPC systems."
weight = 55
[extra]
group = "Backends"
+++

```ini
[scheduler]
container_backend = singularity
```

Each task runs in `singularity exec`, as in miniwdl, with the same
`[singularity]` settings:

| Setting | Default | Meaning |
| --- | --- | --- |
| `exe` | `["singularity"]` | the command to run |
| `run_options` | `--containall --no-mount hostfs --fakeroot` | options for `exec` |
| `image_cache` | (none) | a directory to keep pulled images in, across runs |

The image is pulled from its Docker registry to a SIF file, and the task's
files are bound in, with `/tmp` and `/var/tmp` in a scratch directory.

Two things work where miniwdl's don't:

- Without an `image_cache`, each image is pulled **once per run**; miniwdl
  pulls it again for every task, which makes large scatters slow (100 tasks:
  6.8 s against 85 s, see [Benchmarks](@/benchmarks.md)).
- When `singularity` isn't installed, `apptainer` is used.

Set an `image_cache` on a shared filesystem to pull each image only once,
ever. On a cluster, see [Slurm](@/docs/slurm.md) to run each task as a job.
