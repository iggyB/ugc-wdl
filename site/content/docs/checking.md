+++
title = "Checking before a run"
description = "Check a run's inputs, and see the calls it would make, without running it."
weight = 46
[extra]
group = "Running workflows"
nav = "Checking first"
+++

## Inputs

```sh
ugc-wdl check -i inputs.json workflow.wdl
```

`check -i` checks a document's inputs as `run` would. The inputs can be a JSON
or YAML file, or JSON text. The check runs after the usual outline and lint
warnings, and looks for:

- unknown or misspelled input names;
- values of the wrong type;
- required inputs that are missing;
- input files and directories that don't exist.

It stops at the first problem, with `run`'s message and exit status 2.
`--task NAME` checks a task's inputs instead of the workflow's.

## Dry runs

```sh
ugc-wdl run workflow.wdl -i inputs.json --dry-run
```

`run --dry-run` goes one step further:

1. It loads the configuration.
2. It checks the document and inputs, and that the container backend is
   usable (Docker is running, say).
3. It prints the calls the workflow would make, inside their scatters and
   `if`s, with the calls each one waits on.

It stops there, without creating a run directory:

```txt
$ ugc-wdl run count.wdl files=a.txt --dry-run
workflow w: 2 calls in source, 1 in scatter or if sections
  scatter (f in files)
    call count  task count
  call sum      task sum  after count
```

`--dry-run=dot` prints the same as a Graphviz graph:

```sh
ugc-wdl run count.wdl files=a.txt --dry-run=dot | dot -Tsvg > count.svg
```
