//! The viewer's state, and what each key does to it.

use std::collections::HashMap;
use std::path::Path;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::control;
use super::logs::{self, Loaded};
use super::model::{Children, Group, Liveness, Model, Planned, State, natural_cmp};
use super::runs::{self, RunEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Calls,
    Logs,
    Jobs,
    Runs,
    Config,
}

impl Pane {
    pub const ALL: [Pane; 5] = [
        Pane::Calls,
        Pane::Logs,
        Pane::Jobs,
        Pane::Runs,
        Pane::Config,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Pane::Calls => "Calls",
            Pane::Logs => "Logs",
            Pane::Jobs => "Slurm jobs",
            Pane::Runs => "Runs",
            Pane::Config => "Config",
        }
    }
}

/// How the Calls pane is ordered: by the workflow's structure, or flat by a
/// column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Dag,
    State,
    Elapsed,
    Name,
}

impl Sort {
    pub fn name(self) -> &'static str {
        match self {
            Sort::Dag => "dag",
            Sort::State => "state",
            Sort::Elapsed => "elapsed",
            Sort::Name => "name",
        }
    }

    fn next(self) -> Sort {
        match self {
            Sort::Dag => Sort::State,
            Sort::State => Sort::Elapsed,
            Sort::Elapsed => Sort::Name,
            Sort::Name => Sort::Dag,
        }
    }
}

/// Which calls the Calls pane shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    All,
    Failed,
    Running,
    Pending,
    Done,
}

impl Filter {
    pub fn name(self) -> &'static str {
        match self {
            Filter::All => "(all)",
            Filter::Failed => "failed",
            Filter::Running => "running",
            Filter::Pending => "pending",
            Filter::Done => "done",
        }
    }

    fn next(self) -> Filter {
        match self {
            Filter::All => Filter::Failed,
            Filter::Failed => Filter::Running,
            Filter::Running => Filter::Pending,
            Filter::Pending => Filter::Done,
            Filter::Done => Filter::All,
        }
    }

    fn keeps(self, s: State) -> bool {
        match self {
            Filter::All => true,
            Filter::Failed => matches!(s, State::Failed | State::Cancelled),
            Filter::Running => matches!(s, State::Running | State::Retrying),
            Filter::Pending => matches!(s, State::Pending | State::Queued | State::Waiting),
            Filter::Done => matches!(s, State::Done | State::Cached),
        }
    }
}

/// A row of the Calls pane.
#[derive(Debug, Clone)]
pub struct Row {
    pub key: String,
    pub depth: usize,
    pub kind: RowKind,
    /// Whether it has rows under it, and whether they're shown.
    pub foldable: bool,
    pub open: bool,
}

#[derive(Debug, Clone)]
pub enum RowKind {
    Call(usize),
    /// A scatter's calls.
    Group(Group),
    /// A call in the workflow that hasn't started.
    Waiting(Planned),
}

