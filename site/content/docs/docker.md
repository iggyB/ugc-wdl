+++
title = "Docker"
description = "Run each task in its own Docker container."
weight = 50
[extra]
group = "Backends"
+++

Docker is the default backend. Each task runs in a container of the image in
its `runtime { docker: ... }` (or `container:`), with the default from
`[task_runtime] defaults` when it has none.

- One container per task, made and run with the `docker` command (`create`,
  `start`, `wait`, `rm`). miniwdl runs tasks as Docker Swarm services; the
  results are the same, and `container_backend = docker_swarm` is accepted,
  meaning plain Docker. Of the `[docker_swarm]` settings only `allow_networks`
  applies.
- A task with `runtime.inlineDockerfile` runs in an image built from it, as
  in miniwdl. The image is reused once built, and a build's log goes to
  `inlineDockerfile.log` in the task's directory.
- `cpu` becomes the container's CPU limit and `memory` its memory
  reservation, with a hard limit too when `[task_runtime]
  memory_limit_multiplier` is set, as in miniwdl. Both count against the
  host's CPUs and memory when scheduling.
- The task's inputs are mounted at the same paths as in miniwdl, under
  `/mnt/miniwdl_task_container/work/_miniwdl_inputs/`, so commands that show
  paths behave the same.
- `--as-me` runs containers as your user; `--env` passes environment
  variables in; `--copy-input-files` copies inputs instead of mounting them
  read-only.
- Ctrl-C, or a failed call with `fail_fast`, stops and removes running
  containers.

Docker needs to be running and usable by your user (`docker info` works).
