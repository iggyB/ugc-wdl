//! Drawing the viewer: a header box, one pane, and a line of key hints, as stui
//! lays out its screens.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ugc_wdl_core::runtime::fs::LocalTime;
use ugc_wdl_lang::py;

use super::app::{App, Cursor, Modal, Pane, RowKind, Typing, duration, elide, rerun};
use super::logs;
use super::model::{Call, Counts, Group, Liveness, State};

/// The styles for each part of the screen: stui's palette, or with colors off,
/// only bold, dim and reverse.
#[derive(Clone, Copy)]
struct Theme {
    color: bool,
}

impl Theme {
    fn fg(&self, c: Color) -> Style {
        if self.color {
            Style::new().fg(c)
        } else {
            Style::new()
        }
    }

    fn border(&self) -> Style {
        self.fg(Color::Indexed(240))
    }

    fn label(&self) -> Style {
        self.fg(Color::Indexed(73))
    }

    fn highlight(&self) -> Style {
        if self.color {
            Style::new().fg(Color::Indexed(214))
        } else {
            Style::new().add_modifier(Modifier::BOLD)
        }
    }

    fn dim(&self) -> Style {
        if self.color {
            Style::new().fg(Color::Indexed(245))
        } else {
            Style::new().add_modifier(Modifier::DIM)
        }
    }

    fn bad(&self) -> Style {
        if self.color {
            Style::new().fg(Color::Red)
        } else {
            Style::new().add_modifier(Modifier::BOLD)
        }
    }

    fn good(&self) -> Style {
        self.fg(Color::Indexed(48))
    }

    fn selected(&self) -> Style {
        if self.color {
            Style::new().fg(Color::Black).bg(Color::Indexed(73))
        } else {
            Style::new().add_modifier(Modifier::REVERSED)
        }
    }

    fn state(&self, s: State) -> Style {
        if !self.color {
            return match s {
                State::Failed => Style::new().add_modifier(Modifier::BOLD),
                State::Waiting | State::Queued | State::Cancelled | State::Unknown => {
                    Style::new().add_modifier(Modifier::DIM)
                }
                _ => Style::new(),
            };
        }
        Style::new().fg(match s {
            State::Running => Color::White,
            State::Pending => Color::LightCyan,
            State::Waiting | State::Queued | State::Cancelled | State::Unknown => {
                Color::Indexed(245)
            }
            State::Done => Color::Indexed(48),
            State::Cached => Color::Indexed(29),
            State::Retrying => Color::Indexed(208),
            State::Failed => Color::Red,
        })
    }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let theme = Theme { color: app.color };
    let [header, main, hints] = Layout::vertical([
        Constraint::Length(7),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(f.area());
    draw_header(f, header, app, theme);
    match app.pane {
        Pane::Calls => draw_calls(f, main, app, theme),
        Pane::Logs => draw_logs(f, main, app, theme),
        Pane::Jobs => draw_jobs(f, main, app, theme),
        Pane::Runs => draw_runs(f, main, app, theme),
        Pane::Config => draw_config(f, main, app, theme),
    }
    app.grid_cols = grid_cols(main);
    match app.modal.clone() {
        Some(Modal::Details(id)) => draw_details(f, main, app, &id, theme),
        Some(Modal::Grid { group, cursor }) => draw_grid(f, main, app, &group, cursor, theme),
        Some(Modal::Help) => draw_help(f, main, theme),
        Some(Modal::Confirm { title, lines, .. }) => {
            draw_question(f, main, &title, &lines, None, theme)
        }
        Some(Modal::Typed {
            title,
            lines,
            input,
            ..
        }) => draw_question(f, main, &title, &lines, Some(&input), theme),
        None => {}
    }
    draw_hints(f, hints, app, theme);
}

// ---- the header ----

fn draw_header(f: &mut Frame, area: Rect, app: &App, theme: Theme) {
    let base = py::basename(&app.model.dir);
    let block = Block::bordered()
        .border_style(theme.border())
        .title(Line::from(format!(" ugc-wdl · {base} ")).centered());
    let inner = block.inner(area);
    f.render_widget(block, area);
    let right_w = 18u16;
    let left_w = ((inner.width.saturating_sub(right_w)) / 2).min(38);
    let [left, middle, right] = Layout::horizontal([
        Constraint::Length(left_w),
        Constraint::Min(10),
        Constraint::Length(right_w),
    ])
    .areas(inner);
    let m = &app.model;
    let lab = |s: &str| Span::styled(format!(" {s:<10}"), theme.label());

    // left: what the run is
    let workflow = m
        .info
        .as_ref()
        .map(|i| i.source.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.contains("://") {
                s.to_string()
            } else {
                py::basename(s).to_string()
            }
        })
        .unwrap_or_else(|| m.name.clone());
    let end = m.finished.as_ref().map_or(app.now, |f| f.time);
    let elapsed = m.start.map_or("-".to_string(), |s| duration(end - s));
    let (live, live_style) = liveness(app, theme);
    let filter = if app.search.is_empty() {
        app.filter.name().to_string()
    } else {
        format!("/{}", app.search)
    };
    let backend = if m.reduced {
        "(no event stream)".to_string()
    } else if m.backend.is_empty() {
        "-".to_string()
    } else {
        m.backend.clone()
    };
    let w = left.width.saturating_sub(12) as usize;
    let lines = vec![
        Line::from(vec![lab("Workflow"), Span::raw(elide(&workflow, w))]),
        Line::from(vec![lab("Backend"), Span::raw(elide(&backend, w))]),
        Line::from(vec![lab("Elapsed"), Span::raw(elapsed)]),
        Line::from(vec![
            lab("Runner"),
            Span::styled(elide(&live, w), live_style),
        ]),
        Line::from(vec![
            lab("Filter"),
            Span::raw(elide(&format!("{filter} · sort {}", app.sort.name()), w)),
        ]),
    ];
    f.render_widget(
        Paragraph::new(lines).block(
            Block::new()
                .borders(Borders::RIGHT)
                .border_style(theme.border()),
        ),
        left,
    );

    // middle: progress
    let n = m.counts();
    let total = n.total();
    let pct = (100 * n.over()).checked_div(total).unwrap_or(0);
    let tail = format!(" {}/{}  {pct:>3}%", n.over(), total);
    let width = (middle.width as usize).saturating_sub(3);
    let bar_w = width.saturating_sub(tail.chars().count() + 2).max(4);
    let mut bar = vec![Span::raw(" [")];
    bar.extend(bar_spans(&n, bar_w, theme));
    bar.push(Span::raw("]"));
    bar.push(Span::raw(tail));
    let words = count_words(&n);
    let (a, b) = split_words(&words, width, theme);
    let freshness = if m.reduced {
        "read from the run directory".to_string()
    } else {
        match m.latest {
            Some(t) => format!("events as of {} ({} ago)", clock(t), ago(app.now - t)),
            None => "no events yet".to_string(),
        }
    };
    let mut settings = Vec::new();
    if let Some(info) = &m.info
        && let Some(v) = info.option("scheduler", "fail_fast")
    {
        settings.push(format!(
            "fail_fast {}",
            if is_true(v) { "on" } else { "off" }
        ));
    }
    if m.concurrency > 0 {
        settings.push(format!("concurrency {}", m.concurrency));
    }
    let lines = vec![
        Line::from(bar),
        Line::from(indent(a)),
        Line::from(indent(b)),
        Line::from(format!(" {}", elide(&freshness, width))),
        Line::from(format!(" {}", elide(&settings.join(" · "), width))),
    ];
    f.render_widget(
        Paragraph::new(lines).block(
            Block::new()
                .borders(Borders::RIGHT)
                .border_style(theme.border()),
        ),
        middle,
    );

    // right: the panes
    let lines: Vec<Line> = Pane::ALL
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let text = format!(" ({}) {}", i + 1, p.title());
            if *p == app.pane {
                Line::styled(text, theme.highlight().add_modifier(Modifier::BOLD))
            } else {
                Line::raw(text)
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), right);
}

fn indent(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    let mut out = vec![Span::raw(" ")];
    out.extend(spans);
    out
}

/// What the header says about the runner.
fn liveness(app: &App, theme: Theme) -> (String, Style) {
    let m = &app.model;
    match m.liveness(app.now) {
        Liveness::Live { host } => {
            let mut text = format!("live · {host}");
            if let Some(pid) = app.detached {
                text.push_str(&format!(" · pid {pid}"));
            }
            (text, theme.good())
        }
        Liveness::Finished => match &m.finished {
            Some(f) if f.ok => ("done".into(), theme.good()),
            Some(f) => (
                format!("failed · {}", f.error.as_deref().unwrap_or("error")),
                theme.bad(),
            ),
            None => ("finished".into(), theme.good()),
        },
        Liveness::NotResponding { age, host, pid } => (
            format!(
                "not responding (last seen {} ago, {host} pid {pid})",
                ago(age)
            ),
            theme.highlight(),
        ),
        Liveness::Died { host, pid } => (
            format!("exited without finishing ({host} pid {pid})"),
            theme.bad(),
        ),
        Liveness::Unknown => ("unknown (no heartbeats)".into(), theme.dim()),
    }
}

