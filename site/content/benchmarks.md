+++
title = "Benchmarks"
description = "How long ugc-wdl and miniwdl take to run the same scatter."
template = "page.html"
+++

Wide scatters are where a runner's own overhead shows: each call is a
container (or a job) to start, follow and clean up. These runs time a scatter
of trivial tasks (each echoes a number) with both runners and check that the
outputs are the same.

{{ bench() }}

## Setup

- A 4-CPU Linux VM; Docker, Apptainer 1.5.4, and a one-node Slurm 23.11
  cluster on the same VM.
- miniwdl 1.15.0, with miniwdl-slurm 0.4.0 for Slurm.
- Wall-clock time of the whole `run`.

## What the numbers say

- **Docker**: most of ugc-wdl's 126 s is Docker starting 1,000 containers,
  about half a second each; miniwdl runs each task as a Swarm service, at about
  1.4 s each. Without containers (the [local backend](@/docs/local.md), which
  miniwdl doesn't have) the same scatter takes about 2 s, and 10,000 calls 17 s.
- **Apptainer**: miniwdl's default configuration pulls the image again for
  every task; ugc-wdl pulls it once per run. With an `image_cache`, so that
  both pull it once, they're close (11.1 s against 12.3 s for 200 calls), since
  Apptainer starting containers is nearly all of it.
- **Slurm**: miniwdl-slurm waits on each job with `sbatch --wait`, which checks
  on it after 2 s, 10 s and then every 32 s; ugc-wdl follows all jobs with
  one `squeue` thread and notices within half a second. The gap grows with
  longer tasks: a 3-second task takes 10 s with `sbatch --wait` and an
  11-second one 42 s. At 200 calls, the test cluster, which starts about one
  job a second, is the limit.

## Run it yourself

The workflow is a scatter of `n` calls of a task that echoes its number:

```wdl
version 1.1

workflow wide {
  input {
    Int n = 1000
    String image = "ubuntu:22.04"
  }
  scatter (i in range(n)) {
    call t { input: i = i, image = image }
  }
  output {
    Array[Int] out = t.out
  }
}

task t {
  input {
    Int i
    String image
  }
  command <<<
    echo ~{i}
  >>>
  output {
    Int out = read_int(stdout())
  }
  runtime {
    docker: image
  }
}
```

Save it as `scatter.wdl` and time each runner on it, in an empty directory
each:

```sh
time ugc-wdl run scatter.wdl n=1000
time miniwdl run scatter.wdl n=1000
```

- For Apptainer, set `[scheduler] container_backend = singularity` in the
  configuration both read. Without an `image_cache`, miniwdl pulls the image
  for every task.
- For Slurm, set `container_backend = slurm_singularity` and
  `task_concurrency = 200`, as miniwdl-slurm suggests. miniwdl needs the
  miniwdl-slurm plugin for it.
- `container_backend = local` runs ugc-wdl without containers, which shows
  the runner's own overhead.
