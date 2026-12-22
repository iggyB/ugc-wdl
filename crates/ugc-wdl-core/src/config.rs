//! Runtime configuration, compatible with miniwdl's `miniwdl.cfg`.
//!
//! Options are identified by section and key and resolved in miniwdl's order:
//!
//! 1. programmatic overrides (from command-line flags),
//! 2. environment variables `MINIWDL__SECTION__KEY`,
//! 3. one configuration file: the one given explicitly, else the first that exists
//!    among `MINIWDL_CFG` (colon-separated), `$XDG_CONFIG_HOME/miniwdl.cfg` and
//!    `$XDG_CONFIG_DIRS/*/miniwdl.cfg`,
//! 4. the built-in defaults in `default.cfg`.
//!
//! Files are parsed like Python's `configparser` (the subset miniwdl relies on:
//! `=` or `:` delimiters, indented continuation lines, `#`/`;` comments,
//! `%(key)s` interpolation). Values are then stripped of one pair of surrounding
//! quotes and have `$VAR`, `${VAR}` and `~` expanded, as miniwdl does.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

const DEFAULT_CFG: &str = include_str!("default.cfg");

/// Options whose values are never environment-expanded (as in miniwdl).
const NO_EXPAND: &[(&str, &str)] = &[("task_runtime", "placeholder_regex")];

/// Maximum depth of `%(key)s` interpolation, matching `configparser`.
const MAX_INTERPOLATION_DEPTH: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Parse {
        source: String,
        line: usize,
        message: String,
    },
    Io {
        path: PathBuf,
        message: String,
    },
    Missing {
        section: String,
        key: String,
    },
    Invalid {
        section: String,
        key: String,
        expected: &'static str,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Parse {
                source,
                line,
                message,
            } => write!(f, "{source}, line {line}: {message}"),
            ConfigError::Io { path, message } => write!(f, "{}: {message}", path.display()),
            ConfigError::Missing { section, key } => {
                write!(f, "missing config option [{section}] {key}")
            }
            ConfigError::Invalid {
                section,
                key,
                expected,
            } => write!(
                f,
                "configuration option [{section}] {key} should be {expected}"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

/// A snapshot of the environment variables configuration depends on.
#[derive(Debug, Clone, Default)]
pub struct Env(BTreeMap<String, String>);

/// The process's environment variables. A name or value that isn't UTF-8 has
/// its other bytes replaced (`std::env::vars` would panic on it), since any
/// variable may be set to anything and few of them matter here.
pub fn process_env() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os().map(|(name, value)| {
        (
            name.to_string_lossy().into_owned(),
            value.to_string_lossy().into_owned(),
        )
    })
}

