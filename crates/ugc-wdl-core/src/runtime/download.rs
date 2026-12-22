//! Downloading input files and directories given as URIs (miniwdl's
//! `WDL.runtime.download` with its built-in downloaders). Each download runs one
//! of miniwdl's own downloader tasks, which the driver runs like any other task
//! (in a container, with the task's run directory and log): aria2c for http(s)
//! and ftp URIs, the AWS CLI for s3:// and gsutil for gs://.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::rc::Rc;

use ugc_wdl_lang::ast;
use ugc_wdl_lang::digest::sha256;
use ugc_wdl_lang::env::Bindings;
use ugc_wdl_lang::eval::Env;
use ugc_wdl_lang::py;
use ugc_wdl_lang::typed::{Document, InputDecl, Task};
use ugc_wdl_lang::types::Kind;
use ugc_wdl_lang::value::Value;

use super::error::{Class, RunError};
use super::fs::unique_suffix;
use super::log::Logger;
use super::settings::Settings;
use super::stdlib::downloadable;
use super::task::Source;
use super::values::rewrite_env_paths;
use crate::msg;

const ARIA2C: &str = r#"
    task aria2c {
        input {
            String uri
            String docker
            Int connections = 10
        }
        command <<<
            set -euxo pipefail
            mkdir __out
            cd __out
            aria2c -x ~{connections} -s ~{connections} \
                --file-allocation=none --retry-wait=2 --stderr=true --enable-color=false \
                "~{uri}"
        >>>
        output {
            File file = glob("__out/*")[0]
        }
        runtime {
            docker: docker
        }
    }
    "#;

