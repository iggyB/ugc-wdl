//! `ugc-wdl report` (and `run --report`): a run's timeline and what its
//! tasks used, from its event stream (`.ugc/events.jsonl`), as one
//! self-contained HTML page (`report.html`) and a table with a row for each
//! attempt of each task (`trace.tsv`), in the run directory.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use ugc_wdl_core::runtime::fs::{LocalTime, write_atomic};
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;

use crate::cli::ReportArgs;

/// One attempt of a task (or a call the call cache answered).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Attempt {
    /// The call's run directory, relative to the run's.
    pub call: String,
    /// The task's name.
    pub task: String,
    /// 0 for a cached call.
    pub attempt: i64,
    /// When it was ready to run: when the call was queued, or when the
    /// attempt before it ended.
    pub queued: Option<f64>,
    pub start: Option<f64>,
    pub end: Option<f64>,
    /// RUNNING (not ended yet), DONE, FAILED, CANCELLED, RETRIED or CACHED.
    pub state: String,
    pub wall_seconds: Option<f64>,
    pub cpu_seconds: Option<f64>,
    pub peak_memory_bytes: Option<i64>,
    /// How the usage was measured.
    pub source: String,
    pub cpu_requested: Option<i64>,
    pub memory_requested: Option<i64>,
    pub slurm_job: Option<String>,
    pub nodes: Option<String>,
}

impl Attempt {
    /// The wall time: measured, or from the events.
    pub fn wall(&self) -> Option<f64> {
        self.wall_seconds.or_else(|| match (self.start, self.end) {
            (Some(s), Some(e)) if self.state != "CACHED" => Some((e - s).max(0.0)),
            _ => None,
        })
    }

    pub fn wait(&self) -> Option<f64> {
        match (self.queued, self.start) {
            (Some(q), Some(s)) => Some((s - q).max(0.0)),
            _ => None,
        }
    }

    /// CPU time as a percentage of the wall time (over 100 for several CPUs).
    pub fn cpu_percent(&self) -> Option<f64> {
        match (self.cpu_seconds, self.wall()) {
            (Some(c), Some(w)) if w > 0.0 => Some(100.0 * c / w),
            _ => None,
        }
    }
}

/// A run, as its event stream tells it.
#[derive(Debug, Clone, Default)]
pub struct Run {
    pub name: String,
    pub dir: String,
    pub backend: String,
    pub host: String,
    pub start: f64,
    /// When it finished, or the last event's time if it hasn't.
    pub end: f64,
    pub finished: bool,
    /// DONE, FAILED, CANCELLED, or RUNNING.
    pub state: String,
    pub error: Option<String>,
    pub attempts: Vec<Attempt>,
}

fn get<'a>(obj: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    obj.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn num(v: Option<&Json>) -> Option<f64> {
    match v {
        Some(Json::Int(i)) => Some(*i as f64),
        Some(Json::Float(f)) => Some(*f),
        _ => None,
    }
}

fn int(v: Option<&Json>) -> Option<i64> {
    match v {
        Some(Json::Int(i)) => Some(*i),
        Some(Json::Float(f)) => Some(*f as i64),
        _ => None,
    }
}

fn string(v: Option<&Json>) -> Option<String> {
    match v {
        Some(Json::Str(s)) => Some(s.clone()),
        Some(Json::Int(i)) => Some(i.to_string()),
        _ => None,
    }
}