impl Env {
    pub fn from_process() -> Self {
        Env(process_env().collect())
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// The sections and keys that variables named `MINIWDL__SECTION__KEY`
    /// set.
    fn options(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.0.keys().filter_map(|name| {
            let (section, key) = name.strip_prefix("MINIWDL__")?.split_once("__")?;
            (!section.is_empty() && !key.is_empty() && !key.contains("__"))
                .then(|| (section.to_lowercase(), key.to_lowercase()))
        })
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for Env {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Env(iter
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect())
    }
}

type Section = BTreeMap<String, String>;

/// A parsed INI document: lowercased section -> lowercased key -> raw value.
#[derive(Debug, Clone, Default)]
struct Ini {
    sections: BTreeMap<String, Section>,
}

impl Ini {
    fn parse(text: &str, source: &str) -> Result<Ini, ConfigError> {
        let err = |line: usize, message: &str| ConfigError::Parse {
            source: source.to_string(),
            line,
            message: message.to_string(),
        };
        let mut ini = Ini::default();
        let mut section: Option<String> = None;
        let mut key: Option<String> = None;
        let mut blank_lines = 0usize;

        for (idx, raw) in text.lines().enumerate() {
            let lineno = idx + 1;
            let line = raw.trim_end_matches('\r');
            let trimmed = line.trim();
            if trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if trimmed.is_empty() {
                blank_lines += 1;
                continue;
            }
            let indented = line.starts_with(|c: char| c.is_whitespace());
            if indented && let (Some(s), Some(k)) = (&section, &key) {
                let value = ini.sections.get_mut(s).and_then(|m| m.get_mut(k)).unwrap();
                for _ in 0..blank_lines {
                    value.push('\n');
                }
                value.push('\n');
                value.push_str(trimmed);
                blank_lines = 0;
                continue;
            }
            blank_lines = 0;
            if let Some(rest) = trimmed.strip_prefix('[') {
                let name = rest
                    .strip_suffix(']')
                    .ok_or_else(|| err(lineno, "malformed section header"))?;
                let name = name.trim().to_lowercase();
                ini.sections.entry(name.clone()).or_default();
                section = Some(name);
                key = None;
                continue;
            }
            let Some(s) = &section else {
                return Err(err(lineno, "option outside of any [section]"));
            };
            let Some(pos) = trimmed.find(['=', ':']) else {
                return Err(err(lineno, "expected `key = value`"));
            };
            let k = trimmed[..pos].trim().to_lowercase();
            if k.is_empty() {
                return Err(err(lineno, "empty option name"));
            }
            let v = trimmed[pos + 1..].trim().to_string();
            ini.sections.get_mut(s).unwrap().insert(k.clone(), v);
            key = Some(k);
        }
        Ok(ini)
    }

    fn raw(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .get(section)
            .and_then(|m| m.get(key))
            .or_else(|| self.sections.get("default").and_then(|m| m.get(key)))
            .map(String::as_str)
    }

    fn has_section(&self, section: &str) -> bool {
        self.sections.contains_key(section)
    }

    fn keys(&self) -> impl Iterator<Item = (&str, &str)> {
        self.sections
            .iter()
            .filter(|(s, _)| s.as_str() != "default")
            .flat_map(|(s, m)| m.keys().map(move |k| (s.as_str(), k.as_str())))
    }

    /// Value with `configparser`'s basic interpolation applied.
    fn get(&self, section: &str, key: &str) -> Option<Result<String, String>> {
        self.raw(section, key)
            .map(|raw| self.interpolate(section, raw, MAX_INTERPOLATION_DEPTH))
    }

    fn interpolate(&self, section: &str, raw: &str, depth: usize) -> Result<String, String> {
        if !raw.contains('%') {
            return Ok(raw.to_string());
        }
        if depth == 0 {
            return Err("interpolation too deeply nested".into());
        }
        let mut out = String::with_capacity(raw.len());
        let mut rest = raw;
        while let Some(pos) = rest.find('%') {
            out.push_str(&rest[..pos]);
            rest = &rest[pos + 1..];
            if let Some(after) = rest.strip_prefix('%') {
                out.push('%');
                rest = after;
            } else if let Some(after) = rest.strip_prefix('(') {
                let end = after
                    .find(")s")
                    .ok_or("bad interpolation syntax, use `%%` for a literal `%`")?;
                let name = after[..end].to_lowercase();
                let value = self
                    .raw(section, &name)
                    .ok_or_else(|| format!("interpolation references missing option `{name}`"))?;
                out.push_str(&self.interpolate(section, value, depth - 1)?);
                rest = &after[end + 2..];
            } else {
                return Err("bad interpolation syntax, use `%%` for a literal `%`".into());
            }
        }
        out.push_str(rest);
        Ok(out)
    }
}

/// An option of the effective configuration, and where its value came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effective {
    pub section: String,
    pub key: String,
    pub value: String,
    /// `default`, the configuration file's path, an environment variable's
    /// name, or `command line`.
    pub source: String,
    /// The value from the next source down, if any.
    pub replaced: Option<String>,
}

/// Effective configuration: built-in defaults, at most one file, environment, overrides.
#[derive(Debug, Clone)]
pub struct Config {
    defaults: Ini,
    file: Ini,
    overrides: Ini,
    env: Env,
    /// The configuration file that was read, if any.
    pub cfg_filename: Option<PathBuf>,
}

impl Config {
    /// Load configuration like miniwdl's `Loader`.
    ///
    /// `explicit` is a file named on the command line (`--cfg`); when given, the
    /// `MINIWDL_CFG` and XDG search is skipped. A named file that does not exist is
    /// ignored, as in miniwdl.
    pub fn load(explicit: Option<&Path>, env: Env) -> Result<Config, ConfigError> {
        let candidates = match explicit {
            Some(path) => vec![path.to_path_buf()],
            None => candidate_files(&env),
        };
        let mut config = Config::from_defaults(env)?;
        if let Some(path) = candidates.into_iter().find(|p| p.is_file()) {
            let text = std::fs::read_to_string(&path).map_err(|e| ConfigError::Io {
                path: path.clone(),
                message: e.to_string(),
            })?;
            config.file = Ini::parse(&text, &path.display().to_string())?;
            config.cfg_filename = Some(path);
        }
        Ok(config)
    }

