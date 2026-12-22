//! `ugc-wdl tui`: a terminal viewer for a run, running or finished. It
//! follows the run's event stream (`.ugc/events.jsonl`) rather than talking to
//! the runner, so it can attach from another login node or after a dropped ssh
//! session; it cancels through the run's control directory (`.ugc/control/`).

mod app;
mod control;
mod logs;
mod model;
mod runs;
mod ui;

use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::{Child, ExitCode, ExitStatus};
use std::time::Duration;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ugc_wdl_lang::py;

use crate::cli::TuiArgs;
use app::App;
use model::Model;

/// How often the event stream (and the log shown) is checked for growth.
const REFRESH: f64 = 0.5;

pub fn tui(args: &TuiArgs) -> ExitCode {
    let given = args.dir.as_ref().map(|d| d.to_string_lossy().into_owned());
    let dir = match find_run(given.as_deref()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("ugc-wdl tui: {e}");
            return ExitCode::from(2);
        }
    };
    let color = !(args.no_color || std::env::var_os("NO_COLOR").is_some());
    if let Some(size) = &args.snapshot {
        return match snapshot(&dir, color, size, args.keys.as_deref().unwrap_or("")) {
            Ok(text) => {
                print!("{text}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("ugc-wdl tui: {e}");
                ExitCode::from(2)
            }
        };
    }
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        eprintln!("ugc-wdl tui: needs a terminal");
        return ExitCode::from(2);
    }
    match watch(&dir, color, None) {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ugc-wdl tui: {e}");
            ExitCode::from(1)
        }
    }
}

/// The run directory to show: `dir` itself if it's a run's, else the run its
/// `_LAST` points to (with no `dir`, in the current directory).
fn find_run(dir: Option<&str>) -> Result<String, String> {
    let d = dir.unwrap_or(".");
    if !Path::new(d).is_dir() {
        return Err(format!("no such directory: {d}"));
    }
    let is_run = |d: &str| {
        ["workflow.log", "task.log", ".ugc/events.jsonl"]
            .iter()
            .any(|f| Path::new(&py::join(d, f)).is_file())
    };
    if is_run(d) {
        // (`_LAST` itself is shown as the run it points to)
        return Ok(std::fs::canonicalize(d)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| py::abspath(d)));
    }
    let last = py::join(d, "_LAST");
    if let Ok(target) = std::fs::canonicalize(&last) {
        let target = target.to_string_lossy().into_owned();
        if is_run(&target) {
            return Ok(target);
        }
    }
    Err(match dir {
        Some(d) => format!("{d} isn't a run directory and has no _LAST run in it"),
        None => "no _LAST run in the current directory; give a run directory".to_string(),
    })
}

/// Watch the run in `dir` until the viewer is quit. With `runner`, the
/// runner `run --tui` started in the background: it's reaped once it exits,
/// and its exit status returned.
pub fn watch(dir: &str, color: bool, mut runner: Option<Child>) -> io::Result<Option<ExitStatus>> {
    let mut app = App::new(Model::open(dir), color, model::now());
    app.detached = runner.as_ref().map(|c| c.id() as i64);
    app.start_on_failures();
    let mut exited: Option<ExitStatus> = None;
    let mut terminal = ratatui::init();
    let result = (|| -> io::Result<()> {
        let mut refreshed = 0.0;
        loop {
            if let Some(child) = runner.as_mut()
                && exited.is_none()
            {
                exited = child.try_wait()?;
            }
            let now = model::now();
            if now - refreshed >= REFRESH {
                app.tick(now);
                refreshed = now;
            } else {
                app.now = now;
            }
            terminal.draw(|f| ui::draw(f, &mut app))?;
            if let Some(text) = app.clipboard.take() {
                copy_to_clipboard(&text)?;
            }
            if app.quit {
                return Ok(());
            }
            if event::poll(Duration::from_millis(250))? {
                // (handle everything waiting before drawing again)
                loop {
                    if let Event::Key(k) = event::read()?
                        && k.kind == KeyEventKind::Press
                    {
                        app.key(k);
                    }
                    if app.quit || !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
            }
        }
    })();
    ratatui::restore();
    result?;
    if let Some(child) = runner.as_mut()
        && exited.is_none()
    {
        exited = child.try_wait()?;
    }
    Ok(exited)
}

/// Draw one screen of `size` (`COLSxROWS`) after pressing `keys`, as text.
fn snapshot(dir: &str, color: bool, size: &str, keys: &str) -> Result<String, String> {
    let (w, h) = size
        .split_once('x')
        .and_then(|(w, h)| Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?)))
        .filter(|(w, h)| *w >= 20 && *h >= 12)
        .ok_or_else(|| format!("--snapshot wants COLSxROWS (at least 20x12), not {size}"))?;
    let keys = parse_keys(keys)?;
    let mut app = App::new(Model::open(dir), color, model::now());
    app.start_on_failures();
    // (a test terminal can't fail: its error type has no values)
    let Ok(mut terminal) = Terminal::new(TestBackend::new(w, h));
    let Ok(_) = terminal.draw(|f| ui::draw(f, &mut app));
    for k in keys {
        app.key(k);
        if app.quit {
            break;
        }
        let Ok(_) = terminal.draw(|f| ui::draw(f, &mut app));
    }
    Ok(if color {
        screen_ansi(terminal.backend())
    } else {
        screen_text(terminal.backend())
    })
}

