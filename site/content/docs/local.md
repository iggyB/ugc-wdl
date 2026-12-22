+++
title = "Local"
description = "Run tasks as plain processes on the host, without containers."
weight = 65
[extra]
group = "Backends"
+++

```ini
[scheduler]
container_backend = local
```

or, for one run:

```sh
MINIWDL__SCHEDULER__CONTAINER_BACKEND=local ugc-wdl run workflow.wdl ...
```

Each task's command runs as a process on the host, in its call's `work/`
directory, with the tools installed there; the `docker` runtime key is
ignored. CPU and memory are still counted for scheduling, and Ctrl-C stops the
processes.

It's useful for development, for workflows of shell steps that need no
image, and on machines without a container runtime. It's also fast: a
1,000-way scatter of trivial tasks takes about 2 seconds.

miniwdl has no such backend, so runs that use it don't compare with miniwdl's.
