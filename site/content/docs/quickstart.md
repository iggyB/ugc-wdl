+++
title = "Quickstart"
description = "Check and run a first workflow."
weight = 20
[extra]
group = "Getting started"
+++

Save this as `hello.wdl`:

```txt
version 1.1

workflow hello {
  input {
    String who
  }
  call greet { input: who }
  output {
    String greeting = greet.greeting
  }
}

task greet {
  input {
    String who
  }
  command <<<
    echo "Hello, ~{who}!"
  >>>
  output {
    String greeting = read_string(stdout())
  }
  runtime {
    docker: "ubuntu:24.04"
  }
}
```

## Check it

`check` type-checks the document and its imports, runs miniwdl's linters on
it, and prints an outline:

```txt
$ ugc-wdl check hello.wdl
hello.wdl
    workflow hello
        call greet
    task greet
```

With [ShellCheck](https://www.shellcheck.net) installed, task commands are
checked too.

## Run it

Inputs go on the command line as `key=value`, or in a JSON or YAML file with
`-i`:

```txt
$ ugc-wdl run hello.wdl who=world
...
{
  "dir": "/home/me/20261002_083704_hello",
  "outputs": {
    "hello.greeting": "Hello, world!"
  }
}
```

The log goes to standard error and the result to standard output. Each run
gets its own directory, named after the time and the workflow, with a `_LAST`
link to the latest:

```txt
20261002_083704_hello/
├── workflow.log      the run's log
├── inputs.json       the inputs, as given
├── outputs.json      the outputs
├── out/              links to the output files
├── call-greet/       one directory per call: task.log, command, stdout.txt,
│                     stderr.txt, inputs.json, outputs.json, work/
├── wdl/              a copy of the documents
├── rerun             a script to run it again
└── .ugc/             ugc-wdl's event stream, for the TUI
```

Without Docker, add `--cfg` with a file that sets
`[scheduler] container_backend = local`, or set
`MINIWDL__SCHEDULER__CONTAINER_BACKEND=local`, to run the task on the host.

## Watch it

For anything longer, run it with `--tui`. The run starts in the background and
the terminal shows its calls, logs and progress; quit with `q` and the run
keeps going. `ugc-wdl tui` picks it up again. See
[Watching a run](@/docs/tui.md).

## Next

- [Running workflows](@/docs/run.md): inputs, outputs, retries and failures.
- [Checking first](@/docs/checking.md): check inputs and see the plan without
  running.
- [Backends](@/docs/docker.md): Docker, Singularity or Apptainer, Slurm.
- [Caching](@/docs/caching.md): reuse finished calls between runs.
- [Reports](@/docs/reports.md): each task's time, CPU and memory.