/// `done 118  cached 21  running 34 ...`, the states with any calls.
fn count_words(n: &Counts) -> Vec<(String, State)> {
    [
        ("done", n.done, State::Done),
        ("cached", n.cached, State::Cached),
        ("running", n.running, State::Running),
        ("pending", n.pending, State::Pending),
        ("queued", n.queued, State::Queued),
        ("waiting", n.waiting, State::Waiting),
        ("failed", n.failed, State::Failed),
        ("cancelled", n.cancelled, State::Cancelled),
        ("unknown", n.unknown, State::Unknown),
    ]
    .into_iter()
    .filter(|(_, k, _)| *k > 0)
    .map(|(w, k, s)| (format!("{w} {k}"), s))
    .collect()
}

/// The words on two lines of at most `width` characters, each after its
/// state's mark: the legend of the bar above them.
fn split_words(
    words: &[(String, State)],
    width: usize,
    theme: Theme,
) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let (mut first, mut second) = (Vec::new(), Vec::new());
    let mut used = 0;
    for (text, s) in words {
        let text = format!("{} {text}", state_mark(*s));
        let len = text.chars().count() + 2;
        let line = if second.is_empty() && used + len <= width {
            used += len;
            &mut first
        } else {
            &mut second
        };
        if !line.is_empty() {
            line.push(Span::raw("  "));
        }
        line.push(Span::styled(text, theme.state(*s)));
    }
    (first, second)
}

/// A progress bar `width` cells wide, of the marks a scatter's grid has for
/// its shards (`state_mark`), coloured by state; every state with any calls
/// gets at least one cell, so a lone failure shows. What hasn't started is
/// dots.
fn bar_spans(n: &Counts, width: usize, theme: Theme) -> Vec<Span<'static>> {
    let parts = [
        (n.done, State::Done),
        (n.cached, State::Cached),
        (n.running, State::Running),
        (n.pending + n.queued, State::Pending),
        (n.failed, State::Failed),
        (n.cancelled, State::Cancelled),
    ];
    let total = n.total().max(1);
    // (rounded at each part's end, so the parts add up)
    let mut sum = 0;
    let mut end = 0;
    let mut cells: Vec<usize> = parts
        .iter()
        .map(|(k, _)| {
            sum += k;
            let to = (sum * width + total / 2) / total;
            // (a part given its one cell may already reach past the next
            // part's end)
            let cells = if *k == 0 {
                0
            } else {
                to.saturating_sub(end).max(1)
            };
            end = to.max(end + cells);
            cells
        })
        .collect();
    // (take back cells from the biggest part if the minimums overflow)
    while cells.iter().sum::<usize>() > width {
        let (i, _) = cells.iter().enumerate().max_by_key(|(_, c)| **c).unwrap();
        if cells[i] <= 1 {
            break;
        }
        cells[i] -= 1;
    }
    let mut out = Vec::new();
    let mut used = 0;
    for ((_, s), k) in parts.iter().zip(cells) {
        if k == 0 {
            continue;
        }
        let mark = state_mark(*s).to_string();
        out.push(Span::styled(mark.repeat(k), theme.state(*s)));
        used += k;
    }
    let rest = width.saturating_sub(used);
    if rest > 0 {
        let mark = state_mark(State::Waiting).to_string();
        out.push(Span::styled(mark.repeat(rest), theme.dim()));
    }
    out
}

// ---- tables ----

/// A column: its title and width (`None`: a share of what's left).
struct Col {
    title: &'static str,
    width: Option<usize>,
}

/// The widths of `cols` in `width` characters, one space apart; flexible
/// columns share what's left, the first taking `first_share` of it.
fn widths(cols: &[Col], width: usize, first_share: f64) -> Vec<usize> {
    let fixed: usize = cols.iter().filter_map(|c| c.width).sum::<usize>() + cols.len() - 1;
    let rest = width.saturating_sub(fixed);
    let flex = cols.iter().filter(|c| c.width.is_none()).count();
    let mut out = Vec::new();
    let mut given = 0;
    let mut seen = 0;
    for c in cols {
        match c.width {
            Some(w) => out.push(w),
            None => {
                seen += 1;
                let w = if seen == flex {
                    rest - given
                } else if seen == 1 {
                    ((rest as f64 * first_share) as usize).min(rest)
                } else {
                    rest.saturating_sub(given) / (flex - seen + 1)
                };
                given += w;
                out.push(w);
            }
        }
    }
    out
}

/// `text` cut or padded to `width` characters.
fn fit(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n > width {
        if width == 0 {
            return String::new();
        }
        let mut s: String = text.chars().take(width - 1).collect();
        s.push('…');
        s
    } else {
        format!("{text}{}", " ".repeat(width - n))
    }
}

type Cells = Vec<(String, Style)>;

/// Draw a table in `area`: a bordered block with a header row and the rows
/// from `cursor.top`, the selected one highlighted. The rows shown at a time.
/// A table to draw: flexible columns share what's left of the width, the
/// first taking `first_share` of it.
struct Table<'a> {
    title: String,
    cols: &'a [Col],
    first_share: f64,
    rows: &'a [Cells],
    /// What to say when there are no rows.
    empty: &'a str,
}

fn draw_table(f: &mut Frame, area: Rect, t: Table, cursor: &mut Cursor, theme: Theme) -> usize {
    let Table {
        title,
        cols,
        first_share,
        rows,
        empty,
    } = t;
    let title = Line::styled(title, theme.label().add_modifier(Modifier::BOLD));
    let block = Block::bordered()
        .border_style(theme.border())
        .title(fit_title(title, area.width).centered());
    let inner = block.inner(area);
    f.render_widget(block, area);
    let ws = widths(cols, inner.width.saturating_sub(1) as usize, first_share);
    let page = inner.height.saturating_sub(1) as usize;
    cursor.clamp(rows.len());
    cursor.scroll(page);
    let mut lines = Vec::new();
    let header: Vec<Span> = cols
        .iter()
        .zip(&ws)
        .map(|(c, w)| Span::styled(format!("{} ", fit(c.title, *w)), theme.label()))
        .collect();
    let mut head = vec![Span::raw(" ")];
    head.extend(header);
    lines.push(Line::from(head).style(Style::new().add_modifier(Modifier::BOLD)));
    if rows.is_empty() {
        lines.push(Line::styled(format!(" {empty}"), theme.dim()));
    }
    for (i, row) in rows.iter().enumerate().skip(cursor.top).take(page) {
        let sel = i == cursor.at;
        let mut spans = vec![Span::raw(" ")];
        for (j, (text, style)) in row.iter().enumerate() {
            // (a cell may span the columns after it, when the row has fewer)
            let w = if j + 1 == row.len() {
                ws[j..].iter().sum::<usize>() + ws.len() - j - 1
            } else {
                ws[j]
            };
            spans.push(Span::styled(fit(text, w), *style));
            spans.push(Span::raw(" "));
        }
        let mut line = Line::from(spans);
        if sel {
            line = Line::from(
                line.spans
                    .into_iter()
                    .map(|s| Span::styled(s.content, theme.selected()))
                    .collect::<Vec<_>>(),
            );
        }
        lines.push(line);
    }
    f.render_widget(Paragraph::new(lines), inner);
    page
}

