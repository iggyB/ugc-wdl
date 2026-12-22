+++
title = "Command-line reference"
description = "Every command and option, from ugc-wdl's own --help."
weight = 90
template = "docs-page.html"
[extra]
group = "Reference"
nav = "Commands"
+++

<!-- Generated from `ugc-wdl COMMAND --help`; don't edit. -->

The commands and options are miniwdl's, so its documentation applies too.
This page is the `--help` of each command.

```txt
A small, fast WDL runner; a drop-in replacement for miniwdl

Usage: ugc-wdl <COMMAND>

Commands:
  check           Validate a WDL document; show an outline with lint warnings
  configure       Generate runner config file / display effective config
  run             Run workflow/task locally with built-in runtime
  run-self-test   Run a short built-in workflow to test system configuration
  input-template  Generate JSON template for WDL inputs
  eval            Evaluate a WDL expression
  zip             Zip WDL source
  localize        Download URI input Files to local cache for use in subsequent runs
  tui             Watch a run (running or finished) in a terminal UI, and cancel it or its calls
  cleanup         Delete old runs, keeping the newest successful ones and what they use
  report          Write a run's timeline and resource usage report (report.html, trace.tsv)
  help            Print this message or the help of the given subcommand(s)

Options:
  -h, --help     Print help
  -V, --version  Print version
```

## `run`

```txt
Run workflow/task locally with built-in runtime

Usage: ugc-wdl run [OPTIONS] <URI> [input_key=value]...

Arguments:
  <URI>                 WDL document filename/URI
  [input_key=value]...  Workflow inputs. For arrays repeat, key=value1 key=value2 ...

Options:
  -p, --path <DIR>          local directory to search for imports (can supply multiple times)
      --no-outside-imports  deny local imports from outside directory of main WDL file (or --path)
      --no-quant-check      relax static typechecking of optional types, and permit coercion of T to Array[T]
      --debug               maximally verbose logging & exception tracebacks
  -h, --help                Print help

input:
  -i, --input <INPUT.json>  Cromwell-style input JSON object, filename, or -
      --empty <input_key>   explicitly set a string input to the empty string OR an array input to the empty array
      --none <input_key>    explicitly set an optional input to None (to override a default)
      --task <TASK_NAME>    name of task to run (for WDL documents with multiple tasks & no workflow)
  -j, --json                just print Cromwell-style input JSON to standard output, then exit

output:
  -d, --dir <DIR>           directory under which to create a timestamp-named subdirectory for this run
      --error-json          upon failure, print error information JSON to standard output
  -o <OUT.json>             write JSON output/error to specified file instead of standard output
      --tui                 start the run in the background and watch it in a terminal UI (quitting the UI or losing the terminal leaves the run going; reattach with `ugc-wdl tui`)
      --dry-run[=<FORMAT>]  check the configuration, document and inputs, then print the calls the workflow would make and what each waits on, and stop without running anything (`--dry-run=dot` prints a Graphviz graph instead) [possible values: text, dot]
      --report              when the run ends, write report.html (timeline and resource usage) and trace.tsv in the run directory (also `ugc-wdl report RUN_DIR`)

logging:
  -v, --verbose...  increase logging detail & stream tasks' stderr
      --no-color    disable colored logging and status bar on terminal (also set by NO_COLOR)
      --log-json    write all logs in JSON

configuration:
      --cfg <FILE>
          configuration file to load (in preference to MINIWDL_CFG or XDG_CONFIG_{HOME,DIRS}/miniwdl.cfg)
      --runtime-defaults <JSON>
          default runtime settings for all tasks (JSON filename or literal object)
      --no-cache
          override any configuration enabling cache lookup for call outputs & downloaded files
      --env <VARNAME[=VALUE]>
          environment variable to pass through to [or set outright in] all task environments
      --copy-input-files
          copy input files for each task and mount them read/write
      --copy-input-files-for <TASK_NAME>
          copy input files only for specifically named task (can supply multiple times)
      --as-me
          run all containers as the invoking user uid:gid
```

## `check`

