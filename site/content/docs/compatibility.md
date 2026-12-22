+++
title = "Compatibility"
description = "How ugc-wdl is checked against miniwdl, and where they differ."
weight = 95
[extra]
group = "Reference"
+++

"Drop-in" is checked, not assumed. Before every release, miniwdl 1.15.0 is
installed next to ugc-wdl, both are run on the same inputs, and any difference
that isn't listed below holds the release back.

| What | Compared on | Must match |
| --- | --- | --- |
| Parsing | every document in miniwdl's test corpus | accepted or rejected the same way, same error and position |
| `check` | miniwdl's corpus, with and without `--strict`, `--suppress` and ShellCheck | the same outline, warnings, errors and exit status |
| `eval` | the 10,000 expressions in miniwdl's tests, its corpus's declarations, and random expressions | the same values, types and errors |
| `run` | the WDL 1.1 and 1.2 specs' examples and cases written for the purpose, in Docker, Podman, udocker, Apptainer and Slurm | outputs and output files, errors, exit statuses, run directory files |
| Input files | the YAML test suite, 20,000 random YAML documents, 8,000 random input files | the same values and errors as ruamel.yaml and miniwdl |
| `input-template` | miniwdl's corpus | the same templates and errors; `--describe` lists what miniwdl's Python package does (`available_inputs`, `required_inputs`, `effective_outputs`) |
| `zip` | source archives of the corpus's documents | the same archives, logs and errors, and the same results running from them |
| `localize` | cases written for the purpose, with stand-ins for the downloader tools | the same logs, errors, cache entries and run directories |
| `run-self-test` | the self-test workflow, with its real downloads | the same outputs and run directories |
| `configure` | its questions answered on a terminal, with and without an existing file | the same configuration files, logs and exit statuses |
| Call cache | every task and workflow in the corpus | the same cache keys; each runner reuses the other's entries |
| Downloads | URI inputs (https, s3, gs), offline and live | the same downloads, cache entries and run directories |
| Slurm | the same run cases, against miniwdl-slurm 0.4.0 on a one-node cluster | the same results |

If ugc-wdl and miniwdl 1.15.0 do something differently that isn't among the
known differences below, that is a bug:
[please report it](https://github.com/iggyB/ugc-wdl/issues), with the
document and the two results.

## Known differences

- **Logs** are close but not identical: Docker lines differ (containers rather
  than Swarm services) and Python package versions aren't logged.
- **Run directories** also have `.ugc/`, with the event stream and control
  directory.
- `key=value` inputs may come after other options, where miniwdl's argument
  parser rejects them.
- **Integers** are 64-bit: arithmetic that overflows is an error where Python's
  integers grow without limit.
- **Nesting** stops at 10,000 levels, in documents (a chain of that many
  operators, `a + b + ...`, counts), in JSON that `read_json()` reads, and in
  input files. `range()` of more than fits in memory is an error.
- **File names that aren't UTF-8** can be anywhere in a task's directory or
  inside a Directory input or output, but can't be a File or Directory value
  themselves: `glob()` matching one is an error, where miniwdl returns it, and
  so is one given as an argument.
- **`sub()`** runs regular expressions on Rust's engine, which has no
  look-around, backreferences or atomic groups ("unsupported regular
  expression").
- **Two escapes** that miniwdl accepts are errors: `\N{name}` (a character
  by its Unicode name) in a WDL string, and a `\u` escape of a surrogate
  without its pair, in a WDL string or in JSON that `read_json()` reads.
- **Hard-linked outputs across file systems:** with
  `[file_io] output_hardlinks`, an output on another file system than the run
  directory is linked symbolically, with a warning. miniwdl fails there
  ("Invalid cross-device link").
- **Errors** that crash miniwdl with a Python traceback are a one-line message
  in ugc-wdl, with the same exit status.
- **Singularity**: images are pulled once per run rather than per task, and
  `apptainer` is used when `singularity` is missing.
- **`--version`**, run as `miniwdl`, prints one line,
  `miniwdl v1.15.0 (ugc-wdl 0.3.0 779af61)`: the miniwdl version it stands in
  for, as miniwdl writes it, and then its own. miniwdl's lines for its
  plugins don't follow.
- **Python plugins** don't load; miniwdl-slurm is built in, and a
  [task hook](@/docs/hooks.md) does what a task plugin is most used for.
- **Claims on the call cache** (`[call_cache] claim`, off by default): runs
  started together [compute a call they share once](@/docs/caching.md#runs-that-start-together).
  With it off the two runs each compute it, as miniwdl's do.

## Not supported yet

draft-2 documents (those without a `version` statement).
