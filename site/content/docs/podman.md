+++
title = "Podman and udocker"
description = "Run tasks in Podman or udocker containers, as miniwdl does."
weight = 52
[extra]
group = "Backends"
+++

```ini
[scheduler]
container_backend = podman    # or udocker
```

## Podman

Each task runs in `podman run`, as in miniwdl, with `cpu` and `memory` limits
and `--as-me`. By default Podman runs through no-password `sudo`
(`[podman] exe = ["sudo", "-n", "podman"]`); set `exe = ["podman"]` for
rootless Podman. Afterwards the files the task made are given back to your
user (`[file_io] chown`).

Three things work where they don't in miniwdl:

- **Rootless Podman with the default settings.** There your user is root
  inside the container, so that's whom the files are given back to. miniwdl
  gives them to your user's own number inside, which outside is a subordinate
  user: the task then fails on files it can no longer touch, unless
  `[file_io] chown = false`.
- **A run directory with a space in its name**, for which miniwdl's step that
  gives the files back fails.
- **Stopping a run.** The container is killed at once and removed, as with
  Docker. (A SIGTERM wouldn't reach the command: it goes to the container's
  first process, which ignores it. So there is no ten seconds for the command
  to finish in, as there is without a container.)

With a `podman` that is a client of a service (`podman --remote`, or Podman
on macOS), a task's CPU time and memory aren't measured for the
[run report](@/docs/reports.md).

## udocker

Each task runs in `udocker run`, with `[udocker] exe` (default
`["udocker", "--allow-root"]`) and `run_options` (default
`["--nobanner", "--rm"]`). udocker needs no daemon and no root, which makes it
an option on machines where you can't install Docker.

## Both

- Each image is pulled once per run.
- What the container command prints goes to `podman.log.txt` or
  `udocker.log.txt` in the task's directory.
- Both are compared with miniwdl on the same cases as Docker is, and must
  give the same results.