```txt
Validate a WDL document; show an outline with lint warnings

Usage: ugc-wdl check [OPTIONS] <WDL_URI>...

Arguments:
  <WDL_URI>...  WDL document filename/URI

Options:
      --strict                        exit with nonzero status code if any lint warnings are shown
      --suppress <Warning1,Warning2>  comma-separated set of warnings to disable globally
      --no-suppress                   show warnings even if they have inline suppression comments
  -i, --input <INPUT.json>            also check these inputs for the document (a JSON or YAML file, or JSON), as `run` would: names, types, required inputs and that input files exist
      --task <TASK_NAME>              with --input: the task to check them for, in a document with several tasks and no workflow
  -p, --path <DIR>                    local directory to search for imports (can supply multiple times)
      --no-outside-imports            deny local imports from outside directory of main WDL file (or --path)
      --no-quant-check                relax static typechecking of optional types, and permit coercion of T to Array[T]
      --debug                         maximally verbose logging & exception tracebacks
  -h, --help                          Print help
```

## `input-template`

```txt
Generate JSON template for WDL inputs

Usage: ugc-wdl input-template [OPTIONS] [WDL_URI]

Arguments:
  [WDL_URI]  WDL document filename/URI

Options:
      --task <TASK_NAME>    name of task (for WDL documents with multiple tasks & no workflow)
      --no-namespace        omit top-level workflow name prefix
      --describe            instead of a template, describe every input (those of the calls too) and output as JSON: name, type, whether required, default expression and parameter_meta
  -p, --path <DIR>          local directory to search for imports (can supply multiple times)
      --no-outside-imports  deny local imports from outside directory of main WDL file (or --path)
      --no-quant-check      relax static typechecking of optional types, and permit coercion of T to Array[T]
      --debug               maximally verbose logging & exception tracebacks
  -h, --help                Print help
```

## `eval`

```txt
Evaluate an isolated WDL expression and print JSON value

Usage: ugc-wdl eval [OPTIONS] [DECL ...] EXPR

Arguments:
  <DECL ... EXPR>...
          Declarations in evaluator environment (e.g. 'Int n = 42'), then the WDL expression to evaluate (e.g. '[n, n/2]')

Options:
  -v, --wdl-version <WDL_VERSION>
          WDL version (default: development)
          
          [default: development]

  -t, --type
          report type as well as JSON value

  -p, --path <DIR>
          local directory to search for imports (can supply multiple times)

      --no-outside-imports
          deny local imports from outside directory of main WDL file (or --path)

      --no-quant-check
          relax static typechecking of optional types, and permit coercion of T to Array[T]

      --debug
          maximally verbose logging & exception tracebacks

  -h, --help
          Print help (see a summary with '-h')
```

## `zip`

```txt
Zip WDL source file along with all imports

Usage: ugc-wdl zip [OPTIONS] <WDL_FILE>

Arguments:
  <WDL_FILE>
          top-level WDL file

Options:
  -o, --output <ZIP_FILE>
          destination filename [WDL_FILE.zip]

  -f, --force
          overwrite existing file

  -i, --input <JSON_OR_FILE>
          input JSON to include as defaults
          
          [alias: --inputs]

  -a, --additional <FILE>
          Additional files, directories, or glob patterns to include in the zip. Files will be included relative to WDL source files. Can be supplied multiple times
          
          [alias: --add]

  -p, --path <DIR>
          local directory to search for imports (can supply multiple times)

      --no-outside-imports
          deny local imports from outside directory of main WDL file (or --path)

      --no-quant-check
          relax static typechecking of optional types, and permit coercion of T to Array[T]

      --debug
          maximally verbose logging & exception tracebacks

  -h, --help
          Print help (see a summary with '-h')
```

## `localize`