/// A title shortened in the middle to fit a box `width` wide.
fn fit_title(title: Line<'_>, width: u16) -> Line<'static> {
    let text: String = title.spans.iter().map(|s| s.content.as_ref()).collect();
    let style = title.spans.first().map_or(title.style, |s| s.style);
    let max = (width as usize).saturating_sub(4);
    let mut text = elide(text.trim(), max.saturating_sub(2));
    text = format!(" {text} ");
    Line::styled(text, style)
}

/// A row's spans when it has styled parts within one cell (a scatter's bar).
fn spans_text(spans: &[Span]) -> String {
    spans.iter().map(|s| s.content.as_ref()).collect()
}

// ---- pane 1: calls ----

fn draw_calls(f: &mut Frame, area: Rect, app: &mut App, theme: Theme) {
    let rows = app.rows();
    let slurm = !app.model.jobs().is_empty();
    let mut cols = vec![
        Col {
            title: "Call",
            width: None,
        },
        Col {
            title: "State",
            width: Some(9),
        },
        Col {
            title: "Try",
            width: Some(3),
        },
    ];
    if slurm {
        cols.push(Col {
            title: "JobId",
            width: Some(9),
        });
        cols.push(Col {
            title: "Node",
            width: Some(8),
        });
    }
    cols.push(Col {
        title: "Elapsed",
        width: Some(11),
    });
    cols.push(Col {
        title: "Reason",
        width: None,
    });
    let now = app.now;
    let m = &app.model;
    let mut table: Vec<Cells> = Vec::new();
    let mut bars: Vec<Option<(usize, Vec<Span<'static>>)>> = Vec::new();
    for r in &rows {
        let pad = "  ".repeat(r.depth);
        let mark = if r.foldable {
            if r.open { "▾ " } else { "▸ " }
        } else {
            "  "
        };
        match &r.kind {
            RowKind::Call(i) => {
                let c = &m.calls[*i];
                let mut cells = vec![
                    (format!("{pad}{mark}{}", label(c)), Style::new()),
                    (c.state.name().to_string(), theme.state(c.state)),
                    (
                        if c.attempt > 0 {
                            c.attempt.to_string()
                        } else {
                            "-".into()
                        },
                        Style::new(),
                    ),
                ];
                if slurm {
                    cells.push((c.job.clone().unwrap_or_else(|| "-".into()), Style::new()));
                    cells.push((c.nodes.clone().unwrap_or_else(|| "-".into()), Style::new()));
                }
                let (elapsed, es) = call_elapsed(c, now, theme);
                cells.push((elapsed, es));
                let why = c.why();
                let reason = if why.is_empty() {
                    c.uri.clone().unwrap_or_default()
                } else {
                    why
                };
                let rs = if c.state == State::Failed {
                    theme.bad()
                } else {
                    theme.dim()
                };
                cells.push((reason, rs));
                table.push(cells);
                bars.push(None);
            }
            RowKind::Group(g) => {
                let n = group_counts(app, g);
                let name = format!("{pad}{mark}{} ×{}", g.name, g.members.len());
                let mut spans = vec![Span::raw("[")];
                spans.extend(bar_spans(&n, 14, theme));
                spans.push(Span::raw("]  "));
                let words: Vec<(String, State)> = [
                    (n.done, "done", State::Done),
                    (n.cached, "cached", State::Cached),
                    (n.running, "run", State::Running),
                    (n.pending, "pend", State::Pending),
                    (n.queued, "queued", State::Queued),
                    (n.failed, "fail", State::Failed),
                    (n.cancelled, "cancelled", State::Cancelled),
                ]
                .into_iter()
                .filter(|(k, _, _)| *k > 0)
                .map(|(k, w, s)| (format!("{k} {w}"), s))
                .collect();
                for (i, (w, s)) in words.into_iter().enumerate() {
                    if i > 0 {
                        spans.push(Span::raw("  "));
                    }
                    spans.push(Span::styled(w, theme.state(s)));
                }
                let text = spans_text(&spans);
                table.push(vec![(name, Style::new()), (text, Style::new())]);
                bars.push(Some((1, spans)));
            }
            RowKind::Waiting(p) => {
                let mut cells = vec![
                    (format!("{pad}  {}", p.name), theme.dim()),
                    ("WAITING".into(), theme.state(State::Waiting)),
                    ("-".into(), theme.dim()),
                ];
                if slurm {
                    cells.push(("-".into(), theme.dim()));
                    cells.push(("-".into(), theme.dim()));
                }
                cells.push(("-".into(), theme.dim()));
                let why = if p.conditional {
                    "in an if"
                } else if p.scatter {
                    "a scatter"
                } else {
                    ""
                };
                cells.push((why.into(), theme.dim()));
                table.push(cells);
                bars.push(None);
            }
        }
    }
    // (the top-level one is a row only when it's all there is: a task's run)
    let all = m
        .calls
        .iter()
        .filter(|c| c.id != "." || m.calls.len() == 1)
        .count();
    let shown = if app.tree_mode() {
        format!(" Calls ( {all} ) ")
    } else {
        format!(" Calls ( {}/{all} ) ", rows.len())
    };
    let empty = if app.tree_mode() {
        "no calls yet"
    } else {
        "no calls match (Esc shows all)"
    };
    let area_inner = Block::bordered().inner(area);
    let mut cursor = app.calls;
    let page = draw_table(
        f,
        area,
        Table {
            title: shown,
            cols: &cols,
            first_share: 0.55,
            rows: &table,
            empty,
        },
        &mut cursor,
        theme,
    );
    app.calls = cursor;
    app.page = page;
    // a scatter's bar in colour, over its plain text
    let ws = widths(&cols, area_inner.width.saturating_sub(1) as usize, 0.55);
    for (i, bar) in bars.iter().enumerate().skip(cursor.top).take(page) {
        let Some((_, spans)) = bar else { continue };
        if i == cursor.at {
            continue;
        }
        let x = area_inner.x + 1 + ws[0] as u16 + 1;
        let y = area_inner.y + 1 + (i - cursor.top) as u16;
        let w = area_inner.width.saturating_sub(x - area_inner.x);
        if w == 0 {
            continue;
        }
        f.render_widget(
            Paragraph::new(Line::from(spans.clone())),
            Rect::new(x, y, w, 1),
        );
    }
}

/// How a call is named in the table: its directory's name without `call-`.
pub fn label(c: &Call) -> String {
    if c.id == "." {
        return c.name.clone();
    }
    let mut parts = c.id.rsplit('/');
    let last = parts.next().unwrap_or(&c.id);
    if c.name == "download" && parts.next() == Some("download") {
        return format!("download {last}");
    }
    last.strip_prefix("call-").unwrap_or(last).to_string()
}

fn call_elapsed(c: &Call, now: f64, theme: Theme) -> (String, Style) {
    if let Some(e) = c.elapsed(now)
        && c.state != State::Pending
    {
        return (duration(e), Style::new());
    }
    match (c.state, c.pending_since) {
        (State::Pending, Some(t)) => (duration(now - t), theme.dim()),
        _ => ("-".into(), theme.dim()),
    }
}

fn group_counts(app: &App, g: &Group) -> Counts {
    let mut n = Counts::default();
    for &i in &g.members {
        n.add(app.model.calls[i].state);
    }
    n
}

// ---- the scatter grid ----

/// The columns before the first shard of a grid's row: the shard's number,
/// and the one every shard has before it.
const GRID_LABEL: usize = 7;

/// How many shards a row of a scatter's grid has: as many tens as fit the
/// window. A shard takes two columns, and a ten one more (between tens, or
/// after the last for the bracket of a cursor that is on it).
fn grid_cols(area: Rect) -> usize {
    let inner = details_rect(area).width.saturating_sub(2) as usize;
    (inner.saturating_sub(GRID_LABEL) / 21).max(1) * 10
}

/// The states in the order a grid's legend lists them.
const LEGEND: [State; 10] = [
    State::Done,
    State::Cached,
    State::Running,
    State::Retrying,
    State::Pending,
    State::Queued,
    State::Failed,
    State::Cancelled,
    State::Waiting,
    State::Unknown,
];

fn draw_grid(f: &mut Frame, area: Rect, app: &App, g: &Group, cursor: usize, theme: Theme) {
    let width = grid_cols(area);
    let n = group_counts(app, g);
    let words: Vec<String> = [
        (n.done, "done"),
        (n.cached, "cached"),
        (n.running, "run"),
        (n.pending + n.queued, "pend"),
        (n.failed, "fail"),
        (n.cancelled, "cancelled"),
    ]
    .into_iter()
    .filter(|(k, _)| *k > 0)
    .map(|(k, w)| format!("{k} {w}"))
    .collect();
    let title = format!(
        " {} ×{} ( {} ) ",
        g.name,
        g.members.len(),
        words.join(" · ")
    );
    let rows = g.members.len().div_ceil(width).max(1);
    // As wide as a call's details, and as high as its rows need: below them
    // an empty line, the legend and the shard the cursor is on.
    let most = details_rect(area);
    let rect = centered(area, most.width, (rows as u16 + 5).min(most.height));
    f.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_style(theme.border())
        .title(Line::styled(title, theme.label().add_modifier(Modifier::BOLD)).centered());
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    let visible = (inner.height as usize).saturating_sub(3).max(1);
    let at_row = cursor / width;
    let top = at_row.saturating_sub(visible - 1);
    let state_of = |i: usize| app.model.calls[i].state;
    let bracket = |c: char| Span::styled(c.to_string(), theme.highlight());
    let mut lines = Vec::new();
    for r in top..rows.min(top + visible) {
        let mut spans = vec![Span::styled(format!("{:>5} ", r * width), theme.dim())];
        // Each shard has the column before it; the cursor's brackets take
        // that one and the one after, which is the next shard's or, after a
        // ten, the one between tens.
        let mut close = false;
        for (k, &i) in g.members.iter().enumerate().skip(r * width).take(width) {
            let within = k - r * width;
            if within > 0 && within.is_multiple_of(10) {
                spans.push(if close { bracket(']') } else { Span::raw(" ") });
                close = false;
            }
            spans.push(match (k == cursor, close) {
                (true, _) => bracket('['),
                (false, true) => bracket(']'),
                (false, false) => Span::raw(" "),
            });
            close = k == cursor;
            let s = state_of(i);
            let mut style = theme.state(s);
            if k == cursor {
                style = style.add_modifier(Modifier::BOLD);
            }
            spans.push(Span::styled(state_mark(s).to_string(), style));
        }
        if close {
            spans.push(bracket(']'));
        }
        lines.push(Line::from(spans));
    }
    while lines.len() < visible + 1 {
        lines.push(Line::raw(""));
    }
    // The legend: the states this scatter's shards are in.
    let legend: Vec<Span> = LEGEND
        .into_iter()
        .filter(|s| g.members.iter().any(|&i| state_of(i) == *s))
        .flat_map(|s| {
            [
                Span::styled(format!("  {}", state_mark(s)), theme.state(s)),
                Span::raw(format!(" {} ", s.name().to_lowercase())),
            ]
        })
        .collect();
    lines.push(Line::from(legend));
    if let Some(&i) = g.members.get(cursor) {
        let c = &app.model.calls[i];
        let mut info = format!("  shard {}: {}", shard_of(c), c.state.name());
        let why = c.why();
        if !why.is_empty() {
            info.push_str(&format!(" {why}"));
        }
        if c.attempt > 1 {
            info.push_str(&format!(", try {}", c.attempt));
        }
        if let Some(job) = &c.job {
            info.push_str(&format!(" · job {job}"));
        }
        if let Some(node) = &c.nodes {
            info.push_str(&format!(" · node {node}"));
        }
        if let Some(e) = c.elapsed(app.now) {
            info.push_str(&format!(" · {}", duration(e)));
        }
        lines.push(Line::styled(
            elide(&info, inner.width as usize),
            theme.highlight(),
        ));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// The mark of a state, in a scatter's grid and in the progress bars. Its
/// shape says the state, with or without colors: full once it has succeeded,
/// half while it runs, empty while it waits, a cross where it failed.
fn state_mark(s: State) -> char {
    match s {
        State::Done | State::Cached => '●',
        State::Running | State::Retrying => '◐',
        State::Pending | State::Queued => '○',
        State::Failed => '×',
        State::Cancelled => '◌',
        State::Waiting | State::Unknown => '·',
    }
}

/// A scatter call's indices: `17` for `call-x-17`, `0-12` for `call-x-0-12`.
fn shard_of(c: &Call) -> String {
    let last = c.id.rsplit('/').next().unwrap_or(&c.id);
    let rest = last.strip_prefix("call-").unwrap_or(last);
    match rest.split_once('-') {
        Some((_, idx)) => idx.to_string(),
        None => rest.to_string(),
    }
}

// ---- call details ----

/// Where a call's details are drawn: four fifths of the pane each way, the
/// same for every call, or all of a pane that is narrow or low.
fn details_rect(area: Rect) -> Rect {
    let part = |all: u16, enough: u16| {
        if all < enough {
            all
        } else {
            (u32::from(all) * 4 / 5) as u16
        }
    };
    centered(area, part(area.width, 100), part(area.height, 30))
}

/// The fewest lines of a task's stderr that its details keep room for, by
/// cutting the command that reruns it short.
const STDERR_AT_LEAST: usize = 3;

fn draw_details(f: &mut Frame, area: Rect, app: &App, id: &str, theme: Theme) {
    let Some(c) = app.model.call(id) else {
        return;
    };
    let rect = details_rect(area);
    let tw = rect.width.saturating_sub(2) as usize;
    let vw = tw.saturating_sub(12);
    let lab = |s: &str| Span::styled(format!(" {s:<11}"), theme.label());
    let mut lines: Vec<Line> = Vec::new();
    // A fact under its label, on as many lines as it takes.
    let fact = |lines: &mut Vec<Line>, name: &str, text: &str| {
        for (i, l) in wrap(text, vw, usize::MAX).into_iter().enumerate() {
            lines.push(Line::from(vec![
                lab(if i == 0 { name } else { "" }),
                Span::raw(l),
            ]));
        }
    };

    let mut state = vec![Span::styled(
        c.state.name().to_string(),
        theme.state(c.state),
    )];
    if let Some(end) = &c.job_end {
        if !end.state.is_empty() && end.state != "COMPLETED" {
            state.push(Span::raw(format!(" · {} (sacct)", end.state)));
        }
        if !matches!(end.exit_code.as_str(), "" | "0:0") {
            state.push(Span::raw(format!(" · exit {}", end.exit_code)));
        }
    }
    if let Some(e) = &c.error {
        state.push(Span::styled(format!(" · {e}"), theme.bad()));
    }
    let mut first = vec![lab("State")];
    first.extend(state);
    lines.push(Line::from(first));
    if let Some(msg) = &c.message {
        for l in wrap(msg, vw, usize::MAX) {
            lines.push(Line::from(vec![lab(""), Span::raw(l)]));
        }
    }
    let what = if c.name == "download" && c.uri.is_some() {
        format!("download of {}", c.uri.as_deref().unwrap_or(""))
    } else if c.subworkflow {
        format!("workflow {}", c.callee)
    } else if c.callee.is_empty() {
        "task".to_string()
    } else {
        format!("task {}", c.callee)
    };
    fact(&mut lines, "Call", &what);
    if let Some(job) = &c.job {
        let mut parts = vec![format!("job {job}")];
        if let Some(cl) = &c.cluster {
            parts.push(format!("cluster {cl}"));
        }
        if let Some(n) = &c.nodes {
            parts.push(format!("node {n}"));
        }
        if let Some(s) = &c.slurm_state
            && c.state == State::Pending
        {
            parts.push(s.clone());
        }
        if let Some(r) = &c.reason
            && c.state == State::Pending
            && !r.is_empty()
        {
            parts.push(format!("reason {r}"));
        }
        if let Some(p) = c.pending_since {
            let until = c.started.filter(|s| *s >= p).unwrap_or(app.now);
            parts.push(format!("queued {}", duration(until - p)));
        }
        if let Some(end) = &c.job_end
            && !end.reason.is_empty()
            && end.reason != "None"
        {
            parts.push(end.reason.clone());
        }
        fact(&mut lines, "Slurm", &parts.join(" · "));
    }
    let mut times = Vec::new();
    if let Some(s) = c.started {
        times.push(format!("started {}", clock(s)));
    }
    if let Some(e) = c.elapsed(app.now) {
        times.push(format!("elapsed {}", duration(e)));
    }
    if c.attempt > 1 {
        times.push(format!("try {}", c.attempt));
    }
    if !times.is_empty() {
        fact(&mut lines, "Time", &times.join(" · "));
    }
    if let Some(u) = &c.usage {
        let mut parts = Vec::new();
        if let Some(cpu) = u.cpu_seconds {
            let mut s = format!("CPU {}", crate::report::duration(cpu));
            if let Some(w) = u.wall_seconds.filter(|w| *w > 0.0) {
                s.push_str(&format!(" ({:.0}%)", 100.0 * cpu / w));
            }
            parts.push(s);
        }
        if let Some(m) = u.peak_memory_bytes {
            let mut s = format!("peak memory {}", crate::report::bytes(m));
            if let Some(r) = u.memory_requested.filter(|r| *r > 0) {
                s.push_str(&format!(" of {} asked", crate::report::bytes(r)));
            }
            parts.push(s);
        }
        if !parts.is_empty() {
            fact(&mut lines, "Used", &parts.join(" · "));
        }
    }
    let dir = logs::path_of(&app.model.dir, Some(id), "");
    fact(&mut lines, "Dir", dir.trim_end_matches('/'));

    if c.subworkflow {
        let mut n = Counts::default();
        for d in &app.model.calls {
            if !d.subworkflow && d.id.starts_with(&format!("{id}/")) {
                n.add(d.state);
            }
        }
        let words: Vec<String> = count_words(&n).into_iter().map(|(w, _)| w).collect();
        lines.push(Line::from(vec![
            lab("Calls"),
            Span::raw(if words.is_empty() {
                "none yet".to_string()
            } else {
                words.join(" · ")
            }),
        ]));
    } else {
        // What is left of the window's height, for the command that reruns
        // the task and then, to the bottom, the end of its stderr.
        let mut room = (rect.height as usize).saturating_sub(2 + lines.len());
        if let (Some(cmd), false) = (rerun(&app.model.dir, c), c.name == "download") {
            // (each of the two has a line for its heading)
            let most = room.saturating_sub(2 + STDERR_AT_LEAST).max(1);
            let cmd = wrap(&cmd, tw.saturating_sub(1), most);
            lines.push(rule("rerun just this task (r copies it)", tw, theme));
            room = room.saturating_sub(1 + cmd.len());
            for l in cmd {
                lines.push(Line::raw(format!(" {l}")));
            }
        }
        let (stderr, of_try) =
            logs::attempt_path(&app.model.dir, Some(id), c.attempt, "stderr.txt");
        // (drawn again for every frame, so only the file's end is read)
        let tail = match room.saturating_sub(1) {
            0 => Vec::new(),
            most => logs::last_lines(&stderr, most),
        };
        if !tail.is_empty() {
            let of = match of_try {
                1 => String::new(),
                n => format!(" of try {n}"),
            };
            lines.push(rule(
                &format!("stderr{of}, last {} lines", tail.len()),
                tw,
                theme,
            ));
            for l in &tail {
                lines.push(Line::raw(format!(" {}", fit(l, tw.saturating_sub(1)))));
            }
        }
    }
    f.render_widget(Clear, rect);
    let mut title = format!(" {} ", label(c));
    if c.attempt > 1 {
        title = format!(" {} · try {} ", label(c), c.attempt);
    }
    let block = Block::bordered()
        .border_style(theme.border())
        .title(Line::styled(title, theme.label().add_modifier(Modifier::BOLD)).centered());
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

/// `text` in lines of at most `width` characters; the last of `max` lines
/// elided. A line is broken at a space if there is one in its second half,
/// or else after a `/` there (a path longer than a line, as in a command),
/// and only then in the middle of a word.
fn wrap(text: &str, width: usize, max: usize) -> Vec<String> {
    let width = width.max(8);
    let mut out = Vec::new();
    let mut rest: Vec<char> = text.chars().collect();
    while !rest.is_empty() {
        if out.len() + 1 == max && rest.len() > width {
            out.push(elide(&rest.iter().collect::<String>(), width));
            break;
        }
        if rest.len() <= width {
            out.push(rest.iter().collect());
            break;
        }
        let last = |of: char, within: &[char]| {
            let at = within.iter().rposition(|c| *c == of);
            at.filter(|&i| i > width / 2)
        };
        let cut = last(' ', &rest[..=width])
            .or_else(|| last('/', &rest[..width]).map(|i| i + 1))
            .unwrap_or(width);
        out.push(
            rest[..cut]
                .iter()
                .collect::<String>()
                .trim_end()
                .to_string(),
        );
        rest = rest[cut..].to_vec();
        while rest.first() == Some(&' ') {
            rest.remove(0);
        }
    }
    out
}

fn rule(text: &str, width: usize, theme: Theme) -> Line<'static> {
    let head = format!(" ── {text} ");
    let n = head.chars().count();
    Line::styled(
        format!("{head}{}", "─".repeat(width.saturating_sub(n + 1))),
        theme.dim(),
    )
}

// ---- pane 2: logs ----

fn draw_logs(f: &mut Frame, area: Rect, app: &mut App, theme: Theme) {
    let files = app.log_files();
    let tab = app.logs.tab.min(files.len() - 1);
    let who = match &app.logs.call {
        Some(id) => app.model.call(id).map(label).unwrap_or_else(|| id.clone()),
        None => format!("the run {}", app.model.name),
    };
    let file = &app.logs.file;
    let rel = file
        .path
        .strip_prefix(&format!("{}/", app.model.dir))
        .unwrap_or(&file.path)
        .to_string();
    let mut title = format!(" Logs · {who} · {rel}");
    if file.exists {
        title.push_str(&format!(" · {}", size(file.size)));
        if let Some(t) = file.mtime {
            title.push_str(&format!(" · modified {}", clock(t)));
        }
    }
    if app.logs.follow {
        title.push_str(" · following");
    }
    let block = Block::bordered().border_style(theme.border()).title(
        fit_title(
            Line::styled(title, theme.label().add_modifier(Modifier::BOLD)),
            area.width,
        )
        .centered(),
    );
    let inner = block.inner(area);
    f.render_widget(block, area);
    // the tabs
    let mut spans = vec![Span::raw(" ")];
    for (i, name) in files.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" │ ", theme.border()));
        }
        if i == tab {
            spans.push(Span::styled(
                name.to_string(),
                theme
                    .highlight()
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            ));
        } else {
            spans.push(Span::raw(name.to_string()));
        }
    }
    let height = inner.height.saturating_sub(1) as usize;
    app.page = height;
    let top = app.log_top(height);
    let file = &app.logs.file;
    let mut lines = vec![Line::from(spans)];
    let width = (inner.width as usize).saturating_sub(1);
    if !file.exists {
        lines.push(Line::styled(
            format!(" ({} doesn't exist yet)", files[tab]),
            theme.dim(),
        ));
    } else if file.lines.is_empty() {
        lines.push(Line::styled(
            format!(" ({} is empty)", files[tab]),
            theme.dim(),
        ));
    }
    let needle = app.logs.search.to_lowercase();
    for (i, l) in file.lines.iter().enumerate().skip(top).take(height) {
        let text: String = l.chars().take(width).collect();
        if i == top && file.partial && top == 0 {
            lines.push(Line::styled(
                " … (the start of the file isn't shown)",
                theme.dim(),
            ));
            continue;
        }
        let mut line = highlight_matches(&text, &needle, theme);
        line.spans.insert(0, Span::raw(" "));
        lines.push(line);
    }
    f.render_widget(Paragraph::new(lines), inner);
}