/// The text on a test terminal's screen, a line per row.
pub(crate) fn screen_text(backend: &TestBackend) -> String {
    let buf = backend.buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        let mut line = String::new();
        for x in 0..buf.area.width {
            line.push_str(buf[(x, y)].symbol());
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// The screen with its colours and bold, dim, italic, underlined and reversed
/// text as ANSI escapes, a line per row (for the website's screenshots).
fn screen_ansi(backend: &TestBackend) -> String {
    use ratatui::style::{Color, Modifier, Style};
    fn color(c: Color, fg: bool) -> Option<String> {
        let base = if fg { 30 } else { 40 };
        Some(match c {
            Color::Reset => return None,
            Color::Black => format!("{base}"),
            Color::Red => format!("{}", base + 1),
            Color::Green => format!("{}", base + 2),
            Color::Yellow => format!("{}", base + 3),
            Color::Blue => format!("{}", base + 4),
            Color::Magenta => format!("{}", base + 5),
            Color::Cyan => format!("{}", base + 6),
            Color::Gray => format!("{}", base + 7),
            Color::DarkGray => format!("{}", base + 60),
            Color::LightRed => format!("{}", base + 61),
            Color::LightGreen => format!("{}", base + 62),
            Color::LightYellow => format!("{}", base + 63),
            Color::LightBlue => format!("{}", base + 64),
            Color::LightMagenta => format!("{}", base + 65),
            Color::LightCyan => format!("{}", base + 66),
            Color::White => format!("{}", base + 67),
            Color::Rgb(r, g, b) => format!("{};2;{r};{g};{b}", base + 8),
            Color::Indexed(i) => format!("{};5;{i}", base + 8),
        })
    }
    fn sgr(style: Style) -> String {
        let mut codes = vec!["0".to_string()];
        let m = style.add_modifier;
        for (flag, code) in [
            (Modifier::BOLD, "1"),
            (Modifier::DIM, "2"),
            (Modifier::ITALIC, "3"),
            (Modifier::UNDERLINED, "4"),
            (Modifier::REVERSED, "7"),
        ] {
            if m.contains(flag) {
                codes.push(code.to_string());
            }
        }
        codes.extend(style.fg.and_then(|c| color(c, true)));
        codes.extend(style.bg.and_then(|c| color(c, false)));
        format!("\x1b[{}m", codes.join(";"))
    }
    let buf = backend.buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        let mut last = String::new();
        for x in 0..buf.area.width {
            let cell = &buf[(x, y)];
            let code = sgr(cell.style());
            if code != last {
                out.push_str(&code);
                last = code;
            }
            out.push_str(cell.symbol());
        }
        out.push_str("\x1b[0m\n");
    }
    out
}

/// Keys written as text: characters as themselves, others in angle brackets
/// (`<Enter>`, `<Esc>`, `<Tab>`, `<S-Tab>`, `<Space>`, `<BS>`, `<Up>`, `<Down>`,
/// `<Left>`, `<Right>`, `<PgUp>`, `<PgDn>`, `<Home>`, `<End>`, `<lt>` for `<`,
/// and `<C-x>` with Ctrl).
fn parse_keys(text: &str) -> Result<Vec<KeyEvent>, String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c != '<' {
            out.push(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let end = rest
            .find('>')
            .ok_or_else(|| format!("unclosed < in keys: {rest}"))?;
        let name = &rest[1..end];
        rest = &rest[end + 1..];
        let (code, mods) = match name {
            "Enter" | "CR" => (KeyCode::Enter, KeyModifiers::NONE),
            "Esc" => (KeyCode::Esc, KeyModifiers::NONE),
            "Tab" => (KeyCode::Tab, KeyModifiers::NONE),
            "S-Tab" | "BackTab" => (KeyCode::BackTab, KeyModifiers::SHIFT),
            "Space" => (KeyCode::Char(' '), KeyModifiers::NONE),
            "BS" => (KeyCode::Backspace, KeyModifiers::NONE),
            "Up" => (KeyCode::Up, KeyModifiers::NONE),
            "Down" => (KeyCode::Down, KeyModifiers::NONE),
            "Left" => (KeyCode::Left, KeyModifiers::NONE),
            "Right" => (KeyCode::Right, KeyModifiers::NONE),
            "PgUp" => (KeyCode::PageUp, KeyModifiers::NONE),
            "PgDn" => (KeyCode::PageDown, KeyModifiers::NONE),
            "Home" => (KeyCode::Home, KeyModifiers::NONE),
            "End" => (KeyCode::End, KeyModifiers::NONE),
            "lt" => (KeyCode::Char('<'), KeyModifiers::NONE),
            n if n.len() == 3 && n.starts_with("C-") => (
                KeyCode::Char(n.chars().nth(2).unwrap_or(' ')),
                KeyModifiers::CONTROL,
            ),
            n => return Err(format!("unknown key <{n}>")),
        };
        out.push(KeyEvent::new(code, mods));
    }
    Ok(out)
}

/// Put text on the terminal's clipboard with an OSC 52 sequence, which most
/// terminals (and tmux, with `set-clipboard on`) pass along, over ssh too.
fn copy_to_clipboard(text: &str) -> io::Result<()> {
    let mut out = io::stdout();
    write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()))?;
    out.flush()
}

fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_from_text() {
        let keys = parse_keys("j<Enter><C-d>y<lt>").unwrap();
        let codes: Vec<(KeyCode, KeyModifiers)> =
            keys.iter().map(|k| (k.code, k.modifiers)).collect();
        assert_eq!(
            codes,
            [
                (KeyCode::Char('j'), KeyModifiers::NONE),
                (KeyCode::Enter, KeyModifiers::NONE),
                (KeyCode::Char('d'), KeyModifiers::CONTROL),
                (KeyCode::Char('y'), KeyModifiers::NONE),
                (KeyCode::Char('<'), KeyModifiers::NONE),
            ]
        );
        assert!(parse_keys("<Nope>").is_err());
        assert!(parse_keys("<Enter").is_err());
    }

    #[test]
    fn base64_encoding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"/runs/x"), "L3J1bnMveA==");
    }
}