    /// Built-in defaults only, with the given environment.
    pub fn from_defaults(env: Env) -> Result<Config, ConfigError> {
        Ok(Config {
            defaults: Ini::parse(DEFAULT_CFG, "default.cfg")?,
            file: Ini::default(),
            overrides: Ini::default(),
            env,
            cfg_filename: None,
        })
    }

    /// Apply a configuration file's text as if it had been read from disk.
    pub fn with_file_text(mut self, text: &str, source: &str) -> Result<Config, ConfigError> {
        self.file = Ini::parse(text, source)?;
        Ok(self)
    }

    /// Set a highest-priority override (used for command-line flags).
    pub fn set_override(&mut self, section: &str, key: &str, value: impl Into<String>) {
        self.overrides
            .sections
            .entry(section.to_lowercase())
            .or_default()
            .insert(key.to_lowercase(), value.into());
    }

    pub fn has_section(&self, section: &str) -> bool {
        let section = section.to_lowercase();
        self.defaults.has_section(&section)
            || self.file.has_section(&section)
            || self.overrides.has_section(&section)
    }

    /// The effective string value of an option.
    pub fn get(&self, section: &str, key: &str) -> Result<String, ConfigError> {
        let section = section.to_lowercase();
        let key = key.to_lowercase();
        let interpolated = |ini: &Ini| {
            ini.get(&section, &key).map(|r| {
                r.map_err(|message| ConfigError::Parse {
                    source: format!("[{section}] {key}"),
                    line: 0,
                    message,
                })
            })
        };
        let raw = if let Some(v) = interpolated(&self.overrides) {
            v?
        } else if let Some(v) = self.env.get(&env_var_name(&section, &key)) {
            v.to_string()
        } else if let Some(v) = interpolated(&self.file) {
            v?
        } else if let Some(v) = interpolated(&self.defaults) {
            v?
        } else {
            return Err(ConfigError::Missing { section, key });
        };
        Ok(self.finish(&section, &key, &raw))
    }

    pub fn get_int(&self, section: &str, key: &str) -> Result<i64, ConfigError> {
        self.parse(section, key, "int", |v| v.parse().ok())
    }

    pub fn get_float(&self, section: &str, key: &str) -> Result<f64, ConfigError> {
        self.parse(section, key, "float", |v| v.parse().ok())
    }

    pub fn get_bool(&self, section: &str, key: &str) -> Result<bool, ConfigError> {
        self.parse(section, key, "bool", |v| match v.to_lowercase().as_str() {
            "t" | "y" | "1" | "true" | "yes" => Some(true),
            "f" | "n" | "0" | "false" | "no" => Some(false),
            _ => None,
        })
    }

    pub fn get_list(
        &self,
        section: &str,
        key: &str,
    ) -> Result<Vec<serde_json::Value>, ConfigError> {
        self.parse(section, key, "JSON list", |v| {
            match serde_json::from_str(v) {
                Ok(serde_json::Value::Array(items)) => Some(items),
                _ => None,
            }
        })
    }

    pub fn get_dict(
        &self,
        section: &str,
        key: &str,
    ) -> Result<serde_json::Map<String, serde_json::Value>, ConfigError> {
        self.parse(section, key, "JSON dict", |v| {
            match serde_json::from_str(v) {
                Ok(serde_json::Value::Object(map)) => Some(map),
                _ => None,
            }
        })
    }

    /// Every option that has a value, by section: the built-in ones, the
    /// file's and those the environment or the command line set, in sections
    /// of ugc-wdl's or of anyone else's (which a task hook may read, as a
    /// miniwdl plugin reads its own section).
    pub fn all_options(&self) -> BTreeMap<String, Section> {
        let names: BTreeSet<(String, String)> = self
            .overrides
            .keys()
            .chain(self.file.keys())
            .chain(self.defaults.keys())
            .map(|(s, k)| (s.to_string(), k.to_string()))
            .chain(self.env.options())
            .collect();
        let mut out: BTreeMap<String, Section> = BTreeMap::new();
        for (section, key) in names {
            if let Ok(value) = self.get(&section, &key) {
                out.entry(section).or_default().insert(key, value);
            }
        }
        out
    }