fn highlight_matches(text: &str, needle: &str, theme: Theme) -> Line<'static> {
    let lower = text.to_lowercase();
    if needle.is_empty() || !lower.contains(needle) {
        return Line::raw(text.to_string());
    }
    let hit = if theme.color {
        Style::new().fg(Color::Black).bg(Color::Indexed(214))
    } else {
        Style::new().add_modifier(Modifier::REVERSED)
    };
    if lower.len() != text.len() {
        // (lowercasing moved the characters: mark the whole line)
        return Line::styled(text.to_string(), hit);
    }
    let mut spans = Vec::new();
    let mut at = 0;
    while let Some(i) = lower[at..].find(needle) {
        let start = at + i;
        let end = start + needle.len();
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            return Line::styled(text.to_string(), hit);
        }
        spans.push(Span::raw(text[at..start].to_string()));
        spans.push(Span::styled(text[start..end].to_string(), hit));
        at = end;
    }
    spans.push(Span::raw(text[at..].to_string()));
    Line::from(spans)
}

fn size(bytes: u64) -> String {
    let b = bytes as f64;
    if b < 1024.0 {
        format!("{bytes} B")
    } else if b < 1024.0 * 1024.0 {
        format!("{:.1} KB", b / 1024.0)
    } else if b < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} MB", b / 1024.0 / 1024.0)
    } else {
        format!("{:.1} GB", b / 1024.0 / 1024.0 / 1024.0)
    }
}