const AWS_S3_CP: &str = r#"
        task aws_s3_cp {
            input {
                String uri
                String docker
                File? aws_credentials
            }

            command <<<
                set -euo pipefail
                if [ -n "~{aws_credentials}" ]; then
                    source "~{aws_credentials}"
                fi
                export AWS_RETRY_MODE=standard
                export AWS_MAX_ATTEMPTS=5
                set -x
                mkdir __out
                if ! aws s3 cp "~{uri}" __out/ ; then
                    # Retry with --no-sign-request in case the object is public. Without this flag,
                    # the previous invocation could have failed either because (i) no AWS
                    # credentials are available or (ii) the IAM policy restricts accessible S3
                    # buckets regardless of whether the desired object is public.
                    rm -f __out/*
                    >&2 echo 'Retrying with --no-sign-request in case the object is public.' \
                         ' If the overall operation fails, the real error may precede this message.'
                    aws s3 cp --no-sign-request "~{uri}" __out/
                fi
            >>>

            output {
                File file = glob("__out/*")[0]
            }

            runtime {
                docker: docker
            }
        }
        "#;

const AWS_S3_CP_DIRECTORY: &str = r#"
        task aws_s3_cp_directory {
            input {
                String uri
                String docker
                File? aws_credentials
            }

            String dnm = basename(uri, "/")

            command <<<
                set -euo pipefail
                if [ -n "~{aws_credentials}" ]; then
                    source "~{aws_credentials}"
                fi
                export AWS_RETRY_MODE=standard
                export AWS_MAX_ATTEMPTS=5
                set -x
                mkdir -p "__out/~{dnm}/"
                if ! aws s3 cp --recursive "~{uri}" "__out/~{dnm}/" ; then
                    # Retry with --no-sign-request in case the object is public. Without this flag,
                    # the previous invocation could have failed either because (i) no AWS
                    # credentials are available or (ii) the IAM policy restricts accessible S3
                    # buckets regardless of whether the desired object is public.
                    rm -f "__out/~{dnm}/*"
                    >&2 echo 'Retrying with --no-sign-request in case the folder is public.' \
                        ' If the overall operation fails, the real error may precede this message.'
                    aws s3 cp --recursive --no-sign-request "~{uri}" "__out/~{dnm}/"
                fi
            >>>

            output {
                Directory directory = "__out/" + dnm
            }

            runtime {
                docker: docker
            }
        }
        "#;

const GSUTIL_CP: &str = r#"
    task gsutil_cp {
        input {
            String uri
            String docker
        }
        command <<<
            set -euxo pipefail
            mkdir __out/
            gsutil -q cp "~{uri}" __out/
        >>>
        output {
            File file = glob("__out/*")[0]
        }
        runtime {
            docker: docker
        }
    }
    "#;

const GSUTIL_CP_DIRECTORY: &str = r#"
    task gsutil_cp {
        input {
            String uri
            String docker
        }

        String dnm = basename(uri, "/")

        command <<<
            set -euxo pipefail
            mkdir __out/
            gsutil -q -m cp -r "~{uri}" __out/
        >>>
        output {
            Directory directory = "__out/" + dnm
        }
        runtime {
            docker: docker
        }
    }
    "#;

/// The scheme of a URI miniwdl would download (its built-in downloaders), or
/// `None`.
fn scheme(uri: &str, directory: bool) -> Option<&str> {
    downloadable(uri, directory).then(|| &uri[..uri.find(':').expect("downloadable")])
}

/// The inputs with the defaults of the File and Directory inputs that are
/// URIs added, unless given (miniwdl's `_add_downloadable_defaults`), so that
/// they're downloaded before the inputs are evaluated.
pub fn add_downloadable_defaults(available_inputs: &[(String, InputDecl)], inputs: &Env) -> Env {
    let mut ans = inputs.clone();
    for (name, decl) in available_inputs {
        let directory = matches!(decl.ty.kind, Kind::Directory);
        if !(directory || matches!(decl.ty.kind, Kind::File)) || ans.has_binding(name) {
            continue;
        }
        let Some(ast::ExprKind::String(lit)) = decl.default.as_ref().map(|e| &e.kind) else {
            continue;
        };
        let mut uri = String::new();
        for part in &lit.parts {
            match part {
                ast::StringPart::Text(t) => uri.push_str(t),
                ast::StringPart::Placeholder(_) => {
                    uri.clear();
                    break;
                }
            }
        }
        if uri.contains('\\') || !downloadable(&uri, directory) {
            continue;
        }
        let v = if directory {
            Value::directory(&uri)
        } else {
            match Value::file(&uri) {
                Ok(v) => v,
                Err(_) => continue,
            }
        };
        ans = ans.bind(name.clone(), v);
    }
    ans
}

/// The URIs among the File and Directory values in `env`, in order, with
/// whether each is a directory.
pub fn uris(env: &Env) -> Vec<(String, bool)> {
    let mut ans = Vec::new();
    let _ = rewrite_env_paths(env, &mut |p, directory| {
        if downloadable(p, directory) {
            ans.push((p.to_string(), directory));
        }
        Ok(Some(p.to_string()))
    });
    ans
}

/// The downloader task for `uri`, before its inputs are known.
pub fn task_for(uri: &str, directory: bool) -> Rc<Task> {
    load(wdl_for(uri, directory))
}

fn wdl_for(uri: &str, directory: bool) -> &'static str {
    match (scheme(uri, directory), directory) {
        (Some("s3"), false) => AWS_S3_CP,
        (Some("s3"), true) => AWS_S3_CP_DIRECTORY,
        (Some("gs"), false) => GSUTIL_CP,
        (Some("gs"), true) => GSUTIL_CP_DIRECTORY,
        _ => ARIA2C,
    }
}

/// The source of the downloader tasks, which miniwdl parses from strings.
pub fn source() -> Source {
    Source {
        uri: String::new(),
        abspath: String::new(),
        version: ugc_wdl_lang::Version::V1_1,
    }
}

thread_local! {
    static DOCUMENTS: RefCell<HashMap<usize, Rc<Document>>> = RefCell::new(HashMap::new());
}

/// The downloader task in `wdl`, parsed once.
fn load(wdl: &'static str) -> Rc<Task> {
    let doc = DOCUMENTS.with(|docs| {
        docs.borrow_mut()
            .entry(wdl.as_ptr() as usize)
            .or_insert_with(|| {
                ugc_wdl_lang::load_downloader("", wdl).expect("the downloader tasks are valid")
            })
            .clone()
    });
    doc.tasks[0].clone()
}

/// A download to run: the downloader task and its inputs.
pub struct Download {
    pub task: Rc<Task>,
    pub inputs: Env,
    /// A file with AWS credentials for the task, deleted with this.
    pub credentials: Option<TempFile>,
}

/// The downloader task for `uri`, with its inputs (miniwdl's downloader
/// plugins). `logger` is the run's or task's logger.
pub fn downloader(
    settings: &Settings,
    logger: &Logger,
    uri: &str,
    directory: bool,
) -> Result<Download, RunError> {
    let Some(scheme) = scheme(uri, directory) else {
        return Err(RunError::new(
            Class::DownloadFailed,
            format!("unable to download {uri}"),
        ));
    };
    let docker = match scheme {
        "s3" => &settings.awscli_docker,
        "gs" => &settings.gsutil_docker,
        _ => &settings.aria2c_docker,
    };
    let task = load(wdl_for(uri, directory));
    let mut inputs: Vec<(&str, Value)> = vec![
        ("uri", Value::string(uri)),
        ("docker", Value::string(docker.as_str())),
    ];
    let mut credentials = None;
    if scheme == "s3" {
        credentials = aws_credentials(settings, logger)?;
        let v = match &credentials {
            Some(f) => Value::file(&f.path).map_err(|e| RunError::runtime(e.to_string()))?,
            None => Value::null(),
        };
        inputs.push(("aws_credentials", v));
    }
    let mut env = Bindings::new();
    for (name, v) in inputs.into_iter().rev() {
        env = env.bind(name.to_string(), v);
    }
    Ok(Download {
        task,
        inputs: env,
        credentials,
    })
}

/// A temporary file, deleted when dropped.
pub struct TempFile {
    pub path: String,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// miniwdl's `prepare_aws_credentials`: a script exporting the AWS credentials
/// on this host, for the s3:// downloaders, if `[download_awscli]
/// host_credentials` is on and there are any (miniwdl gets them from boto3;
/// here they come from the `AWS_*` environment variables or the shared
/// credentials file).
fn aws_credentials(settings: &Settings, logger: &Logger) -> Result<Option<TempFile>, RunError> {
    let mut exports: Vec<(&str, String)> = Vec::new();
    if let Ok(v) = std::env::var("AWS_EC2_METADATA_DISABLED") {
        exports.push(("AWS_EC2_METADATA_DISABLED", v));
    }
    if settings.awscli_host_credentials
        && let Some((key, secret, token)) = host_aws_credentials()
    {
        exports.push(("AWS_ACCESS_KEY_ID", key));
        exports.push(("AWS_SECRET_ACCESS_KEY", secret));
        exports.push(("AWS_SESSION_TOKEN", token.unwrap_or_default()));
    }
    let logger = logger.child("awscli_downloader");
    if exports.is_empty() {
        logger.info(
            "no AWS credentials available via host awscli/boto3; if needed, configure them and \
             set [download_awscli] host_credentials=true. (On EC2: awscli might still assume \
             role from instance metadata service.)",
        );
        return Ok(None);
    }
    let text: String = exports
        .iter()
        .map(|(k, v)| format!("export {k}={}\n", py::shlex_quote(v)))
        .collect();
    let digest: String = sha256(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let file = credentials_file(&digest, &text)?;
    logger.info("loaded host AWS credentials");
    Ok(Some(file))
}

/// Write the credentials script to a new file in the temporary directory that
/// only this user and group can read, whatever the umask (miniwdl's is a
/// `NamedTemporaryFile`, so 0600, with the group's read bit added).
fn credentials_file(digest: &str, text: &str) -> Result<TempFile, RunError> {
    let path = py::join(
        &std::env::temp_dir().to_string_lossy(),
        &format!("{digest}{}", unique_suffix()),
    );
    let io = |e: std::io::Error| RunError::os(&e, &path);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(io)?;
    let file = TempFile { path: path.clone() };
    // (print() adds a newline)
    writeln!(f, "{text}").map_err(io)?;
    // readable by the group, for images that don't run as root
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).map_err(io)?;
    Ok(file)
}

/// AWS credentials from the environment, or else from the shared credentials
/// file's profile (`AWS_PROFILE`, or `default`).
fn host_aws_credentials() -> Option<(String, String, Option<String>)> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let (Some(key), Some(secret)) = (var("AWS_ACCESS_KEY_ID"), var("AWS_SECRET_ACCESS_KEY")) {
        return Some((key, secret, var("AWS_SESSION_TOKEN")));
    }
    let file = var("AWS_SHARED_CREDENTIALS_FILE")
        .unwrap_or_else(|| py::join(&var("HOME").unwrap_or_default(), ".aws/credentials"));
    let text = fs::read_to_string(file).ok()?;
    let profile = var("AWS_PROFILE").unwrap_or_else(|| "default".into());
    let mut section = String::new();
    let mut found: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name.trim().to_string();
        } else if section == profile
            && let Some((k, v)) = line.split_once('=')
        {
            found.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    Some((
        found.remove("aws_access_key_id")?,
        found.remove("aws_secret_access_key")?,
        found.remove("aws_session_token"),
    ))
}

/// The parts of a URL, as Python's `urllib.parse.urlparse` splits it.
#[derive(Debug, PartialEq, Eq)]
pub struct UrlParts {
    pub scheme: String,
    pub netloc: String,
    pub path: String,
    pub params: String,
    pub query: String,
    pub fragment: String,
}

/// Python's `urlparse` (enough of it for the download cache).
pub fn urlparse(url: &str) -> UrlParts {
    let mut rest = url;
    let mut scheme = String::new();
    if let Some(i) = url.find(':') {
        let candidate = &url[..i];
        let valid = candidate
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && candidate
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if valid {
            scheme = candidate.to_ascii_lowercase();
            rest = &url[i + 1..];
        }
    }
    let mut netloc = String::new();
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = after[..end].to_string();
        rest = &after[end..];
    }
    let mut fragment = String::new();
    if let Some(i) = rest.find('#') {
        fragment = rest[i + 1..].to_string();
        rest = &rest[..i];
    }
    let mut query = String::new();
    if let Some(i) = rest.find('?') {
        query = rest[i + 1..].to_string();
        rest = &rest[..i];
    }
    let mut path = rest.to_string();
    let mut params = String::new();
    const USES_PARAMS: &[&str] = &[
        "", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtspu", "sip",
        "sips", "mms", "sftp", "tel",
    ];
    if USES_PARAMS.contains(&scheme.as_str()) && path.contains(';') {
        let from = path.rfind('/').unwrap_or(0);
        if let Some(i) = path[from..].find(';').map(|i| i + from) {
            params = path[i + 1..].to_string();
            path.truncate(i);
        }
    }
    UrlParts {
        scheme,
        netloc,
        path,
        params,
        query,
        fragment,
    }
}

/// Note a download in the log (miniwdl's `download.run`), returning the error
/// for a failed one: the termination itself if it was terminated, else
/// `DownloadFailed`.
pub fn failed(uri: &str, e: RunError) -> RunError {
    let root = e.root_cause();
    if root.is_terminated() {
        return root.clone();
    }
    let mut failed = RunError::new(Class::DownloadFailed, format!("unable to download {uri}"));
    failed.cause = Some(Box::new(root.clone()));
    failed
}

/// Log the start of a download.
pub fn log_start(logger: &Logger, uri: &str, directory: bool) {
    let what = if directory {
        "start directory download"
    } else {
        "start download"
    };
    logger.info(msg!(what, uri = uri));
}

/// Log a finished download.
pub fn log_done(logger: &Logger, uri: &str, directory: bool, path: &str) {
    let what = if directory {
        "downloaded directory"
    } else {
        "downloaded file"
    };
    logger.info(msg!(what, uri = uri, file = path));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_for_the_user_and_group_only() {
        let file = credentials_file("ugc-test-credentials-", "export A=b\n").unwrap();
        let mode = fs::metadata(&file.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640, "{mode:o}");
        assert_eq!(fs::read_to_string(&file.path).unwrap(), "export A=b\n\n");
        let path = file.path.clone();
        drop(file);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[test]
    fn url_parts() {
        let p = urlparse("https://example.com/a/b.txt;v=1?x=2#frag");
        assert_eq!(p.scheme, "https");
        assert_eq!(p.netloc, "example.com");
        assert_eq!(p.path, "/a/b.txt");
        assert_eq!(p.params, "v=1");
        assert_eq!(p.query, "x=2");
        assert_eq!(p.fragment, "frag");
        let p = urlparse("s3://bucket/dir;x/f.txt");
        assert_eq!(
            (p.netloc.as_str(), p.path.as_str()),
            ("bucket", "/dir;x/f.txt")
        );
        assert!(p.params.is_empty());
        let p = urlparse("gs://bucket");
        assert_eq!((p.netloc.as_str(), p.path.as_str()), ("bucket", ""));
        let p = urlparse("HTTP://h/;p");
        assert_eq!(
            (p.scheme.as_str(), p.path.as_str(), p.params.as_str()),
            ("http", "/", "p")
        );
    }

    #[test]
    fn downloaders_load() {
        for wdl in [
            ARIA2C,
            AWS_S3_CP,
            AWS_S3_CP_DIRECTORY,
            GSUTIL_CP,
            GSUTIL_CP_DIRECTORY,
        ] {
            let task = load(wdl);
            assert!(!task.name.is_empty());
        }
        assert_eq!(load(ARIA2C).name, "aria2c");
        assert_eq!(load(GSUTIL_CP_DIRECTORY).name, "gsutil_cp");
    }
}