/// Read a run from the lines of its event stream.
pub fn parse(text: &str) -> Run {
    let mut run = Run {
        state: "RUNNING".into(),
        ..Run::default()
    };
    // calls: when queued, their task's name, and whether they're workflows
    let mut queued: HashMap<String, f64> = HashMap::new();
    let mut names: HashMap<String, String> = HashMap::new();
    let mut workflows: Vec<String> = Vec::new();
    // (call, attempt) -> index in run.attempts
    let mut index: HashMap<(String, i64), usize> = HashMap::new();
    // the latest attempt of each call
    let mut latest: HashMap<String, usize> = HashMap::new();
    let mut first = true;
    for line in text.lines() {
        let Ok(Json::Object(ev)) = Json::loads(line) else {
            continue;
        };
        let Some(time) = num(get(&ev, "time")) else {
            continue;
        };
        if first {
            run.start = time;
            first = false;
        }
        run.end = run.end.max(time);
        let kind = string(get(&ev, "kind")).unwrap_or_default();
        let call = string(get(&ev, "call"));
        match kind.as_str() {
            "run_start" => {
                run.start = time;
                run.name = string(get(&ev, "name")).unwrap_or_default();
                run.dir = string(get(&ev, "dir")).unwrap_or_default();
                run.backend = string(get(&ev, "backend")).unwrap_or_default();
                run.host = string(get(&ev, "host")).unwrap_or_default();
            }
            "run_finished" => {
                run.finished = true;
                run.end = time;
                run.state = string(get(&ev, "state")).unwrap_or_default();
                run.error = string(get(&ev, "message"));
            }
            "usage" => {
                let (Some(call), Some(n)) = (call, int(get(&ev, "attempt"))) else {
                    continue;
                };
                if let Some(&i) = index.get(&(call, n)) {
                    let a = &mut run.attempts[i];
                    a.wall_seconds = num(get(&ev, "wall_seconds"));
                    a.cpu_seconds = num(get(&ev, "cpu_seconds"));
                    a.peak_memory_bytes = int(get(&ev, "peak_memory_bytes"));
                    a.source = string(get(&ev, "source")).unwrap_or_default();
                    a.cpu_requested = int(get(&ev, "cpu"));
                    a.memory_requested = int(get(&ev, "memory_bytes"));
                }
            }
            "call" => {
                let Some(call) = call else { continue };
                if workflows.contains(&call) {
                    continue;
                }
                let state = string(get(&ev, "state")).unwrap_or_default();
                let attempt = int(get(&ev, "attempt"));
                let task = || {
                    names.get(&call).cloned().unwrap_or_else(|| {
                        let base = call.rsplit('/').next().unwrap_or(&call);
                        base.strip_prefix("call-").unwrap_or(base).to_string()
                    })
                };
                match state.as_str() {
                    "QUEUED" => {
                        if get(&ev, "subworkflow") == Some(&Json::Bool(true)) {
                            workflows.push(call);
                            continue;
                        }
                        queued.insert(call.clone(), time);
                        if let Some(name) = string(get(&ev, "callee")) {
                            names.insert(call, name);
                        }
                    }
                    "RUNNING" | "PENDING" => {
                        let Some(n) = attempt else { continue };
                        let key = (call.clone(), n);
                        let i = match index.get(&key) {
                            Some(&i) => i,
                            None => {
                                let q = match latest.get(&call) {
                                    Some(&prev) => run.attempts[prev].end,
                                    None => queued.get(&call).copied(),
                                };
                                run.attempts.push(Attempt {
                                    call: call.clone(),
                                    task: task(),
                                    attempt: n,
                                    queued: q,
                                    state: "RUNNING".into(),
                                    ..Attempt::default()
                                });
                                let i = run.attempts.len() - 1;
                                index.insert(key, i);
                                latest.insert(call.clone(), i);
                                i
                            }
                        };
                        let a = &mut run.attempts[i];
                        if let Some(job) = string(get(&ev, "job")) {
                            a.slurm_job = Some(job);
                        }
                        if state == "RUNNING" {
                            a.start.get_or_insert(time);
                            if let Some(nodes) = string(get(&ev, "nodes")) {
                                a.nodes = Some(nodes);
                            }
                        }
                    }
                    "CACHED" => {
                        let task = string(get(&ev, "callee")).unwrap_or_else(task);
                        run.attempts.push(Attempt {
                            call: call.clone(),
                            task,
                            attempt: 0,
                            queued: queued.get(&call).copied(),
                            start: Some(time),
                            end: Some(time),
                            state: "CACHED".into(),
                            ..Attempt::default()
                        });
                        latest.insert(call, run.attempts.len() - 1);
                    }
                    "RETRYING" | "DONE" | "FAILED" | "CANCELLED" => {
                        let i = match latest.get(&call) {
                            Some(&i) if run.attempts[i].end.is_none() => i,
                            // (failed before it ran)
                            _ if state != "DONE" && state != "RETRYING" => {
                                run.attempts.push(Attempt {
                                    call: call.clone(),
                                    task: task(),
                                    attempt: attempt.unwrap_or(1),
                                    queued: queued.get(&call).copied(),
                                    ..Attempt::default()
                                });
                                latest.insert(call.clone(), run.attempts.len() - 1);
                                run.attempts.len() - 1
                            }
                            _ => continue,
                        };
                        let a = &mut run.attempts[i];
                        a.end = Some(time);
                        a.state = if state == "RETRYING" {
                            "RETRIED".into()
                        } else {
                            state
                        };
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if !run.finished {
        run.state = "RUNNING".into();
    }
    run
}

/// Read the run in `dir`.
pub fn load(dir: &str) -> Result<Run, String> {
    let path = py::join(dir, ".ugc/events.jsonl");
    let text = fs::read_to_string(&path).map_err(|e| py::os_error(&e, &path))?;
    let mut run = parse(&text);
    if run.dir.is_empty() {
        run.dir = dir.to_string();
    }
    Ok(run)
}

// ---- formatting ----

fn clock(t: f64) -> String {
    LocalTime::at(ugc_wdl_core::runtime::fs::time_at(t)).log_format()
}

/// A duration such as `4.2s`, `3m 05s` or `2h 01m`.
pub fn duration(s: f64) -> String {
    if s < 60.0 {
        return if s < 10.0 {
            format!("{s:.1}s")
        } else {
            format!("{s:.0}s")
        };
    }
    let total = s.round() as i64;
    let (h, m, sec) = (total / 3600, total / 60 % 60, total % 60);
    if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m {sec:02}s")
    }
}

/// A size such as `512 MiB`.
pub fn bytes(n: i64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else if v < 10.0 {
        format!("{v:.1} {}", units[u])
    } else {
        format!("{v:.0} {}", units[u])
    }
}

fn opt<T>(v: Option<T>, f: impl Fn(T) -> String) -> String {
    v.map(f).unwrap_or_default()
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

// ---- trace.tsv ----

pub const TRACE_COLUMNS: [&str; 17] = [
    "call",
    "task",
    "attempt",
    "state",
    "queued",
    "start",
    "end",
    "wait_seconds",
    "wall_seconds",
    "cpu_seconds",
    "cpu_percent",
    "peak_memory_bytes",
    "cpu_requested",
    "memory_requested_bytes",
    "usage_source",
    "slurm_job",
    "nodes",
];

/// The trace: a header and a row for each attempt.
pub fn trace(run: &Run) -> String {
    let mut out = TRACE_COLUMNS.join("\t");
    out.push('\n');
    let f3 = |x: f64| format!("{x:.3}");
    for a in &run.attempts {
        let clean = |s: &str| s.replace(['\t', '\n'], " ");
        let row = [
            clean(&a.call),
            clean(&a.task),
            a.attempt.to_string(),
            a.state.clone(),
            opt(a.queued, clock),
            opt(a.start, clock),
            opt(a.end, clock),
            opt(a.wait(), f3),
            opt(a.wall(), f3),
            opt(a.cpu_seconds, f3),
            opt(a.cpu_percent(), |p| format!("{p:.1}")),
            opt(a.peak_memory_bytes, |b| b.to_string()),
            opt(a.cpu_requested, |c| c.to_string()),
            opt(a.memory_requested, |m| m.to_string()),
            a.source.clone(),
            a.slurm_job.clone().unwrap_or_default(),
            clean(&a.nodes.clone().unwrap_or_default()),
        ];
        out.push_str(&row.join("\t"));
        out.push('\n');
    }
    out
}

// ---- report.html ----

/// The tasks' figures, by task name.
#[derive(Debug, Default)]
struct TaskSummary {
    attempts: usize,
    done: usize,
    failed: usize,
    cached: usize,
    walls: Vec<f64>,
    cpu_percents: Vec<f64>,
    peak: Option<i64>,
    memory_requested: Option<i64>,
    cpu_requested: Option<i64>,
}

fn summarize(run: &Run) -> BTreeMap<String, TaskSummary> {
    let mut out: BTreeMap<String, TaskSummary> = BTreeMap::new();
    for a in &run.attempts {
        let s = out.entry(a.task.clone()).or_default();
        match a.state.as_str() {
            "CACHED" => {
                s.cached += 1;
                continue;
            }
            "DONE" => s.done += 1,
            "FAILED" | "RETRIED" => s.failed += 1,
            _ => {}
        }
        s.attempts += 1;
        if let Some(w) = a.wall() {
            s.walls.push(w);
        }
        if let Some(p) = a.cpu_percent() {
            s.cpu_percents.push(p);
        }
        if let Some(p) = a.peak_memory_bytes {
            s.peak = Some(s.peak.map_or(p, |q| q.max(p)));
        }
        s.memory_requested = s.memory_requested.max(a.memory_requested);
        s.cpu_requested = s.cpu_requested.max(a.cpu_requested);
    }
    out
}

fn median(v: &[f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut v = v.to_vec();
    v.sort_by(|a, b| a.total_cmp(b));
    Some(v[v.len() / 2])
}

fn state_class(state: &str) -> &'static str {
    match state {
        "DONE" => "done",
        "FAILED" => "failed",
        "CANCELLED" => "cancelled",
        "RETRIED" => "retried",
        "CACHED" => "cached",
        _ => "running",
    }
}

const STYLE: &str = r#"
:root{--bg:#fbfbfa;--fg:#1d1d1b;--muted:#6b6b66;--line:#e3e2de;--card:#ffffff;
--wait:#d9d8d3;--done:#2f6fb2;--failed:#c8433a;--cancelled:#b8861b;--retried:#d07a2d;--cached:#8f8f89;--running:#5a9e6f;--warn:#a8531a}
@media (prefers-color-scheme:dark){:root{--bg:#18181a;--fg:#ececea;--muted:#a1a19b;--line:#33332f;--card:#212123;
--wait:#3b3b38;--done:#5c97d6;--failed:#e0675e;--cancelled:#d3a640;--retried:#e59a55;--cached:#77776f;--running:#72b886;--warn:#e59a55}}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--fg);font:14px/1.45 system-ui,-apple-system,"Segoe UI",sans-serif}
main{max-width:1200px;margin:0 auto;padding:24px 16px 48px}
h1{font-size:22px;margin:0 0 4px}h2{font-size:16px;margin:32px 0 10px}
.sub{color:var(--muted);margin:0 0 16px;overflow-wrap:anywhere}
.tiles{display:grid;grid-template-columns:repeat(auto-fill,minmax(150px,1fr));gap:10px}
.tile{background:var(--card);border:1px solid var(--line);border-radius:8px;padding:10px 12px}
.tile b{display:block;font-size:20px;font-variant-numeric:tabular-nums}.tile span{color:var(--muted);font-size:12px}
.badge{display:inline-block;padding:1px 8px;border-radius:10px;font-size:12px;font-weight:600;color:#fff;background:var(--running)}
.badge.done{background:var(--done)}.badge.failed{background:var(--failed)}.badge.cancelled{background:var(--cancelled)}
.err{color:var(--failed);margin:8px 0 0;white-space:pre-wrap}
.wrap{overflow-x:auto;background:var(--card);border:1px solid var(--line);border-radius:8px}
table{border-collapse:collapse;width:100%;font-variant-numeric:tabular-nums}
th,td{padding:5px 10px;text-align:left;border-bottom:1px solid var(--line);white-space:nowrap}
th{font-weight:600;color:var(--muted);font-size:12px;cursor:pointer;user-select:none;position:sticky;top:0;background:var(--card)}
td.n,th.n{text-align:right}tr:last-child td{border-bottom:0}
.warn{color:var(--warn);font-weight:600}
.legend{display:flex;flex-wrap:wrap;gap:14px;color:var(--muted);font-size:12px;margin:0 0 8px}
.legend i{display:inline-block;width:12px;height:10px;border-radius:2px;margin-right:5px;vertical-align:-1px}
svg{display:block;width:100%;min-width:720px;height:auto}
svg text{fill:var(--muted);font-size:11px}
.bar-wait{fill:var(--wait)}.bar-done{fill:var(--done)}.bar-failed{fill:var(--failed)}.bar-cancelled{fill:var(--cancelled)}
.bar-retried{fill:var(--retried)}.bar-cached{fill:var(--cached)}.bar-running{fill:var(--running)}
.grid{stroke:var(--line)}
.note{color:var(--muted);font-size:12px;margin-top:8px}
"#;

const SCRIPT: &str = r#"
document.querySelectorAll("table.sort").forEach(function(t){
  t.querySelectorAll("th").forEach(function(th,i){
    th.addEventListener("click",function(){
      var asc=th.dataset.asc!=="1";th.dataset.asc=asc?"1":"0";
      var rows=Array.prototype.slice.call(t.tBodies[0].rows);
      rows.sort(function(a,b){
        var x=a.cells[i].dataset.v,y=b.cells[i].dataset.v;
        if(x===undefined){x=a.cells[i].textContent;y=b.cells[i].textContent;}
        var nx=parseFloat(x),ny=parseFloat(y);
        var c=(!isNaN(nx)&&!isNaN(ny))?nx-ny:String(x).localeCompare(String(y));
        return asc?c:-c;});
      rows.forEach(function(r){t.tBodies[0].appendChild(r);});
    });
  });
});
"#;

/// A table cell with a value to sort by.
fn cell(text: &str, sort: Option<f64>, numeric: bool) -> String {
    let class = if numeric { " class=\"n\"" } else { "" };
    match sort {
        Some(v) => format!("<td{class} data-v=\"{v}\">{}</td>", esc(text)),
        None if numeric => format!("<td{class} data-v=\"-1\">{}</td>", esc(text)),
        None => format!("<td{class}>{}</td>", esc(text)),
    }
}

fn timeline(run: &Run) -> String {
    let rows: Vec<&Attempt> = {
        let mut r: Vec<&Attempt> = run.attempts.iter().filter(|a| a.start.is_some()).collect();
        r.sort_by(|a, b| {
            a.start
                .unwrap_or(0.0)
                .total_cmp(&b.start.unwrap_or(0.0))
                .then(a.call.cmp(&b.call))
        });
        r
    };
    if rows.is_empty() {
        return "<p class=\"note\">No task ran.</p>".into();
    }
    let span = (run.end - run.start).max(0.001);
    let labels = rows.len() <= 150;
    let row_h: f64 = if labels {
        16.0
    } else {
        (1500.0 / rows.len() as f64).clamp(2.0, 8.0)
    };
    let gutter = if labels { 230.0 } else { 0.0 };
    let width = 1000.0;
    let plot = width - gutter - 10.0;
    let top = 20.0;
    let height = top + row_h * rows.len() as f64 + 4.0;
    let x = |t: f64| gutter + plot * ((t - run.start) / span).clamp(0.0, 1.0);
    let mut svg = format!(
        "<svg viewBox=\"0 0 {width} {height:.1}\" role=\"img\" aria-label=\"Timeline of the run's tasks\">"
    );
    // time axis: about 6 ticks at round intervals
    let steps = [
        1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1800.0, 3600.0, 7200.0,
        14400.0, 21600.0, 43200.0, 86400.0,
    ];
    let step = steps
        .iter()
        .copied()
        .find(|s| span / s <= 6.0)
        .unwrap_or(86400.0 * (span / 86400.0 / 6.0).ceil());
    let mut t = 0.0;
    while t <= span + 1e-9 {
        let px = x(run.start + t);
        let _ = write!(
            svg,
            "<line class=\"grid\" x1=\"{px:.1}\" x2=\"{px:.1}\" y1=\"{}\" y2=\"{height:.1}\"/>\
             <text x=\"{px:.1}\" y=\"12\" text-anchor=\"middle\">{}</text>",
            top - 4.0,
            if t == 0.0 { "0".into() } else { duration(t) }
        );
        t += step;
    }
    for (i, a) in rows.iter().enumerate() {
        let y = top + row_h * i as f64;
        let h = (row_h - if labels { 4.0 } else { 1.0 }).max(1.0);
        let label = if a.attempt > 1 {
            format!("{} (attempt {})", a.call, a.attempt)
        } else {
            a.call.clone()
        };
        let mut tip = format!("{label}\n{}", a.state.to_lowercase());
        if let Some(w) = a.wait() {
            let _ = write!(tip, "\nwaited {}", duration(w));
        }
        if let Some(w) = a.wall() {
            let _ = write!(tip, "\nran {}", duration(w));
        }
        if let Some(c) = a.cpu_seconds {
            let _ = write!(tip, "\nCPU {}", duration(c));
        }
        if let Some(m) = a.peak_memory_bytes {
            let _ = write!(tip, "\npeak memory {}", bytes(m));
        }
        let _ = write!(svg, "<g><title>{}</title>", esc(&tip));
        if labels {
            let short: String = if label.chars().count() > 34 {
                let tail: String = label
                    .chars()
                    .rev()
                    .take(33)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                format!("…{tail}")
            } else {
                label.clone()
            };
            let _ = write!(
                svg,
                "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"end\">{}</text>",
                gutter - 8.0,
                y + h - 2.0,
                esc(&short)
            );
        }
        let start = a.start.unwrap_or(run.start);
        let end = a.end.unwrap_or(run.end);
        if let Some(q) = a.queued {
            let (x0, x1) = (x(q), x(start));
            if x1 - x0 > 0.2 {
                let _ = write!(
                    svg,
                    "<rect class=\"bar-wait\" x=\"{x0:.1}\" y=\"{y:.1}\" width=\"{:.1}\" height=\"{h:.1}\"/>",
                    x1 - x0
                );
            }
        }
        let (x0, x1) = (x(start), x(end));
        let _ = write!(
            svg,
            "<rect class=\"bar-{}\" x=\"{x0:.1}\" y=\"{y:.1}\" width=\"{:.1}\" height=\"{h:.1}\" rx=\"1\"/></g>",
            state_class(&a.state),
            (x1 - x0).max(1.5)
        );
    }
    svg.push_str("</svg>");
    let legend = [
        ("wait", "waiting (queued, image, resources)"),
        ("done", "done"),
        ("running", "running"),
        ("retried", "failed, retried"),
        ("failed", "failed"),
        ("cancelled", "cancelled"),
        ("cached", "from the call cache"),
    ]
    .iter()
    .map(|(c, l)| format!("<span><i style=\"background:var(--{c})\"></i>{l}</span>"))
    .collect::<String>();
    let mut out = format!(
        "<div class=\"legend\">{legend}</div><div class=\"wrap\" style=\"padding:8px\">{svg}</div>"
    );
    if !labels {
        out.push_str(
            "<p class=\"note\">Hover over a bar for its call; the table below lists them all.</p>",
        );
    }
    out
}

/// The report page.
pub fn html(run: &Run) -> String {
    let summary = summarize(run);
    let ran: Vec<&Attempt> = run
        .attempts
        .iter()
        .filter(|a| a.state != "CACHED")
        .collect();
    let calls_done = run.attempts.iter().filter(|a| a.state == "DONE").count();
    let cached = run.attempts.len() - ran.len();
    let failed = run.attempts.iter().filter(|a| a.state == "FAILED").count();
    let retried = run.attempts.iter().filter(|a| a.state == "RETRIED").count();
    let cpu_total: f64 = ran.iter().filter_map(|a| a.cpu_seconds).sum();
    let wall_total: f64 = ran.iter().filter_map(|a| a.wall()).sum();
    let peak = ran.iter().filter_map(|a| a.peak_memory_bytes).max();
    let measured = ran.iter().any(|a| !a.source.is_empty());
    let title = if run.name.is_empty() {
        "run".to_string()
    } else {
        run.name.clone()
    };

    let mut out = String::new();
    let _ = write!(
        out,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{} · ugc-wdl report</title><style>{STYLE}</style></head><body><main>",
        esc(&title)
    );
    let _ = write!(
        out,
        "<h1>{} <span class=\"badge {}\">{}</span></h1><p class=\"sub\">{}",
        esc(&title),
        state_class(&run.state),
        esc(&run.state.to_lowercase()),
        esc(&run.dir)
    );
    if !run.backend.is_empty() {
        let _ = write!(out, " · {} backend", esc(&run.backend));
    }
    if !run.host.is_empty() {
        let _ = write!(out, " · on {}", esc(&run.host));
    }
    let _ = write!(
        out,
        " · started {}{}</p>",
        esc(&clock(run.start)),
        if run.finished {
            String::new()
        } else {
            " · still running when this report was made".into()
        }
    );
    if let Some(e) = &run.error {
        let _ = write!(out, "<p class=\"err\">{}</p>", esc(e));
    }
    let tile = |v: String, l: &str| {
        format!(
            "<div class=\"tile\"><b>{}</b><span>{l}</span></div>",
            esc(&v)
        )
    };
    out.push_str("<div class=\"tiles\" style=\"margin-top:16px\">");
    out.push_str(&tile(duration(run.end - run.start), "wall time"));
    out.push_str(&tile(calls_done.to_string(), "tasks done"));
    out.push_str(&tile(cached.to_string(), "from the call cache"));
    out.push_str(&tile(
        format!("{failed} / {retried}"),
        "failed / retried attempts",
    ));
    if measured {
        out.push_str(&tile(duration(cpu_total), "CPU time, all tasks"));
        out.push_str(&tile(opt(peak, bytes), "largest peak memory"));
    } else {
        out.push_str(&tile(duration(wall_total), "task time, all tasks"));
    }
    out.push_str("</div>");

    out.push_str("<h2>Timeline</h2>");
    out.push_str(&timeline(run));

    out.push_str("<h2>Resources by task</h2><div class=\"wrap\"><table class=\"sort\"><thead><tr>\
        <th>task</th><th class=\"n\">attempts</th><th class=\"n\">failed</th><th class=\"n\">cached</th>\
        <th class=\"n\">median time</th><th class=\"n\">longest</th><th class=\"n\">median CPU</th>\
        <th class=\"n\">CPUs asked</th><th class=\"n\">peak memory</th><th class=\"n\">memory asked</th>\
        <th class=\"n\">peak / asked</th></tr></thead><tbody>");
    for (task, s) in &summary {
        let longest = s
            .walls
            .iter()
            .copied()
            .fold(None, |m: Option<f64>, w| Some(m.map_or(w, |m| m.max(w))));
        let ratio = match (s.peak, s.memory_requested) {
            (Some(p), Some(r)) if r > 0 => Some(100.0 * p as f64 / r as f64),
            _ => None,
        };
        let _ = write!(out, "<tr>{}", cell(task, None, false));
        out.push_str(&cell(
            &s.attempts.to_string(),
            Some(s.attempts as f64),
            true,
        ));
        out.push_str(&cell(&s.failed.to_string(), Some(s.failed as f64), true));
        out.push_str(&cell(&s.cached.to_string(), Some(s.cached as f64), true));
        out.push_str(&cell(
            &opt(median(&s.walls), duration),
            median(&s.walls),
            true,
        ));
        out.push_str(&cell(&opt(longest, duration), longest, true));
        let mc = median(&s.cpu_percents);
        out.push_str(&cell(&opt(mc, |p| format!("{p:.0}%")), mc, true));
        out.push_str(&cell(
            &opt(s.cpu_requested, |c| c.to_string()),
            s.cpu_requested.map(|c| c as f64),
            true,
        ));
        out.push_str(&cell(&opt(s.peak, bytes), s.peak.map(|p| p as f64), true));
        out.push_str(&cell(
            &opt(s.memory_requested, bytes),
            s.memory_requested.map(|p| p as f64),
            true,
        ));
        match ratio {
            Some(r) if r >= 90.0 => {
                let _ = write!(
                    out,
                    "<td class=\"n warn\" data-v=\"{r}\" title=\"close to (or over) what it asked for\">{r:.0}%</td>"
                );
            }
            _ => out.push_str(&cell(&opt(ratio, |r| format!("{r:.0}%")), ratio, true)),
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div>");
    out.push_str(
        "<p class=\"note\">CPU is CPU time as a share of wall time (200% = two CPUs busy). \
         Peak memory is the largest resident set of the task's processes (local, Singularity/Apptainer, udocker), \
         its container's cgroup peak, page cache included (Docker, Podman), or Slurm's MaxRSS (sacct). \
         Click a column to sort.</p>",
    );

    out.push_str("<h2>Attempts</h2><div class=\"wrap\"><table class=\"sort\"><thead><tr>\
        <th>call</th><th>task</th><th class=\"n\">attempt</th><th>state</th><th class=\"n\">start</th>\
        <th class=\"n\">waited</th><th class=\"n\">ran</th><th class=\"n\">CPU time</th><th class=\"n\">CPU</th>\
        <th class=\"n\">peak memory</th><th>where</th></tr></thead><tbody>");
    for a in &run.attempts {
        let rel = a.start.map(|s| s - run.start);
        let mut place = a.nodes.clone().unwrap_or_default();
        if let Some(j) = &a.slurm_job {
            place = if place.is_empty() {
                format!("job {j}")
            } else {
                format!("job {j} on {place}")
            };
        }
        let _ = write!(
            out,
            "<tr>{}{}",
            cell(&a.call, None, false),
            cell(&a.task, None, false)
        );
        out.push_str(&cell(&a.attempt.to_string(), Some(a.attempt as f64), true));
        out.push_str(&cell(&a.state.to_lowercase(), None, false));
        out.push_str(&cell(&opt(rel, |r| format!("+{}", duration(r))), rel, true));
        out.push_str(&cell(&opt(a.wait(), duration), a.wait(), true));
        out.push_str(&cell(&opt(a.wall(), duration), a.wall(), true));
        out.push_str(&cell(&opt(a.cpu_seconds, duration), a.cpu_seconds, true));
        out.push_str(&cell(
            &opt(a.cpu_percent(), |p| format!("{p:.0}%")),
            a.cpu_percent(),
            true,
        ));
        out.push_str(&cell(
            &opt(a.peak_memory_bytes, bytes),
            a.peak_memory_bytes.map(|p| p as f64),
            true,
        ));
        out.push_str(&cell(&place, None, false));
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div>");
    let _ = write!(
        out,
        "<p class=\"note\">Made by ugc-wdl {} from .ugc/events.jsonl; the same rows are in trace.tsv.</p>",
        crate::cli::VERSION
    );
    let _ = writeln!(out, "</main><script>{SCRIPT}</script></body></html>");
    out
}

/// Write `report.html` and `trace.tsv` for the run in `dir` (to `html` and
/// `tsv` if given), returning their paths.
pub fn write(
    dir: &str,
    html_path: Option<&str>,
    tsv_path: Option<&str>,
) -> Result<(String, String), String> {
    let run = load(dir)?;
    let html_path = html_path.map_or_else(|| py::join(dir, "report.html"), str::to_string);
    let tsv_path = tsv_path.map_or_else(|| py::join(dir, "trace.tsv"), str::to_string);
    write_atomic(&html(&run), &html_path, "").map_err(|e| py::os_error(&e, &html_path))?;
    write_atomic(&trace(&run), &tsv_path, "").map_err(|e| py::os_error(&e, &tsv_path))?;
    Ok((html_path, tsv_path))
}

/// The run directory to report on: `dir` itself if it's a run's, else the run
/// its `_LAST` points to (with no `dir`, in the current directory).
fn find_run(dir: Option<&str>) -> Result<String, String> {
    let d = dir.unwrap_or(".");
    if !Path::new(d).is_dir() {
        return Err(format!("no such directory: {d}"));
    }
    let has_events = |d: &str| Path::new(&py::join(d, ".ugc/events.jsonl")).is_file();
    if has_events(d) {
        return Ok(d.to_string());
    }
    let last = py::join(d, "_LAST");
    if let Ok(target) = fs::canonicalize(&last) {
        let target = target.to_string_lossy().into_owned();
        if has_events(&target) {
            return Ok(target);
        }
    }
    Err(match dir {
        Some(d) => format!(
            "{d} has no event stream (.ugc/events.jsonl) and no _LAST run with one; \
             runs started by miniwdl have none"
        ),
        None => "no _LAST run in the current directory; give a run directory".to_string(),
    })
}

pub fn report(args: &ReportArgs) -> ExitCode {
    let dir = args.dir.as_ref().map(|d| d.to_string_lossy().into_owned());
    let result = find_run(dir.as_deref()).and_then(|d| {
        write(
            &d,
            args.output.as_ref().map(|p| p.to_string_lossy()).as_deref(),
            args.trace.as_ref().map(|p| p.to_string_lossy()).as_deref(),
        )
    });
    match result {
        Ok((html, tsv)) => {
            println!("{html}");
            println!("{tsv}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("ugc-wdl report: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVENTS: &str = r#"{"seq": 1, "time": 100.0, "kind": "run_start", "name": "w", "dir": "/r", "host": "h", "pid": 1, "version": "0.1.0", "backend": "docker", "task_concurrency": 4}
{"seq": 2, "time": 100.0, "kind": "call", "call": "call-a", "state": "QUEUED", "name": "a", "callee": "t"}
{"seq": 3, "time": 100.0, "kind": "call", "call": "call-s", "state": "QUEUED", "name": "s", "callee": "sub", "subworkflow": true}
{"seq": 4, "time": 100.0, "kind": "call", "call": "call-s/call-b", "state": "CACHED", "name": "b", "callee": "u"}
{"seq": 5, "time": 101.0, "kind": "call", "call": "call-a", "state": "PENDING", "attempt": 1, "job": "7"}
{"seq": 6, "time": 102.0, "kind": "call", "call": "call-a", "state": "RUNNING", "attempt": 1, "job": "7", "nodes": "n1"}
{"seq": 7, "time": 104.0, "kind": "usage", "call": "call-a", "attempt": 1, "wall_seconds": 2.0, "cpu_seconds": 1.0, "peak_memory_bytes": 2048, "source": "sacct", "cpu": 1, "memory_bytes": 2000}
{"seq": 8, "time": 104.0, "kind": "call", "call": "call-a", "state": "RETRYING", "attempt": 1}
{"seq": 9, "time": 105.0, "kind": "call", "call": "call-a", "state": "RUNNING", "attempt": 2}
{"seq": 10, "time": 108.0, "kind": "call", "call": "call-a", "state": "DONE"}
{"seq": 11, "time": 108.0, "kind": "call", "call": "call-s", "state": "DONE"}
{"seq": 12, "time": 109.0, "kind": "run_finished", "state": "DONE"}
"#;

    #[test]
    fn reads_attempts() {
        let run = parse(EVENTS);
        assert!(run.finished);
        assert_eq!(run.state, "DONE");
        assert_eq!((run.start, run.end), (100.0, 109.0));
        let a: Vec<(&str, &str, i64, &str)> = run
            .attempts
            .iter()
            .map(|a| {
                (
                    a.call.as_str(),
                    a.task.as_str(),
                    a.attempt,
                    a.state.as_str(),
                )
            })
            .collect();
        assert_eq!(
            a,
            [
                ("call-s/call-b", "u", 0, "CACHED"),
                ("call-a", "t", 1, "RETRIED"),
                ("call-a", "t", 2, "DONE"),
            ]
        );
        let first = &run.attempts[1];
        assert_eq!(first.wait(), Some(2.0));
        assert_eq!(first.cpu_percent(), Some(50.0));
        assert_eq!(first.slurm_job.as_deref(), Some("7"));
        assert_eq!(first.nodes.as_deref(), Some("n1"));
        assert_eq!(first.memory_requested, Some(2000));
        let second = &run.attempts[2];
        assert_eq!(second.queued, Some(104.0));
        assert_eq!(second.wall(), Some(3.0));
        assert_eq!(second.peak_memory_bytes, None);
    }

    #[test]
    fn unfinished_and_failed_before_running() {
        let text = "{\"time\": 5.0, \"kind\": \"run_start\", \"name\": \"w\"}\n\
            {\"time\": 5.0, \"kind\": \"call\", \"call\": \"call-x\", \"state\": \"QUEUED\", \"callee\": \"x\"}\n\
            {\"time\": 6.0, \"kind\": \"call\", \"call\": \"call-x\", \"state\": \"FAILED\", \"error\": \"DownloadFailed\"}\n\
            not json\n";
        let run = parse(text);
        assert!(!run.finished);
        assert_eq!(run.state, "RUNNING");
        assert_eq!(run.attempts.len(), 1);
        assert_eq!(run.attempts[0].state, "FAILED");
        assert_eq!(run.attempts[0].start, None);
    }

    #[test]
    fn trace_and_html() {
        let run = parse(EVENTS);
        let t = trace(&run);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].split('\t').count(), TRACE_COLUMNS.len());
        let row: Vec<&str> = lines[2].split('\t').collect();
        assert_eq!(row[0], "call-a");
        assert_eq!(row[3], "RETRIED");
        assert_eq!(row[7], "2.000");
        assert_eq!(row[10], "50.0");
        assert_eq!(row[11], "2048");
        assert_eq!(row[15], "7");
        let page = html(&run);
        assert!(page.starts_with("<!doctype html>"));
        assert!(page.contains("call-s/call-b"));
        // peak 2048 of 2000 asked
        assert!(page.contains("class=\"n warn\""));
        assert!(!page.contains("<script src"));
    }

    #[test]
    fn formats() {
        assert_eq!(duration(4.25), "4.2s");
        assert_eq!(duration(42.0), "42s");
        assert_eq!(duration(185.0), "3m 05s");
        assert_eq!(duration(7260.0), "2h 01m");
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(300 << 20), "300 MiB");
        assert_eq!(esc("<a&\"b\">"), "&lt;a&amp;&quot;b&quot;&gt;");
    }
}
