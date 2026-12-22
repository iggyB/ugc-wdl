+++
title = "Inputs"
description = "JSON and YAML input files, URL inputs and the download cache."
weight = 42
[extra]
group = "Running workflows"
+++

## Input files

`-i` takes a JSON or YAML file, or its `http(s)://` URL (or inline JSON, or `-`
for standard input).
Both are read as miniwdl reads them, with a port of the YAML loader it uses
(ruamel.yaml's safe loader), so the same files work with the same quirks:
duplicate keys are errors, keys starting with `#` are skipped, and values get
the same WDL types and errors.

```yaml
# inputs.yaml
samples:
  - NA12878
  - NA12891
reference: GRCh38
```

```sh
ugc-wdl run variants.wdl -i inputs.yaml
```

`ugc-wdl input-template variants.wdl` prints a template of the inputs
(`--task` for a task, `--no-namespace` without the workflow's name).

## Listing the inputs

The template has only the inputs that must be given. For a program that
needs to know every input a workflow takes, `--describe` prints them all as
JSON, with the workflow's outputs:

```sh
ugc-wdl input-template --describe variants.wdl
```

```json
{
  "name": "variants",
  "kind": "workflow",
  "inputs": [
    {
      "name": "variants.reads",
      "type": "File",
      "required": true,
      "default": null,
      "parameter_meta": {"help": "HiFi reads"}
    },
    {
      "name": "variants.align.threads",
      "type": "Int",
      "required": false,
      "default": "4",
      "parameter_meta": "threads to use"
    }
  ],
  "outputs": [
    {"name": "variants.calls", "type": "File"}
  ]
}
```

- The inputs are the ones `run` accepts, in the order it lists them: the
  workflow's own, then for each call the inputs it leaves open, under the
  call's name (`align.threads`), and so on down through subworkflows
  (`upstream.align.threads`). A WDL 1.1 task also has `_runtime`.
- `default` is the default's expression as text, or `null` without one. An
  input is `required` if it has no default and its type isn't optional.
- `parameter_meta` is what the task or workflow that declares the input says
  of it in its `parameter_meta` section, as is, or `null`.
- The names start with the workflow's name, as the keys of an input file do;
  `--no-namespace` leaves it out. `--task` describes a task.

miniwdl has no such option: there, this takes its Python package
(`Workflow.available_inputs`). The two give the same list.

## Files at URLs

`File` inputs can be `https://`, `http://`, `ftp://`, `s3://` or `gs://`
URIs. They're downloaded as miniwdl downloads them: by its downloader tasks
(aria2c, the AWS CLI and gsutil, in the images set in `[download_aria2c]`,
`[download_awscli]` and `[download_gsutil]`), run like any other task, with
their run directories under `download/`.

- A workflow's input URIs are downloaded before it starts, up to
  `[scheduler] download_concurrency` at once.
- A call's own URIs are downloaded before the call starts.
- `[download_awscli] host_credentials = true` passes your AWS credentials to
  the downloader.

## The download cache

```ini
[download_cache]
put = true
get = true
dir = /data/download_cache
```

With the download cache on, downloaded files are kept under `dir` and reused
by later runs, at the same paths and with the same rules (`enable_patterns`,
`disable_patterns`, `ignore_query`) and locks as miniwdl's. miniwdl and
ugc-wdl can share one download cache directory.

`ugc-wdl localize` fills the download cache ahead of a run, as
`miniwdl localize` does. It downloads the URIs among a run's inputs
(`localize WORKFLOW.wdl INPUTS.json`), or the ones given with `--file URI` and
`--directory URI`. It needs `[download_cache] put = true` (and `get = true`
for runs to use what it downloaded), and `--no-cache` downloads again what's
already cached.