// ---- pane 3: Slurm jobs ----

fn draw_jobs(f: &mut Frame, area: Rect, app: &mut App, theme: Theme) {
    let jobs = app.model.jobs();
    let cols = [
        Col {
            title: "JobId",
            width: Some(10),
        },
        Col {
            title: "Call",
            width: None,
        },
        Col {
            title: "State",
            width: Some(9),
        },
        Col {
            title: "Reason",
            width: None,
        },
        Col {
            title: "Queued for",
            width: Some(11),
        },
        Col {
            title: "Node",
            width: Some(10),
        },
        Col {
            title: "Elapsed",
            width: Some(11),
        },
    ];
    let now = app.now;
    let rows: Vec<Cells> = jobs
        .iter()
        .map(|&i| {
            let c = &app.model.calls[i];
            let queued = c.pending_since.map(|p| {
                let until = c.started.filter(|s| *s >= p).unwrap_or(if c.state.ended() {
                    c.ended.unwrap_or(now)
                } else {
                    now
                });
                duration(until - p)
            });
            let reason = c.why();
            vec![
                (c.job.clone().unwrap_or_default(), Style::new()),
                (call_path(c), Style::new()),
                (c.state.name().to_string(), theme.state(c.state)),
                (
                    reason,
                    if c.state == State::Failed {
                        theme.bad()
                    } else {
                        theme.dim()
                    },
                ),
                (queued.unwrap_or_else(|| "-".into()), theme.dim()),
                (c.nodes.clone().unwrap_or_else(|| "-".into()), Style::new()),
                (
                    c.elapsed(now)
                        .filter(|_| c.state != State::Pending)
                        .map_or("-".into(), duration),
                    Style::new(),
                ),
            ]
        })
        .collect();
    let active = jobs
        .iter()
        .filter(|&&i| app.model.calls[i].state.active())
        .count();
    let title = format!(" Slurm jobs ( {active} live / {} ) ", jobs.len());
    let empty = if app.model.backend.starts_with("slurm") {
        "no jobs submitted yet".to_string()
    } else if app.model.backend.is_empty() {
        "no Slurm jobs".to_string()
    } else {
        format!("no Slurm jobs: this run's backend is {}", app.model.backend)
    };
    let mut cursor = app.jobs;
    app.page = draw_table(
        f,
        area,
        Table {
            title,
            cols: &cols,
            first_share: 0.6,
            rows: &rows,
            empty: &empty,
        },
        &mut cursor,
        theme,
    );
    app.jobs = cursor;
}

/// A call's directory without the `call-` prefixes.
fn call_path(c: &Call) -> String {
    c.id.split('/')
        .map(|p| p.strip_prefix("call-").unwrap_or(p))
        .collect::<Vec<_>>()
        .join("/")
}

// ---- pane 4: runs ----