    /// Effective options that differ from the built-in defaults, as shown by
    /// `configure --show`. Like miniwdl, this covers every option named in the
    /// defaults, the file or the overrides (environment variables count only when
    /// they change one of those options).
    pub fn non_default_options(&self) -> Result<BTreeMap<String, Section>, ConfigError> {
        let names: BTreeSet<(String, String)> = self
            .overrides
            .keys()
            .chain(self.file.keys())
            .chain(self.defaults.keys())
            .map(|(s, k)| (s.to_string(), k.to_string()))
            .collect();
        let mut out: BTreeMap<String, Section> = BTreeMap::new();
        for (section, key) in names {
            let value = self.get(&section, &key)?;
            let default = match self.defaults.get(&section, &key) {
                Some(Ok(raw)) => Some(self.finish(&section, &key, &raw)),
                _ => None,
            };
            if default.as_deref() != Some(value.as_str()) {
                out.entry(section).or_default().insert(key, value);
            }
        }
        Ok(out)
    }

    /// Every option of the effective configuration, sorted, with where its
    /// value came from and the value it replaced.
    pub fn effective_options(&self) -> Result<Vec<Effective>, ConfigError> {
        let names: BTreeSet<(String, String)> = self
            .overrides
            .keys()
            .chain(self.file.keys())
            .chain(self.defaults.keys())
            .map(|(s, k)| (s.to_string(), k.to_string()))
            .collect();
        let file_name = match &self.cfg_filename {
            Some(path) => path.display().to_string(),
            None => "configuration file".to_string(),
        };
        let mut out = Vec::new();
        for (section, key) in names {
            let raw = |ini: &Ini| match ini.get(&section, &key) {
                Some(Ok(raw)) => Some(self.finish(&section, &key, &raw)),
                _ => None,
            };
            let env_name = env_var_name(&section, &key);
            // the layers, highest priority first
            let layers = [
                (raw(&self.overrides), "command line".to_string()),
                (
                    self.env
                        .get(&env_name)
                        .map(|v| self.finish(&section, &key, v)),
                    env_name,
                ),
                (raw(&self.file), file_name.clone()),
                (raw(&self.defaults), "default".to_string()),
            ];
            let mut set = layers
                .into_iter()
                .filter_map(|(value, source)| value.map(|v| (v, source)));
            let Some((value, source)) = set.next() else {
                continue;
            };
            out.push(Effective {
                section,
                key,
                value,
                source,
                replaced: set.next().map(|(v, _)| v),
            });
        }
        Ok(out)
    }

    fn parse<T>(
        &self,
        section: &str,
        key: &str,
        expected: &'static str,
        f: impl FnOnce(&str) -> Option<T>,
    ) -> Result<T, ConfigError> {
        let value = self.get(section, key)?;
        f(&value).ok_or_else(|| ConfigError::Invalid {
            section: section.to_lowercase(),
            key: key.to_lowercase(),
            expected,
        })
    }

    fn finish(&self, section: &str, key: &str, raw: &str) -> String {
        let value = strip_quotes(raw.trim());
        if NO_EXPAND.contains(&(section, key)) {
            value.to_string()
        } else {
            expand_env_vars(value, &self.env)
        }
    }
}

/// Render options as INI text, sections and keys sorted.
pub fn to_ini(options: &BTreeMap<String, Section>) -> String {
    let mut out = String::new();
    for (i, (section, keys)) in options.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&format!("[{section}]\n"));
        for (key, value) in keys {
            out.push_str(&format!("{key} = {}\n", value.replace('\n', "\n  ")));
        }
    }
    out
}

pub fn env_var_name(section: &str, key: &str) -> String {
    format!(
        "MINIWDL__{}__{}",
        section.to_uppercase(),
        key.to_uppercase()
    )
}