/// What a confirmed prompt does.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    CancelCalls(Vec<String>),
    CancelRun,
    Scancel {
        jobs: Vec<String>,
        cluster: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub enum Modal {
    /// A call's details.
    Details(String),
    /// A scatter's calls as a grid of cells.
    Grid {
        group: Group,
        cursor: usize,
    },
    Help,
    /// A yes/no question.
    Confirm {
        title: String,
        lines: Vec<String>,
        action: Action,
    },
    /// A question answered by typing `yes`.
    Typed {
        title: String,
        lines: Vec<String>,
        input: String,
        action: Action,
    },
}

/// What's being typed at the bottom of the screen.
#[derive(Debug, Clone, PartialEq)]
pub enum Typing {
    Search(String),
    LogSearch(String),
    ConfigFilter(String),
}

/// A table's selected row and first visible row.
#[derive(Debug, Clone, Copy, Default)]
pub struct Cursor {
    pub at: usize,
    pub top: usize,
}

impl Cursor {
    pub fn clamp(&mut self, len: usize) {
        if len == 0 {
            self.at = 0;
        } else if self.at >= len {
            self.at = len - 1;
        }
    }

    /// Scroll so the selected row is among `height` visible ones.
    pub fn scroll(&mut self, height: usize) {
        let height = height.max(1);
        if self.at < self.top {
            self.top = self.at;
        } else if self.at >= self.top + height {
            self.top = self.at + 1 - height;
        }
    }

    fn step(&mut self, by: isize, len: usize) {
        if len == 0 {
            return;
        }
        let at = self.at as isize + by;
        self.at = at.clamp(0, len as isize - 1) as usize;
    }
}

pub struct LogsView {
    /// The call whose files are shown (`None`: the run's).
    pub call: Option<String>,
    pub tab: usize,
    /// Whether to keep showing the end as the file grows.
    pub follow: bool,
    /// The first line shown.
    pub top: usize,
    pub search: String,
    pub file: Loaded,
}

pub struct App {
    pub model: Model,
    pub pane: Pane,
    pub calls: Cursor,
    pub jobs: Cursor,
    pub runs: Cursor,
    pub config: Cursor,
    /// Rows opened or closed by hand.
    pub folds: HashMap<String, bool>,
    pub filter: Filter,
    pub search: String,
    pub config_filter: String,
    pub sort: Sort,
    pub modal: Option<Modal>,
    pub typing: Option<Typing>,
    pub logs: LogsView,
    pub run_list: Vec<RunEntry>,
    pub color: bool,
    pub quit: bool,
    /// A message for the bottom line, until the given time.
    pub flash: Option<(String, f64)>,
    /// The current time, set each tick.
    pub now: f64,
    /// Visible rows of the main table, as last drawn.
    pub page: usize,
    /// How many shards a row of a scatter's grid has, as it was last drawn.
    pub grid_cols: usize,
    /// The runner started in the background by `run --tui`.
    pub detached: Option<i64>,
    /// Text to put on the terminal's clipboard (with an OSC 52 sequence).
    pub clipboard: Option<String>,
}

impl App {
    pub fn new(model: Model, color: bool, now: f64) -> App {
        App {
            model,
            pane: Pane::Calls,
            calls: Cursor::default(),
            jobs: Cursor::default(),
            runs: Cursor::default(),
            config: Cursor::default(),
            folds: HashMap::new(),
            filter: Filter::All,
            search: String::new(),
            config_filter: String::new(),
            sort: Sort::Dag,
            modal: None,
            typing: None,
            logs: LogsView {
                call: None,
                tab: 0,
                follow: true,
                top: 0,
                search: String::new(),
                file: Loaded::default(),
            },
            run_list: Vec::new(),
            color,
            quit: false,
            flash: None,
            now,
            page: 20,
            grid_cols: 10,
            detached: None,
            clipboard: None,
        }
    }

    /// Catch up with the run (and the log file shown).
    pub fn tick(&mut self, now: f64) {
        self.now = now;
        self.model.refresh();
        if self.pane == Pane::Logs {
            self.load_log();
        }
        if self.flash.as_ref().is_some_and(|(_, until)| *until < now) {
            self.flash = None;
        }
    }

    fn say(&mut self, text: impl Into<String>) {
        self.flash = Some((text.into(), self.now + 6.0));
    }

    // ---- the Calls pane's rows ----

    /// Whether the rows follow the workflow's structure (no filter, search or
    /// sort).
    pub fn tree_mode(&self) -> bool {
        self.sort == Sort::Dag && self.filter == Filter::All && self.search.is_empty()
    }

    pub fn rows(&self) -> Vec<Row> {
        let mut out = Vec::new();
        if !self.tree_mode() {
            self.flat_rows(&mut out);
            return out;
        }
        // (which calls are within which, found once for all the rows)
        let children = self.model.children();
        if self.model.is_task_run()
            && let Some(i) = self.model.calls.iter().position(|c| c.id == ".")
        {
            let groups = self.model.groups(".");
            let key = "c:.".to_string();
            let open = self.is_open(&key, true);
            out.push(Row {
                key,
                depth: 0,
                kind: RowKind::Call(i),
                foldable: !groups.is_empty(),
                open,
            });
            if open {
                self.tree_rows(&children, ".", 1, &mut out);
            }
            return out;
        }
        self.tree_rows(&children, ".", 0, &mut out);
        out
    }

    fn is_open(&self, key: &str, default: bool) -> bool {
        self.folds.get(key).copied().unwrap_or(default)
    }

    fn tree_rows(&self, children: &Children, parent: &str, depth: usize, out: &mut Vec<Row>) {
        let over = self.model.finished.is_some();
        let calls = children.get(parent).map_or(&[][..], Vec::as_slice);
        for g in self.model.groups_among(parent, calls) {
            if g.members.is_empty() {
                if !over && let Some(p) = &g.planned {
                    out.push(Row {
                        key: format!("w:{parent}/{}", g.name),
                        depth,
                        kind: RowKind::Waiting(p.clone()),
                        foldable: false,
                        open: false,
                    });
                }
                continue;
            }
            if g.scatter() {
                let key = format!("g:{parent}/{}", g.name);
                let open = self.is_open(&key, false);
                let members = g.members.clone();
                out.push(Row {
                    key,
                    depth,
                    kind: RowKind::Group(g),
                    foldable: true,
                    open,
                });
                if open {
                    for i in members {
                        self.call_rows(children, i, depth + 1, false, out);
                    }
                }
            } else {
                self.call_rows(children, g.members[0], depth, true, out);
            }
        }
    }

    fn call_rows(
        &self,
        children: &Children,
        i: usize,
        depth: usize,
        open_by_default: bool,
        out: &mut Vec<Row>,
    ) {
        let c = &self.model.calls[i];
        let has_children = children.contains_key(c.id.as_str());
        let key = format!("c:{}", c.id);
        // (a subworkflow is open by default unless it's one of a scatter's; a
        // task's downloads are folded)
        let open = has_children && self.is_open(&key, open_by_default && c.subworkflow);
        let id = c.id.clone();
        out.push(Row {
            key,
            depth,
            kind: RowKind::Call(i),
            foldable: has_children,
            open,
        });
        if open {
            self.tree_rows(children, &id, depth + 1, out);
        }
    }

    fn flat_rows(&self, out: &mut Vec<Row>) {
        let needle = self.search.to_lowercase();
        let mut idx: Vec<usize> = (0..self.model.calls.len())
            .filter(|&i| {
                let c = &self.model.calls[i];
                (c.id != "." || self.model.calls.len() == 1)
                    && self.filter.keeps(c.state)
                    && (needle.is_empty()
                        || c.id.to_lowercase().contains(&needle)
                        || c.callee.to_lowercase().contains(&needle)
                        || c.job.as_deref().is_some_and(|j| j.contains(&needle)))
            })
            .collect();
        let m = &self.model;
        let now = self.now;
        match self.sort {
            Sort::Dag => idx.sort_by_key(|&i| m.calls[i].order),
            Sort::Name => idx.sort_by(|&a, &b| natural_cmp(&m.calls[a].id, &m.calls[b].id)),
            Sort::State => idx.sort_by_key(|&i| (state_rank(m.calls[i].state), m.calls[i].order)),
            Sort::Elapsed => idx.sort_by(|&a, &b| {
                let ea = m.calls[a].elapsed(now).unwrap_or(-1.0);
                let eb = m.calls[b].elapsed(now).unwrap_or(-1.0);
                eb.total_cmp(&ea)
            }),
        }
        out.extend(idx.into_iter().map(|i| Row {
            key: format!("c:{}", m.calls[i].id),
            depth: 0,
            kind: RowKind::Call(i),
            foldable: false,
            open: false,
        }));
    }

    /// The call the selected row stands for: the row's own, or for a scatter,
    /// its first failed call, else its first running one, else its first.
    pub fn focus(&self) -> Option<String> {
        match self.pane {
            Pane::Jobs => {
                let jobs = self.model.jobs();
                return jobs
                    .get(self.jobs.at)
                    .map(|&i| self.model.calls[i].id.clone());
            }
            Pane::Logs => return self.logs.call.clone(),
            _ => {}
        }
        let rows = self.rows();
        match &rows.get(self.calls.at)?.kind {
            RowKind::Call(i) => Some(self.model.calls[*i].id.clone()),
            RowKind::Group(g) => self.group_focus(g),
            RowKind::Waiting(_) => None,
        }
    }

    fn group_focus(&self, g: &Group) -> Option<String> {
        let m = &self.model;
        let pick = |s: &[State]| g.members.iter().find(|&&i| s.contains(&m.calls[i].state));
        pick(&[State::Failed])
            .or_else(|| pick(&[State::Running, State::Retrying]))
            .or(g.members.first())
            .map(|&i| m.calls[i].id.clone())
    }

    // ---- keys ----

    pub fn key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.typing.is_some() {
            self.key_typing(k);
            return;
        }
        if self.modal.is_some() {
            self.key_modal(k);
            return;
        }
        match k.code {
            KeyCode::Char('q') => {
                self.quit = true;
                return;
            }
            KeyCode::Char(c @ '1'..='5') => {
                let pane = Pane::ALL[(c as u8 - b'1') as usize];
                self.switch(pane);
                return;
            }
            KeyCode::Char('?') => {
                self.modal = Some(Modal::Help);
                return;
            }
            KeyCode::Char('X') => {
                self.cancel_run();
                return;
            }
            _ => {}
        }
        match self.pane {
            Pane::Calls => self.key_calls(k),
            Pane::Logs => self.key_logs(k),
            Pane::Jobs => self.key_jobs(k),
            Pane::Runs => self.key_runs(k),
            Pane::Config => self.key_config(k),
        }
    }

    fn switch(&mut self, pane: Pane) {
        if pane == Pane::Logs && self.pane != Pane::Logs {
            let call = self.focus();
            self.open_logs(call, None);
            return;
        }
        if pane == Pane::Runs {
            self.run_list = runs::list(&self.root(), self.now);
        }
        self.pane = pane;
    }

    /// The directory the run is in.
    pub fn root(&self) -> String {
        Path::new(&self.model.dir)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".into())
    }

    /// Movement keys shared by the tables: whether `k` was one.
    fn move_key(cursor: &mut Cursor, k: &KeyEvent, len: usize, page: usize) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let page = page.max(1) as isize;
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => cursor.step(1, len),
            KeyCode::Up | KeyCode::Char('k') => cursor.step(-1, len),
            KeyCode::PageDown => cursor.step(page, len),
            KeyCode::Char('f') if ctrl => cursor.step(page, len),
            KeyCode::PageUp => cursor.step(-page, len),
            KeyCode::Char('b') if ctrl => cursor.step(-page, len),
            KeyCode::Home => cursor.at = 0,
            KeyCode::End | KeyCode::Char('G') => cursor.at = len.saturating_sub(1),
            _ => return false,
        }
        true
    }

    fn key_calls(&mut self, k: KeyEvent) {
        let rows = self.rows();
        if Self::move_key(&mut self.calls, &k, rows.len(), self.page) {
            return;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let row = rows.get(self.calls.at).cloned();
        match k.code {
            KeyCode::Char('d') if ctrl => self.cancel_row(row.as_ref()),
            KeyCode::Enter => match row.map(|r| r.kind) {
                Some(RowKind::Call(i)) => {
                    self.modal = Some(Modal::Details(self.model.calls[i].id.clone()));
                }
                Some(RowKind::Group(_)) => self.toggle(&rows),
                _ => {}
            },
            KeyCode::Char(' ') => self.toggle(&rows),
            KeyCode::Char('g') => {
                if let Some(Row {
                    kind: RowKind::Group(g),
                    ..
                }) = row
                {
                    self.modal = Some(Modal::Grid {
                        group: g,
                        cursor: 0,
                    });
                } else {
                    self.say("g shows a scatter's calls as a grid: select a scatter's row");
                }
            }
            KeyCode::Char('l') => {
                let call = self.focus();
                self.open_logs(call, None);
            }
            KeyCode::Char('/') => self.typing = Some(Typing::Search(self.search.clone())),
            KeyCode::Char('f') => {
                self.filter = if self.filter == Filter::Failed {
                    Filter::All
                } else {
                    Filter::Failed
                };
                self.calls = Cursor::default();
            }
            KeyCode::Char('s') => {
                self.filter = self.filter.next();
                self.calls = Cursor::default();
            }
            KeyCode::Char('o') => {
                self.sort = self.sort.next();
                self.calls = Cursor::default();
            }
            KeyCode::Char('y') => self.copy_dir(),
            KeyCode::Esc => {
                self.filter = Filter::All;
                self.search.clear();
                self.sort = Sort::Dag;
            }
            _ => {}
        }
    }

    fn toggle(&mut self, rows: &[Row]) {
        if let Some(r) = rows.get(self.calls.at)
            && r.foldable
        {
            self.folds.insert(r.key.clone(), !r.open);
        }
    }

    fn copy_dir(&mut self) {
        let dir = match self.focus() {
            Some(id) => logs::path_of(&self.model.dir, Some(&id), ""),
            None => self.model.dir.clone(),
        };
        let dir = dir.trim_end_matches('/').to_string();
        self.say(format!("copied {dir}"));
        self.clipboard = Some(dir);
    }

    fn open_logs(&mut self, call: Option<String>, file: Option<&str>) {
        let call = call.filter(|c| c != ".");
        let files = logs::files_for(
            call.as_ref().and_then(|c| self.model.call(c)),
            self.model.is_task_run(),
        );
        self.logs.tab = file
            .and_then(|f| files.iter().position(|x| *x == f))
            .unwrap_or(0);
        self.logs.call = call;
        self.logs.follow = true;
        self.logs.file = Loaded::default();
        self.modal = None;
        self.pane = Pane::Logs;
        self.load_log();
    }

    /// The log files of the call shown.
    pub fn log_files(&self) -> &'static [&'static str] {
        logs::files_for(
            self.logs.call.as_ref().and_then(|c| self.model.call(c)),
            self.model.is_task_run(),
        )
    }

    pub fn load_log(&mut self) {
        let files = self.log_files();
        let file = files[self.logs.tab.min(files.len() - 1)];
        let call = self.logs.call.as_deref();
        let attempt = call
            .and_then(|c| self.model.call(c))
            .map_or(1, |c| c.attempt);
        let (path, _) = logs::attempt_path(&self.model.dir, call, attempt, file);
        self.logs.file.load(&path);
    }

    /// The first line to show of the log file, `height` lines at a time.
    pub fn log_top(&mut self, height: usize) -> usize {
        let len = self.logs.file.lines.len();
        let last = len.saturating_sub(height);
        if self.logs.follow || self.logs.top > last {
            self.logs.top = last;
        }
        self.logs.top
    }

    fn key_logs(&mut self, k: KeyEvent) {
        let len = self.logs.file.lines.len();
        let page = self.page.max(1);
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Tab | KeyCode::BackTab => {
                let n = self.log_files().len();
                self.logs.tab = if k.code == KeyCode::Tab {
                    (self.logs.tab + 1) % n
                } else {
                    (self.logs.tab + n - 1) % n
                };
                self.logs.follow = true;
                self.load_log();
            }
            KeyCode::Down | KeyCode::Char('j') => self.scroll_log(1, len, page),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_log(-1, len, page),
            KeyCode::PageDown => self.scroll_log(page as isize, len, page),
            KeyCode::Char('f') if ctrl => self.scroll_log(page as isize, len, page),
            KeyCode::PageUp => self.scroll_log(-(page as isize), len, page),
            KeyCode::Char('b') if ctrl => self.scroll_log(-(page as isize), len, page),
            KeyCode::Home | KeyCode::Char('g') => {
                self.logs.follow = false;
                self.logs.top = 0;
            }
            KeyCode::End | KeyCode::Char('G') => self.logs.follow = true,
            KeyCode::Char('F') => {
                self.logs.follow = !self.logs.follow;
                self.say(if self.logs.follow {
                    "following the end of the file"
                } else {
                    "not following"
                });
            }
            KeyCode::Char('/') => self.typing = Some(Typing::LogSearch(self.logs.search.clone())),
            KeyCode::Char('n') => self.next_match(true),
            KeyCode::Char('N') => self.next_match(false),
            KeyCode::Char('[') => self.step_call(-1),
            KeyCode::Char(']') => self.step_call(1),
            KeyCode::Char('w') => self.open_logs(None, None),
            KeyCode::Char('d') if ctrl => {
                let call = self.logs.call.clone();
                self.cancel_ids(call.into_iter().collect());
            }
            KeyCode::Esc => self.pane = Pane::Calls,
            _ => {}
        }
    }

    fn scroll_log(&mut self, by: isize, len: usize, page: usize) {
        let top = self.log_top(page) as isize + by;
        let last = len.saturating_sub(page) as isize;
        self.logs.top = top.clamp(0, last.max(0)) as usize;
        self.logs.follow = self.logs.top as isize >= last;
    }

    fn next_match(&mut self, forward: bool) {
        let found = logs::matches(&self.logs.file.lines, &self.logs.search);
        if found.is_empty() {
            self.say(if self.logs.search.is_empty() {
                "/ to search".to_string()
            } else {
                format!("no lines with {:?}", self.logs.search)
            });
            return;
        }
        // (the match goes a third of the way down)
        let lead = self.page / 3;
        let current = self.logs.top + lead;
        let next = if forward {
            found.iter().find(|&&i| i > current).or(found.first())
        } else {
            found.iter().rev().find(|&&i| i < current).or(found.last())
        };
        if let Some(&i) = next {
            self.logs.follow = false;
            self.logs.top = i.saturating_sub(lead);
        }
    }

    /// Show the previous or next task's files, in the order the calls appeared.
    fn step_call(&mut self, by: isize) {
        let ids: Vec<String> = {
            let mut calls: Vec<&super::model::Call> = self
                .model
                .calls
                .iter()
                .filter(|c| !c.subworkflow && c.id != ".")
                .collect();
            calls.sort_by_key(|c| c.order);
            calls.into_iter().map(|c| c.id.clone()).collect()
        };
        if ids.is_empty() {
            return;
        }
        let at = self
            .logs
            .call
            .as_ref()
            .and_then(|c| ids.iter().position(|i| i == c));
        let next = match at {
            Some(i) => (i as isize + by).rem_euclid(ids.len() as isize) as usize,
            None if by > 0 => 0,
            None => ids.len() - 1,
        };
        let file = self.log_files()[self.logs.tab];
        self.open_logs(Some(ids[next].clone()), Some(file));
    }

    fn key_jobs(&mut self, k: KeyEvent) {
        let jobs = self.model.jobs();
        if Self::move_key(&mut self.jobs, &k, jobs.len(), self.page) {
            return;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let id = jobs
            .get(self.jobs.at)
            .map(|&i| self.model.calls[i].id.clone());
        match k.code {
            KeyCode::Enter => {
                if let Some(id) = id {
                    self.modal = Some(Modal::Details(id));
                }
            }
            KeyCode::Char('l') => self.open_logs(id, None),
            KeyCode::Char('d') if ctrl => self.cancel_ids(id.into_iter().collect()),
            KeyCode::Char('y') => self.copy_dir(),
            _ => {}
        }
    }

    fn key_runs(&mut self, k: KeyEvent) {
        let len = self.run_list.len();
        if Self::move_key(&mut self.runs, &k, len, self.page) {
            return;
        }
        if k.code == KeyCode::Enter
            && let Some(r) = self.run_list.get(self.runs.at)
        {
            let dir = r.dir.clone();
            self.open_run(&dir);
        }
    }

    /// Switch to another run.
    pub fn open_run(&mut self, dir: &str) {
        self.model = Model::open(dir);
        self.calls = Cursor::default();
        self.jobs = Cursor::default();
        self.folds.clear();
        self.filter = Filter::All;
        self.search.clear();
        self.sort = Sort::Dag;
        self.pane = Pane::Calls;
        self.start_on_failures();
    }

    /// A run that failed opens on its failed calls, at the first task that
    /// failed: the list also has the calls cancelled because of it, and the
    /// workflow calls the task is within, and any of them can come first.
    pub fn start_on_failures(&mut self) {
        if self.model.finished.as_ref().is_some_and(|f| !f.ok)
            && self.model.calls.iter().any(|c| c.state == State::Failed)
        {
            self.filter = Filter::Failed;
            let calls = &self.model.calls;
            let rows = self.rows();
            let failed = |tasks: bool| {
                rows.iter().position(|r| {
                    matches!(r.kind, RowKind::Call(i)
                        if calls[i].state == State::Failed && !(tasks && calls[i].subworkflow))
                })
            };
            self.calls.at = failed(true).or_else(|| failed(false)).unwrap_or(0);
        }
    }

    pub fn config_rows(&self) -> Vec<usize> {
        let Some(info) = &self.model.info else {
            return Vec::new();
        };
        let needle = self.config_filter.to_lowercase();
        (0..info.config.len())
            .filter(|&i| {
                let o = &info.config[i];
                needle.is_empty()
                    || format!("{} {} {} {}", o.section, o.key, o.value, o.source)
                        .to_lowercase()
                        .contains(&needle)
            })
            .collect()
    }

    fn key_config(&mut self, k: KeyEvent) {
        let len = self.config_rows().len();
        if Self::move_key(&mut self.config, &k, len, self.page) {
            return;
        }
        match k.code {
            KeyCode::Char('/') => {
                self.typing = Some(Typing::ConfigFilter(self.config_filter.clone()));
            }
            KeyCode::Esc => self.config_filter.clear(),
            _ => {}
        }
    }

    fn key_typing(&mut self, k: KeyEvent) {
        let Some(t) = &mut self.typing else { return };
        let text = match t {
            Typing::Search(s) | Typing::LogSearch(s) | Typing::ConfigFilter(s) => s,
        };
        match k.code {
            KeyCode::Char(c) => text.push(c),
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Esc => {
                self.typing = None;
                return;
            }
            KeyCode::Enter => {
                match self.typing.take() {
                    Some(Typing::Search(s)) => {
                        self.search = s;
                        self.calls = Cursor::default();
                    }
                    Some(Typing::LogSearch(s)) => {
                        self.logs.search = s;
                        self.logs.top = 0;
                        self.next_match(true);
                    }
                    Some(Typing::ConfigFilter(s)) => {
                        self.config_filter = s;
                        self.config = Cursor::default();
                    }
                    None => {}
                }
                return;
            }
            _ => {}
        }
        // (the Calls pane and the config filter narrow as you type)
        match &self.typing {
            Some(Typing::Search(s)) => {
                self.search = s.clone();
                self.calls = Cursor::default();
            }
            Some(Typing::ConfigFilter(s)) => {
                self.config_filter = s.clone();
                self.config = Cursor::default();
            }
            _ => {}
        }
    }

    fn key_modal(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let Some(modal) = self.modal.clone() else {
            return;
        };
        match modal {
            Modal::Help => self.modal = None,
            Modal::Details(id) => match k.code {
                KeyCode::Esc | KeyCode::Char('q') => self.modal = None,
                KeyCode::Char('l') => self.open_logs(Some(id), None),
                KeyCode::Char('c') => self.open_logs(Some(id), Some("command")),
                KeyCode::Char('i') => self.open_logs(Some(id), Some("inputs.json")),
                KeyCode::Char('y') => {
                    let dir = logs::path_of(&self.model.dir, Some(&id), "");
                    let dir = dir.trim_end_matches('/').to_string();
                    self.say(format!("copied {dir}"));
                    self.clipboard = Some(dir);
                }
                KeyCode::Char('r') => {
                    match self.model.call(&id).and_then(|c| rerun(&self.model.dir, c)) {
                        Some(cmd) => {
                            self.say("copied the command that reruns this task");
                            self.clipboard = Some(cmd);
                        }
                        None => self.say("this call can't be rerun on its own"),
                    }
                }
                KeyCode::Char('d') if ctrl => self.cancel_ids(vec![id]),
                _ => {}
            },
            Modal::Grid { group, mut cursor } => {
                let n = group.members.len();
                let width = self.grid_cols.max(1);
                match k.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('g') => {
                        self.modal = None;
                        return;
                    }
                    KeyCode::Right | KeyCode::Char('l') => cursor += 1,
                    KeyCode::Left | KeyCode::Char('h') => cursor = cursor.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => cursor += width,
                    KeyCode::Up | KeyCode::Char('k') => cursor = cursor.saturating_sub(width),
                    KeyCode::Enter => {
                        if let Some(&i) = group.members.get(cursor) {
                            self.modal = Some(Modal::Details(self.model.calls[i].id.clone()));
                        }
                        return;
                    }
                    KeyCode::Char('d') if ctrl => {
                        if let Some(&i) = group.members.get(cursor) {
                            let id = self.model.calls[i].id.clone();
                            self.cancel_ids(vec![id]);
                        }
                        return;
                    }
                    _ => {}
                }
                let cursor = cursor.min(n.saturating_sub(1));
                self.modal = Some(Modal::Grid { group, cursor });
            }
            Modal::Confirm { action, .. } => match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.modal = None;
                    self.act(action);
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                    self.modal = None;
                }
                _ => {}
            },
            Modal::Typed {
                title,
                lines,
                mut input,
                action,
            } => match k.code {
                KeyCode::Esc => self.modal = None,
                KeyCode::Enter => {
                    self.modal = None;
                    if input.trim() == "yes" {
                        self.act(action);
                    } else {
                        self.say("not cancelled (type yes to confirm)");
                    }
                }
                KeyCode::Backspace => {
                    input.pop();
                    self.modal = Some(Modal::Typed {
                        title,
                        lines,
                        input,
                        action,
                    });
                }
                KeyCode::Char(c) => {
                    input.push(c);
                    self.modal = Some(Modal::Typed {
                        title,
                        lines,
                        input,
                        action,
                    });
                }
                _ => {}
            },
        }
    }

    // ---- cancelling ----

    fn fail_fast(&self) -> bool {
        self.model
            .info
            .as_ref()
            .and_then(|i| i.option("scheduler", "fail_fast"))
            .is_none_or(|v| matches!(v.to_lowercase().as_str(), "t" | "y" | "1" | "true" | "yes"))
    }

    fn runner_gone(&self) -> Option<String> {
        match self.model.liveness(self.now) {
            Liveness::Died { host, pid } => Some(format!(
                "The runner (pid {pid} on {host}) has exited without finishing the run."
            )),
            Liveness::NotResponding { age, host, pid } => Some(format!(
                "The runner (pid {pid} on {host}) hasn't been heard from for {}.",
                duration(age)
            )),
            _ => None,
        }
    }

    fn cancel_row(&mut self, row: Option<&Row>) {
        let ids = match row.map(|r| &r.kind) {
            Some(RowKind::Call(i)) => vec![self.model.calls[*i].id.clone()],
            Some(RowKind::Group(g)) => g
                .members
                .iter()
                .filter(|&&i| self.model.calls[i].state.active())
                .map(|&i| self.model.calls[i].id.clone())
                .collect(),
            _ => Vec::new(),
        };
        if ids.is_empty() {
            self.say("nothing to cancel: select a call that's running or waiting");
            return;
        }
        self.cancel_ids(ids);
    }

    /// Ask before cancelling some calls (or their Slurm jobs, if the runner has
    /// gone).
    fn cancel_ids(&mut self, ids: Vec<String>) {
        if self.model.finished.is_some() {
            self.say("the run has finished");
            return;
        }
        if self.model.reduced {
            self.say("this run has no event stream to send requests to");
            return;
        }
        let active: Vec<String> = ids
            .into_iter()
            .filter(|id| {
                self.model
                    .call(id)
                    .is_some_and(|c| c.state.active() || c.subworkflow && !c.state.ended())
            })
            .collect();
        if active.is_empty() {
            self.say("that call isn't running or waiting");
            return;
        }
        let jobs = self.live_jobs(&active);
        if let Some(gone) = self.runner_gone() {
            self.offer_scancel(gone, jobs);
            return;
        }
        let mut lines = Vec::new();
        let what = if active.len() == 1 {
            active[0].clone()
        } else {
            format!("{} calls", active.len())
        };
        let it = if active.len() == 1 { "it" } else { "them" };
        if !jobs.is_empty() {
            let argv = control::scancel_command(&jobs, self.cluster().as_deref());
            lines.push(format!(
                "The runner stops {it}: {}",
                elide(&argv.join(" "), 60)
            ));
        } else {
            lines.push(format!("The runner stops {it}."));
        }
        lines.push("A cancelled call isn't retried.".to_string());
        if self.fail_fast() {
            lines.push("fail_fast is on, so this fails the whole run.".to_string());
        } else {
            lines.push("fail_fast is off: calls that don't need its outputs carry on.".to_string());
        }
        self.modal = Some(Modal::Confirm {
            title: format!("Cancel {what}?"),
            lines,
            action: Action::CancelCalls(active),
        });
    }

    fn cancel_run(&mut self) {
        if self.model.finished.is_some() {
            self.say("the run has finished");
            return;
        }
        if self.model.reduced {
            self.say("this run has no event stream to send requests to");
            return;
        }
        let ids: Vec<String> = self
            .model
            .calls
            .iter()
            .filter(|c| c.state.active())
            .map(|c| c.id.clone())
            .collect();
        let jobs = self.live_jobs(&ids);
        if let Some(gone) = self.runner_gone() {
            self.offer_scancel(gone, jobs);
            return;
        }
        let mut lines = vec![
            "Everything in flight stops, and the run ends with error.json, as with".to_string(),
            "Ctrl-C on a run in the foreground.".to_string(),
        ];
        if !jobs.is_empty() {
            lines.push(format!("Its {} Slurm jobs are cancelled.", jobs.len()));
        }
        lines.push(String::new());
        lines.push("Type yes and press Enter to cancel the run.".to_string());
        self.modal = Some(Modal::Typed {
            title: format!("Cancel the run {}?", self.model.name),
            lines,
            input: String::new(),
            action: Action::CancelRun,
        });
    }

    fn live_jobs(&self, ids: &[String]) -> Vec<String> {
        let mut jobs: Vec<String> = self
            .model
            .calls
            .iter()
            .filter(|c| {
                c.state.active()
                    && ids
                        .iter()
                        .any(|id| &c.id == id || c.id.starts_with(&format!("{id}/")))
            })
            .filter_map(|c| c.job.clone())
            .collect();
        jobs.sort_by(|a, b| natural_cmp(a, b));
        jobs.dedup();
        jobs
    }

    fn cluster(&self) -> Option<String> {
        self.model.calls.iter().find_map(|c| c.cluster.clone())
    }

    fn offer_scancel(&mut self, gone: String, jobs: Vec<String>) {
        if jobs.is_empty() {
            self.modal = Some(Modal::Confirm {
                title: "The runner has gone".into(),
                lines: vec![
                    gone,
                    "Nothing it started is still known to be running.".into(),
                    "Press Esc.".into(),
                ],
                action: Action::Scancel {
                    jobs,
                    cluster: None,
                },
            });
            return;
        }
        let argv = control::scancel_command(&jobs, self.cluster().as_deref());
        self.modal = Some(Modal::Confirm {
            title: "Cancel the orphaned Slurm jobs?".into(),
            lines: vec![
                gone,
                "Nobody will pick up a cancel request, but its Slurm jobs may still".into(),
                "be queued or running. This runs:".into(),
                elide(&argv.join(" "), 66),
            ],
            action: Action::Scancel {
                jobs,
                cluster: self.cluster(),
            },
        });
    }

    fn act(&mut self, action: Action) {
        // (the run may have ended while the question was up; a request then
        // would wait in its directory for nobody)
        if !matches!(action, Action::Scancel { .. }) && self.model.finished.is_some() {
            self.say("the run has finished");
            return;
        }
        match action {
            Action::CancelCalls(ids) => {
                let mut sent = 0;
                for id in &ids {
                    match control::request_cancel(&self.model.dir, Some(id)) {
                        Ok(_) => sent += 1,
                        Err(e) => {
                            self.say(format!("couldn't write the request: {e}"));
                            return;
                        }
                    }
                }
                self.say(format!(
                    "asked the runner to cancel {}; it checks about once a second",
                    if sent == 1 {
                        ids[0].clone()
                    } else {
                        format!("{sent} calls")
                    }
                ));
            }
            Action::CancelRun => match control::request_cancel(&self.model.dir, None) {
                Ok(_) => self.say("asked the runner to cancel the run"),
                Err(e) => self.say(format!("couldn't write the request: {e}")),
            },
            Action::Scancel { jobs, cluster } => {
                if jobs.is_empty() {
                    return;
                }
                match control::scancel(&jobs, cluster.as_deref()) {
                    Ok(_) => self.say(format!("cancelled {} Slurm jobs", jobs.len())),
                    Err(e) => self.say(e),
                }
            }
        }
    }
}