fn draw_runs(f: &mut Frame, area: Rect, app: &mut App, theme: Theme) {
    let cols = [
        Col {
            title: "",
            width: Some(5),
        },
        Col {
            title: "Run",
            width: None,
        },
        Col {
            title: "Started",
            width: Some(16),
        },
        Col {
            title: "Duration",
            width: Some(11),
        },
        Col {
            title: "State",
            width: Some(24),
        },
        Col {
            title: "Calls",
            width: Some(6),
        },
        Col {
            title: "Failed",
            width: Some(6),
        },
    ];
    let current = py::abspath(&app.model.dir);
    let rows: Vec<Cells> = app
        .run_list
        .iter()
        .map(|r| {
            let mark = if r.last { "_LAST" } else { "" };
            let name_style = if py::abspath(&r.dir) == current {
                theme.highlight().add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            let dur = match (r.started, r.ended) {
                (Some(s), Some(e)) => duration(e - s),
                (Some(s), None) if r.state == "running" => duration(app.now - s),
                _ => "-".into(),
            };
            let state_style = if r.state == "done" {
                theme.good()
            } else if r.state.starts_with("failed") {
                theme.bad()
            } else if r.state == "running" {
                theme.state(State::Running)
            } else {
                theme.dim()
            };
            vec![
                (mark.to_string(), theme.dim()),
                (r.base.clone(), name_style),
                (r.started.map_or("-".into(), date_time), Style::new()),
                (dur, Style::new()),
                (r.state.clone(), state_style),
                (r.calls.to_string(), Style::new()),
                (
                    r.failed.to_string(),
                    if r.failed > 0 {
                        theme.bad()
                    } else {
                        Style::new()
                    },
                ),
            ]
        })
        .collect();
    let title = format!(" Runs ( {} ) in {} ", rows.len(), app.root());
    let mut cursor = app.runs;
    app.page = draw_table(
        f,
        area,
        Table {
            title,
            cols: &cols,
            first_share: 1.0,
            rows: &rows,
            empty: "no runs here",
        },
        &mut cursor,
        theme,
    );
    app.runs = cursor;
}

// ---- pane 5: config ----

fn draw_config(f: &mut Frame, area: Rect, app: &mut App, theme: Theme) {
    let cols = [
        Col {
            title: "Section",
            width: Some(16),
        },
        Col {
            title: "Key",
            width: Some(24),
        },
        Col {
            title: "Value",
            width: None,
        },
        Col {
            title: "Source",
            width: None,
        },
    ];
    let shown = app.config_rows();
    let rows: Vec<Cells> = match &app.model.info {
        Some(info) => shown
            .iter()
            .map(|&i| {
                let o = &info.config[i];
                let mut value = o.value.clone();
                if let Some(was) = &o.replaced {
                    value.push_str(&format!("  (was {was})"));
                }
                let src_style = if o.source == "default" {
                    theme.dim()
                } else {
                    theme.highlight()
                };
                vec![
                    (o.section.clone(), theme.label()),
                    (o.key.clone(), Style::new()),
                    (value, Style::new()),
                    (o.source.clone(), src_style),
                ]
            })
            .collect(),
        None => Vec::new(),
    };
    let total = app.model.info.as_ref().map_or(0, |i| i.config.len());
    let mut title = format!(" Config ( {}/{total} ) ", rows.len());
    if let Some(cfg) = app.model.info.as_ref().and_then(|i| i.cfg_file.as_deref()) {
        title.push_str(&format!("· {cfg} "));
    }
    if !app.config_filter.is_empty() {
        title.push_str(&format!("· /{} ", app.config_filter));
    }
    let empty = if app.model.info.is_none() {
        "this run has no .ugc/run.json (it was started by miniwdl or an older ugc-wdl)"
    } else {
        "no options match (Esc clears the filter)"
    };
    let mut cursor = app.config;
    app.page = draw_table(
        f,
        area,
        Table {
            title,
            cols: &cols,
            first_share: 0.4,
            rows: &rows,
            empty,
        },
        &mut cursor,
        theme,
    );
    app.config = cursor;
}

// ---- modals ----

const HELP: &[(&str, &str)] = &[
    ("1-5", "switch panes: Calls, Logs, Slurm jobs, Runs, Config"),
    ("j k ↑ ↓", "move; PgUp PgDn ^F ^B page; Home End G"),
    ("Enter", "a call's details, or fold a scatter"),
    ("Space", "fold or unfold a scatter or subworkflow"),
    ("g", "a scatter's calls as a grid"),
    ("l", "the selected call's logs"),
    ("/", "search the calls (or the log, or the config)"),
    ("f  s", "only failed calls; step through the states shown"),
    ("o", "sort: workflow order, state, elapsed, name"),
    (
        "y",
        "copy the call's directory (to the terminal's clipboard)",
    ),
    ("r", "in a call's details, copy the command that reruns it"),
    (
        "Ctrl+D",
        "cancel the selected call, scatter or job (asks first)",
    ),
    ("X", "cancel the whole run (asks you to type yes)"),
    ("", ""),
    (
        "Logs",
        "Tab next file · F follow · n N next match · [ ] other call",
    ),
    ("", "w the run's own logs · Esc back"),
    ("", ""),
    ("q", "quit the viewer (a run in the background carries on)"),
];

fn draw_help(f: &mut Frame, area: Rect, theme: Theme) {
    let w = area.width.saturating_sub(4).min(76);
    let h = (HELP.len() as u16 + 2).min(area.height);
    let rect = centered(area, w, h);
    f.render_widget(Clear, rect);
    let lines: Vec<Line> = HELP
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!(" {k:<9} "), theme.highlight()),
                Span::raw(d.to_string()),
            ])
        })
        .collect();
    let block = Block::bordered()
        .border_style(theme.border())
        .title(Line::styled(" Keys ", theme.label().add_modifier(Modifier::BOLD)).centered());
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

fn draw_question(
    f: &mut Frame,
    area: Rect,
    title: &str,
    text: &[String],
    input: Option<&str>,
    theme: Theme,
) {
    let longest = text.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    let w = (longest as u16 + 4)
        .max(title.chars().count() as u16 + 6)
        .max(40)
        .min(area.width.saturating_sub(2));
    let mut lines: Vec<Line> = vec![Line::raw("")];
    for l in text {
        lines.push(Line::raw(format!(" {l}")));
    }
    lines.push(Line::raw(""));
    match input {
        Some(s) => lines.push(Line::from(vec![
            Span::styled(" > ", theme.highlight()),
            Span::raw(s.to_string()),
            Span::styled("▏", theme.highlight()),
        ])),
        None => lines.push(Line::styled(" y yes · n no", theme.highlight())),
    }
    let h = (lines.len() as u16 + 2).min(area.height);
    let rect = centered(area, w, h);
    f.render_widget(Clear, rect);
    let block = Block::bordered().border_style(theme.highlight()).title(
        Line::styled(
            format!(" {title} "),
            theme.highlight().add_modifier(Modifier::BOLD),
        )
        .centered(),
    );
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

// ---- the bottom line ----

fn draw_hints(f: &mut Frame, area: Rect, app: &App, theme: Theme) {
    let width = area.width as usize;
    let line = if let Some(t) = &app.typing {
        let (what, text) = match t {
            Typing::Search(s) => ("search calls", s),
            Typing::LogSearch(s) => ("search the log", s),
            Typing::ConfigFilter(s) => ("filter options", s),
        };
        Line::from(vec![
            Span::styled(format!(" {what}: /"), theme.highlight()),
            Span::raw(text.clone()),
            Span::styled("▏", theme.highlight()),
            Span::styled("  (Enter done, Esc cancel)", theme.dim()),
        ])
    } else if let Some((text, _)) = &app.flash {
        Line::styled(
            format!(" {}", elide(text, width.saturating_sub(1))),
            theme.highlight(),
        )
    } else {
        let keys = hints(app);
        let mut spans = Vec::new();
        let mut used = 0;
        for (k, d) in keys {
            let n = k.chars().count() + d.chars().count() + 3;
            if used + n > width {
                break;
            }
            used += n;
            spans.push(Span::styled(format!(" {k}"), theme.highlight()));
            spans.push(Span::styled(format!(" {d} "), theme.dim()));
        }
        Line::from(spans)
    };
    f.render_widget(Paragraph::new(line), area);
}

fn hints(app: &App) -> Vec<(&'static str, &'static str)> {
    let quit = if app.detached.is_some() && app.model.finished.is_none() {
        ("q", "leave (the run carries on)")
    } else {
        ("q", "quit")
    };
    let mut keys = match &app.modal {
        Some(Modal::Details(_)) => vec![
            ("l", "logs"),
            ("c", "command script"),
            ("i", "inputs"),
            ("y", "copy dir"),
            ("r", "copy rerun"),
            ("^D", "cancel"),
            ("esc", "close"),
        ],
        Some(Modal::Grid { .. }) => vec![
            ("←↑↓→", "move"),
            ("⏎", "details"),
            ("^D", "cancel"),
            ("esc", "close"),
        ],
        Some(Modal::Help) => vec![("any key", "close")],
        Some(Modal::Confirm { .. }) => vec![("y", "yes"), ("n", "no")],
        Some(Modal::Typed { .. }) => vec![("yes ⏎", "confirm"), ("esc", "back")],
        None => match app.pane {
            Pane::Calls => vec![
                ("⏎", "details"),
                ("l", "logs"),
                ("/", "search"),
                ("f", "failed"),
                ("space", "fold"),
                ("g", "grid"),
                ("^D", "cancel"),
                ("X", "cancel run"),
                ("o", "sort"),
                ("?", "help"),
            ],
            Pane::Logs => vec![
                ("tab", "file"),
                ("F", "follow"),
                ("/", "search"),
                ("n/N", "next"),
                ("[ ]", "call"),
                ("w", "run's logs"),
                ("^D", "cancel"),
                ("esc", "back"),
            ],
            Pane::Jobs => vec![
                ("⏎", "details"),
                ("l", "logs"),
                ("^D", "cancel"),
                ("y", "copy dir"),
                ("?", "help"),
            ],
            Pane::Runs => vec![("⏎", "open"), ("?", "help")],
            Pane::Config => vec![("/", "filter"), ("esc", "clear"), ("?", "help")],
        },
    };
    if app.model.finished.is_some() || app.model.reduced {
        keys.retain(|k| k.0 != "^D" && k.0 != "X");
    }
    if app.modal.is_none() {
        keys.insert(0, quit);
        if let Some(i) = keys.iter().position(|k| k.0 == "?") {
            let help = keys.remove(i);
            keys.insert(1, help);
        }
    }
    keys
}

// ---- times ----

fn local(t: f64) -> LocalTime {
    LocalTime::at(ugc_wdl_core::runtime::fs::time_at(t))
}

/// `HH:MM:SS` in local time.
fn clock(t: f64) -> String {
    let l = local(t);
    format!("{:02}:{:02}:{:02}", l.hour, l.minute, l.second)
}

/// `YYYY-MM-DD HH:MM` in local time.
fn date_time(t: f64) -> String {
    let l = local(t);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        l.year, l.month, l.day, l.hour, l.minute
    )
}

