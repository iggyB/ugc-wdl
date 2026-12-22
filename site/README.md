# The ugc-wdl website

Built with [Zola](https://www.getzola.org) (0.19) and published to GitHub
Pages by `.github/workflows/site.yml` on pushes to `main`.

```sh
cd site
zola serve          # preview at http://127.0.0.1:1111, rebuilding on changes
zola build          # build into site/public, checking internal links
```

- `content/`: the pages, in Markdown. `docs/` pages are ordered by `weight`
  and grouped in the sidebar by `extra.group`.
- `templates/`: the landing page (`index.html`) and page layouts.
- `static/style.css`: all the styling, with light and dark colours.
- `data/bench.toml`: the benchmark results the charts are drawn from.

Generated for each release, so a change made to them by hand is lost:

- `content/docs/cli.md`, from `ugc-wdl COMMAND --help`.
- `static/tui/*.svg`, the TUI screenshots, and `static/report/`, the example
  run report and its picture: from a run of a demonstration workflow without
  containers, drawn with `ugc-wdl tui --snapshot` and `ugc-wdl report`.

The install instructions download `[extra] version` from `config.toml`; CI
checks that it's the version in `Cargo.toml`, so bump both together.
