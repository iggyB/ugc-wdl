//! Downloading a WDL document or an input file from an `http:` or `https:` URL,
//! as miniwdl does with Python's `urllib.request.urlretrieve`, using the `curl`
//! command.

use std::path::PathBuf;
use std::process::Command;

use crate::py;

/// Why a download failed: the class of the exception Python's `urllib` raises
/// (`HTTPError` for an HTTP error status, `URLError` when there's no response)
/// and its message.
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadError {
    pub class: &'static str,
    pub message: String,
}

/// Whether miniwdl downloads `uri` rather than reading a file.
pub fn is_url(uri: &str) -> bool {
    uri.starts_with("http:") || uri.starts_with("https:")
}

/// The contents at `url`, following redirects.
pub fn download(url: &str) -> Result<Vec<u8>, DownloadError> {
    let dir = private_temp_dir().map_err(|e| DownloadError {
        class: "OSError",
        message: e.to_string(),
    })?;
    let live =
        |f: &dyn Fn(&mut Vec<PathBuf>)| f(&mut LIVE.lock().unwrap_or_else(|e| e.into_inner()));
    live(&|dirs| dirs.push(dir.clone()));
    let result = curl(url, &dir);
    let _ = std::fs::remove_dir_all(&dir);
    live(&|dirs| dirs.retain(|d| *d != dir));
    result
}

/// The directories of the downloads going on.
static LIVE: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Delete the directories of downloads that are going on, before exiting in
/// the middle of them.
pub fn remove_download_dirs() {
    let dirs = std::mem::take(&mut *LIVE.lock().unwrap_or_else(|e| e.into_inner()));
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A new directory for a download, which only this user can look in or write
/// to (as miniwdl's `tempfile.TemporaryDirectory` is). The temporary directory
/// is usually shared, and what is downloaded is run: the directory mustn't be
/// one that someone else made first, or can change.
fn private_temp_dir() -> std::io::Result<PathBuf> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    let mut last = None;
    for name in py::temp_names("ugc_download_") {
        let dir = std::env::temp_dir().join(name);
        // (not recursive, so it fails if anything is there, a link included)
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no usable temporary directory name")))
}

fn curl(url: &str, dir: &std::path::Path) -> Result<Vec<u8>, DownloadError> {
    let headers = dir.join("headers");
    let body = dir.join("body");
    // HTTP/1.1, as urllib speaks it, so that responses carry the reason phrase
    // urllib's HTTPError shows; and at most 10 redirects, as urllib allows
    // (--disable, which must come first: no ~/.curlrc, whose options would
    // change what is asked for, and what comes back)
    let output = Command::new("curl")
        .arg("--disable")
        .args(["--silent", "--show-error", "--globoff", "--location"])
        .args(["--max-redirs", "10", "--http1.1"])
        .arg("--dump-header")
        .arg(&headers)
        .arg("--output")
        .arg(&body)
        .arg("--url")
        .arg(url)
        .output()
        .map_err(|e| DownloadError {
            class: "OSError",
            message: format!("downloading {url} needs curl: {e}"),
        })?;
    let status = std::fs::read(&headers)
        .ok()
        .and_then(|h| last_status(&String::from_utf8_lossy(&h)));
    match (output.status.code(), status) {
        (Some(0), Some((code, _))) if (200..300).contains(&code) => {
            std::fs::read(&body).map_err(|e| DownloadError {
                class: "OSError",
                message: e.to_string(),
            })
        }
        (Some(0), Some((code, reason))) => Err(http_error(code, &reason)),
        // too many redirects
        (Some(47), Some((code, reason))) => Err(http_error(
            code,
            &format!(
                "The HTTP server returned a redirect error that would lead to an infinite \
                 loop.\nThe last 30x error message was:\n{reason}"
            ),
        )),
        // the proxy's answer to CONNECT, as Python's http.client reports it
        (Some(56), Some((code, reason)))
            if String::from_utf8_lossy(&output.stderr).contains("CONNECT tunnel failed") =>
        {
            Err(DownloadError {
                class: "URLError",
                message: format!("<urlopen error Tunnel connection failed: {code} {reason}>"),
            })
        }
        (code, _) => Err(url_error(code, &String::from_utf8_lossy(&output.stderr))),
    }
}

/// The status code and reason phrase of the last response in a header dump
/// (the reason decoded and stripped as Python's `http.client` does).
fn last_status(headers: &str) -> Option<(u16, String)> {
    headers.lines().rev().find_map(|line| {
        let rest = line.strip_prefix("HTTP/")?;
        let mut words = rest.splitn(3, ' ');
        words.next()?;
        let code = words.next()?.trim().parse().ok()?;
        let reason = words.next().unwrap_or("").trim().to_string();
        Some((code, reason))
    })
}

fn http_error(code: u16, reason: &str) -> DownloadError {
    DownloadError {
        class: "HTTPError",
        message: format!("HTTP Error {code}: {reason}"),
    }
}

/// Python's `URLError` for a failure without a response, from curl's exit status
/// and message.
fn url_error(code: Option<i32>, stderr: &str) -> DownloadError {
    let (refused, unknown_host, timed_out) = if cfg!(target_os = "macos") {
        (
            "[Errno 61] Connection refused",
            "[Errno 8] nodename nor servname provided, or not known",
            "[Errno 60] Operation timed out",
        )
    } else {
        (
            "[Errno 111] Connection refused",
            "[Errno -2] Name or service not known",
            "[Errno 110] Connection timed out",
        )
    };
    let reason = match code {
        Some(6) => unknown_host.to_string(),
        Some(7) => refused.to_string(),
        // (curl gives up on connecting by its own clock)
        Some(28) if stderr.contains("Failed to connect") || stderr.contains("Connection timed") => {
            timed_out.to_string()
        }
        _ => {
            let line = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            // curl: (N) message
            match line.split_once(") ") {
                Some((prefix, message)) if prefix.starts_with("curl: (") => message.to_string(),
                _ => line.trim().to_string(),
            }
        }
    };
    DownloadError {
        class: "URLError",
        message: format!("<urlopen error {reason}>"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn download_directories_are_new_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let a = private_temp_dir().unwrap();
        let b = private_temp_dir().unwrap();
        assert_ne!(a, b);
        for dir in [a, b] {
            let meta = std::fs::symlink_metadata(&dir).unwrap();
            assert!(meta.is_dir());
            assert_eq!(meta.permissions().mode() & 0o777, 0o700);
            std::fs::remove_dir(&dir).unwrap();
        }
    }

    #[test]
    fn statuses() {
        let dump = "HTTP/1.1 302 Found\r\nLocation: /x\r\n\r\nHTTP/1.0 404 File not found\r\n\
                    Server: x\r\n\r\n";
        assert_eq!(last_status(dump), Some((404, "File not found".into())));
        assert_eq!(
            last_status("HTTP/1.1 200\r\n\r\n"),
            Some((200, String::new()))
        );
        assert_eq!(last_status(""), None);
        assert_eq!(
            http_error(404, "Not Found").message,
            "HTTP Error 404: Not Found"
        );
        assert_eq!(
            url_error(Some(35), "curl: (35) TLS connect error: x\n").message,
            "<urlopen error TLS connect error: x>"
        );
        let timed_out = url_error(
            Some(28),
            "curl: (28) Failed to connect to 10.0.0.1 port 80 after 300001 ms: Timeout was reached\n",
        );
        if cfg!(target_os = "linux") {
            assert_eq!(
                timed_out.message,
                "<urlopen error [Errno 110] Connection timed out>"
            );
        }
    }
}