```txt
Prime the local download cache with URI File/Directory inputs found in Cromwell-style input JSON. This is only needed if it's useful to perform downloads in advance rather than on next run start.

Usage: ugc-wdl localize [OPTIONS] [DOC.wdl] [INPUT.json]

Arguments:
  [DOC.wdl]
          WDL document filename/URI

  [INPUT.json]
          input JSON filename (- for standard input) or literal object

Options:
      --task <TASK_NAME>
          name of task (for WDL documents with multiple tasks & no workflow)

      --file <URI>
          additional File URI to process; if present then WDL & JSON may be omitted

      --directory <URI>
          additional Directory URI to process; if present then WDL & JSON may be omitted

      --no-cache
          if a URI is already cached, re-download and replace it

      --cfg <FILE>
          configuration file to load (in preference to MINIWDL_CFG or XDG_CONFIG_{HOME,DIRS}/miniwdl.cfg)

  -p, --path <DIR>
          local directory to search for imports (can supply multiple times)

      --no-outside-imports
          deny local imports from outside directory of main WDL file (or --path)

      --no-quant-check
          relax static typechecking of optional types, and permit coercion of T to Array[T]

      --debug
          maximally verbose logging & exception tracebacks

  -h, --help
          Print help (see a summary with '-h')

logging:
  -v, --verbose
          increase logging detail & stream tasks' stderr

      --no-color
          disable colored logging and status bar on terminal (also set by NO_COLOR)

      --log-json
          write all logs in JSON
```

## `run-self-test`

```txt
Run a short built-in workflow to test system configuration

Usage: ugc-wdl run-self-test [OPTIONS]

Options:
      --dir <DIR>           run the test in specified directory, instead of some new temporary directory
      --cfg <FILE>          configuration file to load (in preference to MINIWDL_CFG or XDG_CONFIG_{HOME,DIRS}/miniwdl.cfg)
      --log-json            write all logs in JSON
      --as-me               run all containers as the current user uid:gid
  -p, --path <DIR>          local directory to search for imports (can supply multiple times)
      --no-outside-imports  deny local imports from outside directory of main WDL file (or --path)
      --no-quant-check      relax static typechecking of optional types, and permit coercion of T to Array[T]
      --debug               maximally verbose logging & exception tracebacks
  -h, --help                Print help
```

## `configure`

```txt
Generate runner config file / display effective config

Usage: ugc-wdl configure [OPTIONS] [FILE]

Arguments:
  [FILE]  existing or to-be-created config file location; default XDG_CONFIG_HOME/miniwdl.cfg

Options:
      --show   just show effective configuration
      --force  overwrite existing .cfg file
  -h, --help   Print help
```

## `tui`

```txt
Watch a run (running or finished) in a terminal UI, and cancel it or its calls

Usage: ugc-wdl tui [OPTIONS] [RUN_DIR]

Arguments:
  [RUN_DIR]  run directory (default: the latest run, _LAST, in the current directory)

Options:
      --no-color  disable colors (also set by NO_COLOR)
  -h, --help      Print help
```

## `report`

```txt
Write a run's timeline and resource usage report (report.html, trace.tsv)

Usage: ugc-wdl report [OPTIONS] [RUN_DIR]

Arguments:
  [RUN_DIR]  run directory (default: the latest run, _LAST, in the current directory)

Options:
  -o, --output <FILE>  where to write the HTML report (default: RUN_DIR/report.html)
      --trace <FILE>   where to write the trace table (default: RUN_DIR/trace.tsv)
  -h, --help           Print help
```

## `cleanup`

```txt
Delete old run directories under DIR, keeping the newest successful runs (--keep), the run _LAST points to, runs still going, and the calls of other runs that the kept runs use (outputs the call cache took from them). With --keep-cached, also keep what the call cache's entries point at.

Usage: ugc-wdl cleanup [OPTIONS] [DIR]

Arguments:
  [DIR]
          directory of runs (default: the current directory)

Options:
      --keep <N>
          how many of the newest successful runs to keep
          
          [default: 1]

      --keep-cached
          also keep the files the call cache's entries use, so that they stay valid

      --cfg <FILE>
          configuration file, for the call cache's directory (in preference to MINIWDL_CFG or XDG_CONFIG_{HOME,DIRS}/miniwdl.cfg)

  -n, --dry-run
          only show what would be deleted

  -y, --yes
          delete without asking

  -h, --help
          Print help (see a summary with '-h')
```