/// Candidate configuration files in miniwdl's order; the first that exists wins.
fn candidate_files(env: &Env) -> Vec<PathBuf> {
    if let Some(list) = env.get("MINIWDL_CFG") {
        return list.split(':').map(PathBuf::from).collect();
    }
    let home = env.get("HOME").unwrap_or("");
    let config_home = env
        .get("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(home).join(".config"));
    let config_dirs = env
        .get("XDG_CONFIG_DIRS")
        .filter(|v| !v.is_empty())
        .unwrap_or("/etc/xdg");
    // miniwdl searches reversed(XDG_CONFIG_DIRS + [XDG_CONFIG_HOME]).
    let mut dirs: Vec<PathBuf> = config_dirs
        .split(':')
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .collect();
    dirs.push(config_home);
    dirs.into_iter()
        .rev()
        .map(|d| d.join("miniwdl.cfg"))
        .collect()
}

fn strip_quotes(value: &str) -> &str {
    let b = value.as_bytes();
    if b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0] {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

/// Expand `$VAR`, `${VAR}` and a leading `~` until nothing changes, like miniwdl's
/// repeated `os.path.expanduser(os.path.expandvars(...))`. Unset variables are
/// left as written.
fn expand_env_vars(value: &str, env: &Env) -> String {
    let mut current = value.to_string();
    // Bounded, in case a variable expands to text containing itself.
    for _ in 0..32 {
        let next = expand_user(&expand_vars(&current, env), env);
        if next == current {
            break;
        }
        current = next;
    }
    current
}

fn expand_vars(value: &str, env: &Env) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let (name, consumed) = if let Some(braced) = after.strip_prefix('{') {
            match braced.find('}') {
                Some(end) => (&braced[..end], end + 2),
                None => ("", 0),
            }
        } else {
            let end = after
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..end], end)
        };
        match env.get(name).filter(|_| !name.is_empty()) {
            Some(v) => {
                out.push_str(v);
                rest = &after[consumed..];
            }
            None => {
                out.push('$');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn expand_user(value: &str, env: &Env) -> String {
    match (value.strip_prefix('~'), env.get("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            format!("{}{rest}", home.trim_end_matches('/'))
        }
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().copied().collect()
    }

    fn config(file: &str, pairs: &[(&str, &str)]) -> Config {
        Config::from_defaults(env(pairs))
            .unwrap()
            .with_file_text(file, "test.cfg")
            .unwrap()
    }

    #[test]
    fn defaults_parse() {
        let c = config("", &[]);
        assert_eq!(c.get_int("scheduler", "task_concurrency").unwrap(), 0);
        assert!(c.get_bool("scheduler", "fail_fast").unwrap());
        assert_eq!(c.get("scheduler", "container_backend").unwrap(), "docker");
        let defaults = c.get_dict("task_runtime", "defaults").unwrap();
        assert_eq!(defaults["docker"], "ubuntu:20.04");
        assert_eq!(c.get_list("singularity", "run_options").unwrap().len(), 4);
        assert_eq!(
            c.get("task_runtime", "placeholder_regex").unwrap(),
            "(.|\\n)*"
        );
        assert_eq!(c.get("singularity", "image_cache").unwrap(), "");
        assert!(c.non_default_options().unwrap().is_empty());
    }

    #[test]
    fn priority_is_override_env_file_default() {
        let file = "[scheduler]\ntask_concurrency = 4\nfail_fast: false\n";
        let mut c = config(file, &[("MINIWDL__SCHEDULER__TASK_CONCURRENCY", "8")]);
        assert_eq!(c.get_int("scheduler", "task_concurrency").unwrap(), 8);
        assert!(!c.get_bool("scheduler", "fail_fast").unwrap());
        c.set_override("scheduler", "task_concurrency", "16");
        assert_eq!(c.get_int("Scheduler", "TASK_CONCURRENCY").unwrap(), 16);
    }

    #[test]
    fn multiline_values_comments_and_quotes() {
        let file = "\
# comment
[Task_Runtime]
defaults = {
        \"docker\": \"debian:12\",

        \"maxRetries\": 2
    }
; another comment
command_shell = \"/bin/sh\"
";
        let c = config(file, &[]);
        let d = c.get_dict("task_runtime", "defaults").unwrap();
        assert_eq!(d["docker"], "debian:12");
        assert_eq!(d["maxRetries"], 2);
        assert_eq!(c.get("task_runtime", "command_shell").unwrap(), "/bin/sh");
    }

    #[test]
    fn env_and_home_expansion() {
        let file = "[call_cache]\ndir = $PWD/cache\n[singularity]\nimage_cache = ${SCRATCH}/img\n[file_io]\nroot = $UNSET/x\n";
        let c = config(
            file,
            &[
                ("PWD", "/work"),
                ("SCRATCH", "~/scratch"),
                ("HOME", "/home/me"),
            ],
        );
        assert_eq!(c.get("call_cache", "dir").unwrap(), "/work/cache");
        assert_eq!(
            c.get("singularity", "image_cache").unwrap(),
            "/home/me/scratch/img"
        );
        assert_eq!(c.get("file_io", "root").unwrap(), "$UNSET/x");
        let d = config("", &[("HOME", "/home/me")]);
        assert_eq!(
            d.get("call_cache", "dir").unwrap(),
            "/home/me/.cache/ugc-wdl"
        );
    }

    #[test]
    fn interpolation() {
        let file =
            "[slurm]\npartition = short\nextra_args = --partition %(partition)s --comment 100%%\n";
        let c = config(file, &[]);
        assert_eq!(
            c.get("slurm", "extra_args").unwrap(),
            "--partition short --comment 100%"
        );
        let bad = config("[slurm]\nextra_args = 100%\n", &[]);
        assert!(bad.get("slurm", "extra_args").is_err());
    }

    #[test]
    fn invalid_values_and_missing_options() {
        let c = config("[scheduler]\ntask_concurrency = lots\n", &[]);
        assert_eq!(
            c.get_int("scheduler", "task_concurrency")
                .unwrap_err()
                .to_string(),
            "configuration option [scheduler] task_concurrency should be int"
        );
        assert!(matches!(
            c.get("scheduler", "nope"),
            Err(ConfigError::Missing { .. })
        ));
    }

    #[test]
    fn parse_errors() {
        let err = Ini::parse("key = value\n", "x.cfg").unwrap_err();
        assert!(err.to_string().contains("line 1"));
        assert!(Ini::parse("[s]\njust a line\n", "x.cfg").is_err());
        assert!(Ini::parse("[s\n", "x.cfg").is_err());
    }

    #[test]
    fn non_default_options_include_env_changes() {
        let c = config(
            "[call_cache]\nget = true\n[slurm]\nextra_args = --qos=high\n",
            &[
                ("MINIWDL__FILE_IO__ROOT", "/data"),
                ("MINIWDL__NOT__KNOWN", "x"),
            ],
        );
        let shown = to_ini(&c.non_default_options().unwrap());
        assert_eq!(
            shown,
            "[call_cache]\nget = true\n\n[file_io]\nroot = /data\n\n[slurm]\nextra_args = --qos=high\n"
        );
    }

    #[test]
    fn effective_options_say_where_values_came_from() {
        let mut c = config(
            "[call_cache]\nget = true\nput = true\n",
            &[("MINIWDL__CALL_CACHE__PUT", "false")],
        );
        c.set_override("scheduler", "fail_fast", "false");
        let options = c.effective_options().unwrap();
        let find = |s: &str, k: &str| {
            options
                .iter()
                .find(|o| o.section == s && o.key == k)
                .cloned()
                .unwrap()
        };
        let get = find("call_cache", "get");
        assert_eq!(
            (get.value.as_str(), get.replaced.as_deref()),
            ("true", Some("false"))
        );
        assert_eq!(get.source, "configuration file");
        let put = find("call_cache", "put");
        assert_eq!(put.source, "MINIWDL__CALL_CACHE__PUT");
        assert_eq!(
            (put.value.as_str(), put.replaced.as_deref()),
            ("false", Some("true"))
        );
        let fail_fast = find("scheduler", "fail_fast");
        assert_eq!(fail_fast.source, "command line");
        assert_eq!(fail_fast.replaced.as_deref(), Some("true"));
        let root = find("file_io", "root");
        assert_eq!((root.source.as_str(), root.replaced), ("default", None));
        assert!(
            options
                .windows(2)
                .all(|w| (&w[0].section, &w[0].key) < (&w[1].section, &w[1].key))
        );
    }

    #[test]
    fn multiline_values_render_like_miniwdl() {
        let c = config(
            "[task_runtime]\ndefaults = {\n    \"cpu\": 2,\n\n    \"memory\": \"4G\"\n  }\n",
            &[],
        );
        assert_eq!(
            to_ini(&c.non_default_options().unwrap()),
            "[task_runtime]\ndefaults = {\n  \"cpu\": 2,\n  \n  \"memory\": \"4G\"\n  }\n"
        );
    }

    #[test]
    fn file_search_order() {
        let files = candidate_files(&env(&[("HOME", "/h"), ("XDG_CONFIG_DIRS", "/a:/b")]));
        assert_eq!(
            files,
            ["/h/.config/miniwdl.cfg", "/b/miniwdl.cfg", "/a/miniwdl.cfg"].map(PathBuf::from)
        );
        let files = candidate_files(&env(&[("MINIWDL_CFG", "/x.cfg:/y.cfg")]));
        assert_eq!(files, ["/x.cfg", "/y.cfg"].map(PathBuf::from));
    }
}