/// `4s`, `3m`, `2h`, `5d`.
fn ago(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86400 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86400)
    }
}

fn is_true(v: &str) -> bool {
    matches!(
        v.to_lowercase().as_str(),
        "t" | "y" | "1" | "true" | "yes" | "on"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::Modal;
    use crate::tui::model::tests::{GERMLINE, model_of};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn screen(app: &mut App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, app)).unwrap();
        crate::tui::screen_text(t.backend())
    }

    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn germline() -> App {
        let mut model = model_of(GERMLINE);
        // (so its pid isn't checked)
        model.host = "login02".into();
        App::new(model, false, 125.0)
    }

    fn line_with<'a>(text: &'a str, needle: &str) -> &'a str {
        text.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle:?} in\n{text}"))
    }

    /// Lines break at spaces, then after a `/`, before they break a word.
    #[test]
    fn wrapping() {
        let all = usize::MAX;
        assert_eq!(
            wrap("task command failed with exit status 137", 20, all),
            ["task command failed", "with exit status 137"]
        );
        // A command with paths longer than a line: no file name is cut.
        let cmd = "ugc-wdl run /w/germline.wdl --task sorted -i \
                   /runs/20261119_124605_germline_wgs/call-sorted-0/inputs.json";
        let lines = wrap(cmd, 41, all);
        assert_eq!(
            lines,
            [
                "ugc-wdl run /w/germline.wdl --task sorted",
                "-i /runs/20261119_124605_germline_wgs/",
                "call-sorted-0/inputs.json"
            ]
        );
        assert!(lines.iter().all(|l| l.chars().count() <= 41));
        // Neither a space nor a `/` in the second half: the word is cut.
        assert_eq!(
            wrap("/a/bcdefghijklmnopqrstuvwxyz", 12, all),
            ["/a/bcdefghij", "klmnopqrstuv", "wxyz"]
        );
        // The last line allowed is elided (in its middle).
        assert_eq!(
            wrap("one two three four five", 9, 2),
            ["one two", "thre…five"]
        );
    }

    /// The bar is as wide as asked whatever the counts, with a cell for every
    /// state that has calls (where there's room for them all).
    #[test]
    fn bars_of_any_counts() {
        let theme = Theme { color: false };
        let text = |n: &Counts, width: usize| -> String {
            bar_spans(n, width, theme)
                .iter()
                .map(|s| s.content.to_string())
                .collect()
        };
        // one done and two running of a hundred: the two small parts get a
        // cell each, which the big one gives up
        let n = Counts {
            done: 1,
            running: 2,
            queued: 97,
            ..Counts::default()
        };
        assert_eq!(text(&n, 14), "●◐○○○○○○○○○○○○");
        for width in [1, 6, 14, 40] {
            for done in [0, 1, 3, 250] {
                for running in [0, 1, 8] {
                    for queued in [0, 1, 97, 290] {
                        for failed in [0, 1, 2] {
                            for cancelled in [0, 1] {
                                let n = Counts {
                                    done,
                                    running,
                                    queued,
                                    failed,
                                    cancelled,
                                    ..Counts::default()
                                };
                                let bar = text(&n, width);
                                let parts = [done, running, queued, failed, cancelled];
                                let states = parts.iter().filter(|k| **k > 0).count();
                                assert_eq!(bar.chars().count(), width.max(states), "{n:?}: {bar}");
                                for (k, ch) in parts.iter().zip(['●', '◐', '○', '×', '◌'])
                                {
                                    assert_eq!(*k > 0, bar.contains(ch), "{n:?}: {bar}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn the_calls_pane() {
        let mut app = germline();
        let s = screen(&mut app, 110, 20);
        assert!(s.contains("ugc-wdl · 20260930_142311_germline"), "{s}");
        assert!(line_with(&s, "Workflow").contains("germline"));
        assert!(line_with(&s, "Backend").contains("slurm_singularity"));
        assert!(line_with(&s, "Runner").contains("live · login02"));
        assert!(line_with(&s, "] 2/5").contains(" 40%"));
        // (the counts are the bar's legend)
        let counts = line_with(&s, "(2) Logs");
        assert!(
            counts.contains("● done 1  ◐ running 1  ○ pending 1  · waiting 1"),
            "{s}"
        );
        assert!(
            line_with(&s, "(3) Slurm jobs").contains("× failed 1"),
            "{s}"
        );
        let pre = line_with(&s, "Preprocess");
        for cell in ["DONE", " 1 ", "812201", "cn021", "00:00:07"] {
            assert!(pre.contains(cell), "{cell} not in {pre}");
        }
        let scatter = line_with(&s, "HaplotypeCaller ×3");
        assert!(scatter.contains("▸ HaplotypeCaller"), "{scatter}");
        assert!(scatter.contains("1 run  1 pend  1 fail"), "{scatter}");
        // (the bar has the grid's marks, with or without colors)
        assert!(scatter.contains("[◐◐◐◐◐○○○○×××××]"), "{scatter}");
        assert!(line_with(&s, "] 2/5").contains("●◐"), "{s}");
        assert!(line_with(&s, "] 2/5").contains("×·"), "{s}");
        assert!(line_with(&s, "GatherVcfs").contains("WAITING"));
        assert!(s.contains("Calls ( 4 )"));
        assert!(s.lines().last().unwrap().contains("q quit  ? help"));
    }

    #[test]
    fn unfolded_shards_and_the_grid() {
        let mut app = germline();
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        let s = screen(&mut app, 110, 20);
        let failed = line_with(&s, "HaplotypeCaller-10");
        assert!(
            failed.contains("FAILED") && failed.contains("OUT_OF_MEMORY"),
            "{failed}"
        );
        assert!(
            failed.contains("812242") && failed.contains("00:00:09"),
            "{failed}"
        );
        let pending = line_with(&s, "HaplotypeCaller-2 ");
        assert!(
            pending.contains("PENDING") && pending.contains("(Resources)"),
            "{pending}"
        );
        // pending for 14 s
        assert!(pending.contains("00:00:14"), "{pending}");
        press(&mut app, KeyCode::Char('g'));
        let s = screen(&mut app, 110, 20);
        assert!(
            s.contains("HaplotypeCaller ×3 ( 1 run · 1 pend · 1 fail )"),
            "{s}"
        );
        // (the cursor is on the first of the three)
        assert!(line_with(&s, "    0 [").contains("0 [◐]○ ×"), "{s}");
        // (the legend has the states there are)
        let legend = line_with(&s, "◐ running   ");
        assert!(legend.contains("◐ running   ○ pending   × failed"), "{s}");
        assert!(!legend.contains("done"), "{s}");
        assert!(s.contains("shard 0: RUNNING · job 812240 · node"), "{s}");
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        let s = screen(&mut app, 110, 20);
        assert!(line_with(&s, "    0  ").contains("0  ◐ ○[×]"), "{s}");
        assert!(s.contains("shard 10: FAILED OUT_OF_MEMORY"), "{s}");
    }

    /// A scatter of 64 in every state: tens of shards to a row, as many as
    /// the window is wide for, with the cursor in brackets wherever it is,
    /// and a legend of the states there are.
    #[test]
    fn a_grid_of_many() {
        let mut events: Vec<String> = GERMLINE[..3].iter().map(|e| e.to_string()).collect();
        let states = [
            "DONE",
            "CACHED",
            "RUNNING",
            "PENDING",
            "FAILED",
            "CANCELLED",
        ];
        for i in 0..64 {
            let state = match i {
                0..=24 => "DONE",
                25..=29 => "CACHED",
                30..=39 => "RUNNING",
                60 => "FAILED",
                61..=63 => "CANCELLED",
                _ => "PENDING",
            };
            assert!(states.contains(&state));
            for (n, s) in ["QUEUED", state].into_iter().enumerate() {
                events.push(format!(
                    r#"{{"seq": {}, "time": 111.0, "kind": "call", "call": "call-HaplotypeCaller-{i}", "state": "{s}", "name": "HaplotypeCaller", "callee": "HaplotypeCaller", "attempt": 1}}"#,
                    100 + 2 * i + n
                ));
            }
        }
        let events: Vec<&str> = events.iter().map(String::as_str).collect();
        let mut model = model_of(&events);
        model.host = "login02".into();
        let mut app = App::new(model, false, 125.0);
        // (the scatter's row is the first with calls, after Preprocess's)
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('g'));
        let Some(Modal::Grid { .. }) = &app.modal else {
            panic!("{:?}", app.modal);
        };

        // 150 columns: a window of 120, and 50 shards to a row.
        let s = screen(&mut app, 150, 40);
        assert_eq!(app.grid_cols, 50);
        let first = line_with(&s, "    0 [");
        assert!(
            first.contains(
                "    0 [●]● ● ● ● ● ● ● ● ●  ● ● ● ● ● ● ● ● ● ●  ● ● ● ● ● ● ● ● ● ●  \
                 ◐ ◐ ◐ ◐ ◐ ◐ ◐ ◐ ◐ ◐  ○ ○ ○ ○ ○ ○ ○ ○ ○ ○ "
            ),
            "{s}"
        );
        assert!(
            line_with(&s, "   50  ").contains("   50  ○ ○ ○ ○ ○ ○ ○ ○ ○ ○  × ◌ ◌ ◌ "),
            "{s}"
        );
        let legend = line_with(&s, "× failed   ◌ cancelled");
        for word in [
            "● done",
            "● cached",
            "◐ running",
            "○ pending",
            "× failed",
            "◌ cancelled",
        ] {
            assert!(legend.contains(word), "{word}: {s}");
        }
        assert!(
            !legend.contains("queued") && !legend.contains("retrying"),
            "{s}"
        );

        // The cursor at the end of a ten, of a row, and on the row below.
        for _ in 0..9 {
            press(&mut app, KeyCode::Right);
        }
        let s = screen(&mut app, 150, 40);
        assert!(line_with(&s, "    0  ").contains(" ● ●[●] ● ● "), "{s}");
        press(&mut app, KeyCode::Down);
        let s = screen(&mut app, 150, 40);
        assert!(line_with(&s, "   50  ").contains(" ○ ○[○] × ◌ "), "{s}");
        assert!(s.contains("shard 59: PENDING"), "{s}");
        press(&mut app, KeyCode::Up);
        for _ in 0..40 {
            press(&mut app, KeyCode::Right);
        }
        let s = screen(&mut app, 150, 40);
        assert!(
            line_with(&s, "    0  ")
                .trim_end_matches([' ', '│'])
                .ends_with("○ ○[○]"),
            "{s}"
        );

        // 90 columns: the whole width, and 30 to a row; Down moves by that.
        let s = screen(&mut app, 90, 30);
        assert_eq!(app.grid_cols, 30);
        assert!(line_with(&s, "   30  ").contains("[○]"), "{s}");
        press(&mut app, KeyCode::Down);
        let s = screen(&mut app, 90, 30);
        assert!(s.contains("shard 63: CANCELLED"), "{s}");
        assert!(line_with(&s, "   60  ").contains("   60  × ◌ ◌[◌]"), "{s}");
    }

    #[test]
    fn call_details() {
        let mut app = germline();
        app.modal = Some(Modal::Details("call-HaplotypeCaller-10".into()));
        let s = screen(&mut app, 110, 30);
        assert!(
            line_with(&s, "State      ")
                .contains("FAILED · OUT_OF_MEMORY (sacct) · exit 0:125 · CommandFailed"),
            "{s}"
        );
        assert!(line_with(&s, "│ Slurm      ").contains("job 812242 · node cn012"));
        assert!(s.contains("task command failed with exit status 137"));
        app.modal = Some(Modal::Details("call-Preprocess".into()));
        let s = screen(&mut app, 110, 30);
        assert!(s.contains("rerun just this task"), "{s}");
        assert!(
            s.contains("ugc-wdl run /w/germline.wdl --task Preprocess -i"),
            "{s}"
        );
        assert!(s.contains("call-Preprocess/inputs.json"), "{s}");
        assert!(
            line_with(&s, "│ Slurm      ").contains("queued 00:00:02"),
            "{s}"
        );
    }

    /// A call's details take four fifths of a large pane, the same for every
    /// call, and all of a pane that is narrow or low; what the facts and the
    /// command to rerun the task leave of the height shows the end of its
    /// stderr.
    #[test]
    fn details_fill_their_window() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-tui-details-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        let call = dir.join("call-Preprocess");
        std::fs::create_dir_all(&call).unwrap();
        let stderr: String = (1..=200).map(|i| format!("line {i} of stderr\n")).collect();
        std::fs::write(call.join("stderr.txt"), stderr).unwrap();
        let mut app = germline();
        app.model.dir = dir.to_str().unwrap().to_string();

        // The window's width and height, and the lines of stderr in it.
        let window = |s: &str, title: &str| -> (usize, usize, usize) {
            let rows: Vec<&str> = s.lines().collect();
            let top = rows
                .iter()
                .position(|l| l.contains(title) && l.contains('┌'))
                .unwrap();
            let bottom = top + rows[top..].iter().position(|l| l.contains('└')).unwrap();
            let left = rows[top].chars().position(|c| c == '┌').unwrap();
            let right = rows[top].chars().position(|c| c == '┐').unwrap();
            let stderr = rows.iter().filter(|l| l.contains("of stderr")).count();
            (right - left + 1, bottom - top + 1, stderr)
        };
        // 150 columns, and a pane of 50 lines (the screen less the 7 above
        // it and the one below): 120 by 40.
        app.modal = Some(Modal::Details("call-Preprocess".into()));
        let s = screen(&mut app, 150, 58);
        let (w, h, shown) = window(&s, " Preprocess ");
        assert_eq!((w, h), (120, 40), "{s}");
        assert!(shown >= 25, "{shown} lines of stderr\n{s}");
        assert!(s.contains(&format!("stderr, last {shown} lines")), "{s}");
        // The file's last line is the window's last.
        let last = s
            .lines()
            .take_while(|l| !l.contains("              └"))
            .last();
        assert!(last.unwrap().contains("line 200 of stderr"), "{s}");

        // Another call's details are the same size, with nothing to fill them.
        app.modal = Some(Modal::Details("call-HaplotypeCaller-10".into()));
        let other = screen(&mut app, 150, 58);
        assert_eq!(window(&other, " HaplotypeCaller"), (120, 40, 0), "{other}");

        // A task that was tried again shows its latest try's stderr, here
        // and in the logs pane.
        let third: String = (1..=5).map(|i| format!("third try, line {i}\n")).collect();
        std::fs::write(call.join("stderr3.txt"), third).unwrap();
        app.modal = Some(Modal::Details("call-Preprocess".into()));
        let on_try = |app: &mut App, n: i64| {
            let calls = &mut app.model.calls;
            let call = calls.iter_mut().find(|c| c.id == "call-Preprocess");
            call.unwrap().attempt = n;
        };
        on_try(&mut app, 3);
        let s = screen(&mut app, 150, 58);
        assert!(s.contains("stderr of try 3, last 5 lines"), "{s}");
        assert!(
            s.contains("third try, line 5") && !s.contains("of stderr"),
            "{s}"
        );
        press(&mut app, KeyCode::Char('l'));
        let s = screen(&mut app, 150, 58);
        assert!(s.contains("call-Preprocess/stderr3.txt"), "{s}");
        assert!(s.contains("third try, line 5"), "{s}");
        on_try(&mut app, 1);

        // A small screen: the whole pane, and still some of the stderr.
        app.modal = Some(Modal::Details("call-Preprocess".into()));
        let s = screen(&mut app, 90, 24);
        let (w, h, shown) = window(&s, " Preprocess ");
        assert_eq!((w, h), (90, 16), "{s}");
        assert!(shown >= STDERR_AT_LEAST, "{s}");
        assert!(s.contains("line 200 of stderr"), "{s}");
        assert!(s.contains("rerun just this task"), "{s}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_jobs_pane() {
        let mut app = germline();
        press(&mut app, KeyCode::Char('3'));
        let s = screen(&mut app, 110, 20);
        assert!(s.contains("Slurm jobs ( 2 live / 4 )"), "{s}");
        let rows: Vec<&str> = s.lines().filter(|l| l.contains("│ 8122")).collect();
        assert_eq!(rows.len(), 4, "{s}");
        assert!(rows[0].contains("812201") && rows[0].contains("Preprocess"));
        assert!(rows[2].contains("812241") && rows[2].contains("(Resources)"));
    }

    #[test]
    fn any_size_draws() {
        for w in [1, 8, 20, 33, 60, 80, 140] {
            for h in [1, 3, 6, 10, 15, 40] {
                for keys in ["", "2", "3", "4", "5", "?", "jg", "<Enter>", "X"] {
                    let mut app = germline();
                    for k in crate::tui::parse_keys(keys).unwrap() {
                        app.key(k);
                    }
                    screen(&mut app, w, h);
                }
            }
        }
    }
}