/// The command that reruns a call's task on its own, with its inputs.
pub fn rerun(run_dir: &str, c: &super::model::Call) -> Option<String> {
    let source = c.source.as_deref()?;
    if c.callee.is_empty() || c.subworkflow {
        return None;
    }
    let inputs = logs::path_of(run_dir, Some(&c.id), "inputs.json");
    Some(format!(
        "ugc-wdl run {} --task {} -i {}",
        shell_word(source),
        c.callee,
        shell_word(&inputs)
    ))
}

fn shell_word(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

fn state_rank(s: State) -> u8 {
    match s {
        State::Failed => 0,
        State::Retrying => 1,
        State::Running => 2,
        State::Pending => 3,
        State::Queued => 4,
        State::Waiting => 5,
        State::Cancelled => 6,
        State::Unknown => 7,
        State::Done => 8,
        State::Cached => 9,
    }
}

/// `HH:MM:SS`, or with days, `Nd HH:MM:SS`.
pub fn duration(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    let (d, h, m, s) = (s / 86400, s / 3600 % 24, s / 60 % 60, s % 60);
    if d > 0 {
        format!("{d}d {h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

/// `text`, shortened in the middle to at most `width` characters.
pub fn elide(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n <= width || width < 5 {
        return text.chars().take(width.max(n.min(width))).collect();
    }
    let head = (width - 1) / 2;
    let tail = width - 1 - head;
    let chars: Vec<char> = text.chars().collect();
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(&chars[n - tail..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::model::tests::{GERMLINE, ev, model_of};

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn code(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn labels(app: &App) -> Vec<String> {
        app.rows()
            .iter()
            .map(|r| {
                let label = match &r.kind {
                    RowKind::Call(i) => app.model.calls[*i].id.clone(),
                    RowKind::Group(g) => format!("{} x{}", g.name, g.members.len()),
                    RowKind::Waiting(p) => format!("({})", p.name),
                };
                format!("{}{label}", "  ".repeat(r.depth))
            })
            .collect()
    }

    #[test]
    fn scatters_fold_and_unfold() {
        let mut app = App::new(model_of(GERMLINE), false, 125.0);
        assert_eq!(
            labels(&app),
            ["call-Preprocess", "HaplotypeCaller x3", "(GatherVcfs)"]
        );
        app.key(code(KeyCode::Down));
        app.key(key(' '));
        assert_eq!(
            labels(&app),
            [
                "call-Preprocess",
                "HaplotypeCaller x3",
                "  call-HaplotypeCaller-0",
                "  call-HaplotypeCaller-2",
                "  call-HaplotypeCaller-10",
                "(GatherVcfs)"
            ]
        );
        // a scatter stands for its failed call
        assert_eq!(app.focus().as_deref(), Some("call-HaplotypeCaller-10"));
        app.key(key('f'));
        assert_eq!(labels(&app), ["call-HaplotypeCaller-10"]);
        app.key(code(KeyCode::Esc));
        app.key(key('/'));
        for c in "-2".chars() {
            app.key(key(c));
        }
        assert_eq!(labels(&app), ["call-HaplotypeCaller-2"]);
        app.key(code(KeyCode::Enter));
        assert_eq!(app.typing, None);
        assert_eq!(app.search, "-2");
    }

    #[test]
    fn subworkflows_open_unless_scattered() {
        let app = App::new(
            model_of(&[
                r#"{"time": 1.0, "kind": "run_start", "name": "w", "host": "h", "pid": 1}"#,
                r#"{"time": 1.0, "kind": "call", "call": "call-one", "state": "RUNNING", "name": "one", "callee": "s", "subworkflow": true}"#,
                r#"{"time": 1.0, "kind": "call", "call": "call-one/call-t", "state": "QUEUED", "name": "t"}"#,
                r#"{"time": 1.0, "kind": "call", "call": "call-many-0", "state": "RUNNING", "name": "many", "callee": "s", "subworkflow": true}"#,
                r#"{"time": 1.0, "kind": "call", "call": "call-many-0/call-t", "state": "QUEUED", "name": "t"}"#,
                r#"{"time": 1.0, "kind": "call", "call": "call-many-1", "state": "RUNNING", "name": "many", "callee": "s", "subworkflow": true}"#,
            ]),
            false,
            2.0,
        );
        assert_eq!(labels(&app), ["call-one", "  call-one/call-t", "many x2"]);
    }

    /// A failed run opens with the cursor on the task that failed, not on a
    /// call before it in the list that was cancelled, nor on the workflow
    /// call the task is within.
    #[test]
    fn a_failed_run_opens_on_the_failed_task() {
        let mut model = model_of(GERMLINE);
        for e in [
            r#"{"seq": 30, "time": 126.0, "kind": "call", "call": "call-Preprocess", "state": "CANCELLED"}"#,
            r#"{"seq": 31, "time": 126.0, "kind": "call", "call": "call-sub", "state": "FAILED", "name": "sub", "callee": "sub", "subworkflow": true}"#,
            r#"{"seq": 32, "time": 126.0, "kind": "call", "call": "call-sub/call-t", "state": "FAILED", "name": "t", "callee": "t"}"#,
            r#"{"seq": 33, "time": 127.0, "kind": "run_finished", "outcome": "failed", "error": "CommandFailed", "message": "x"}"#,
        ] {
            model.apply(&ev(e));
        }
        let mut app = App::new(model, false, 128.0);
        app.start_on_failures();
        assert_eq!(app.filter, Filter::Failed);
        let rows = app.rows();
        let id = |row: &Row| match row.kind {
            RowKind::Call(i) => app.model.calls[i].id.clone(),
            _ => String::new(),
        };
        assert_eq!(id(&rows[0]), "call-Preprocess");
        assert_eq!(id(&rows[app.calls.at]), "call-HaplotypeCaller-10");
        // (Enter then shows that task)
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(&app.modal, Some(Modal::Details(id)) if id == "call-HaplotypeCaller-10"));

        // With no task among the failed, the first failed call.
        let mut model = model_of(GERMLINE);
        for c in &mut model.calls {
            if c.id == "call-HaplotypeCaller-10" {
                c.subworkflow = true;
            }
        }
        model.apply(&ev(
            r#"{"seq": 33, "time": 127.0, "kind": "run_finished", "outcome": "failed", "error": "CommandFailed", "message": "x"}"#,
        ));
        let mut app = App::new(model, false, 128.0);
        app.start_on_failures();
        let rows = app.rows();
        assert!(
            matches!(rows[app.calls.at].kind, RowKind::Call(i) if app.model.calls[i].id == "call-HaplotypeCaller-10")
        );
    }

    #[test]
    fn cancelling_a_call_asks_then_writes_a_request() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-tui-app-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        let mut model = model_of(GERMLINE);
        model.dir = dir.to_str().unwrap().to_string();
        model.host = "elsewhere".into();
        let mut app = App::new(model, false, 125.0);
        // the done call
        app.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(app.modal.is_none());
        assert!(app.flash.as_ref().unwrap().0.contains("isn't running"));
        // the scatter: its running and pending calls
        app.key(code(KeyCode::Down));
        app.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        let Some(Modal::Confirm {
            title,
            lines,
            action,
        }) = app.modal.clone()
        else {
            panic!("{:?}", app.modal);
        };
        assert_eq!(title, "Cancel 2 calls?");
        assert_eq!(lines[0], "The runner stops them: scancel 812240 812241");
        assert!(lines[2].contains("fail_fast is on"));
        assert_eq!(
            action,
            Action::CancelCalls(vec![
                "call-HaplotypeCaller-0".into(),
                "call-HaplotypeCaller-2".into()
            ])
        );
        app.key(key('y'));
        let control = dir.join(".ugc/control");
        let written: Vec<String> = std::fs::read_dir(&control)
            .unwrap()
            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .collect();
        assert_eq!(written.len(), 2);
        assert!(
            written
                .iter()
                .any(|t| t.contains("\"call\": \"call-HaplotypeCaller-2\""))
        );
        // the whole run, typing yes
        app.key(key('X'));
        assert!(matches!(app.modal, Some(Modal::Typed { .. })));
        for c in "yes".chars() {
            app.key(key(c));
        }
        app.key(code(KeyCode::Enter));
        assert_eq!(std::fs::read_dir(&control).unwrap().count(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_silent_runner_gets_scancel_offered() {
        let mut model = model_of(GERMLINE);
        model.host = "elsewhere".into();
        let mut app = App::new(model, false, 500.0);
        app.key(key('X'));
        let Some(Modal::Confirm { lines, action, .. }) = app.modal.clone() else {
            panic!("{:?}", app.modal);
        };
        assert!(
            lines[0].contains("hasn't been heard from for 00:06:19"),
            "{lines:?}"
        );
        assert_eq!(lines[3], "scancel 812240 812241");
        assert_eq!(
            action,
            Action::Scancel {
                jobs: vec!["812240".into(), "812241".into()],
                cluster: None
            }
        );
        app.key(code(KeyCode::Esc));
        assert!(app.modal.is_none());
    }

    /// The run ends while the question is up: no request is left for nobody.
    #[test]
    fn a_run_that_ends_before_the_answer() {
        let dir = std::env::temp_dir().join(format!(
            "ugc-tui-late-{}",
            ugc_wdl_core::runtime::fs::unique_suffix()
        ));
        let control = dir.join(".ugc/control");
        std::fs::create_dir_all(&control).unwrap();
        let mut model = model_of(GERMLINE);
        model.dir = dir.to_str().unwrap().to_string();
        let mut app = App::new(model, false, 121.0);
        app.key(key('X'));
        assert!(matches!(app.modal, Some(Modal::Typed { .. })));
        app.model
            .apply(&ev(r#"{"time": 130.0, "kind": "run_finished"}"#));
        for c in "yes".chars() {
            app.key(key(c));
        }
        app.key(code(KeyCode::Enter));
        assert_eq!(app.flash.as_ref().unwrap().0, "the run has finished");
        assert_eq!(std::fs::read_dir(&control).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finished_runs_cant_be_cancelled() {
        let mut model = model_of(GERMLINE);
        model.apply(&ev(
            r#"{"time": 130.0, "kind": "run_finished", "error": "CommandFailed"}"#,
        ));
        let mut app = App::new(model, false, 131.0);
        app.key(key('X'));
        assert!(app.modal.is_none());
        assert_eq!(app.flash.as_ref().unwrap().0, "the run has finished");
    }

    #[test]
    fn grid_cursor_stays_on_the_shards() {
        let mut app = App::new(model_of(GERMLINE), false, 125.0);
        app.key(code(KeyCode::Down));
        app.key(key('g'));
        app.key(code(KeyCode::Right));
        app.key(code(KeyCode::Right));
        app.key(code(KeyCode::Right));
        let Some(Modal::Grid { cursor, .. }) = &app.modal else {
            panic!();
        };
        assert_eq!(*cursor, 2);
        app.key(code(KeyCode::Enter));
        assert!(matches!(&app.modal, Some(Modal::Details(id)) if id == "call-HaplotypeCaller-10"));
    }

    #[test]
    fn durations_and_elision() {
        assert_eq!(duration(3725.4), "01:02:05");
        assert_eq!(duration(90061.0), "1d 01:01:01");
        assert_eq!(elide("abcdefghij", 7), "abc…hij");
        assert_eq!(elide("abc", 7), "abc");
    }
}
