//! Running task commands in Docker containers through the `docker` command,
//! the way miniwdl's `docker_swarm` backend runs them: the same mounts,
//! working directory, user and group, resources and image resolution, but
//! with plain containers instead of swarm services.

use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ugc_wdl_lang::digest::{base32_lower, sha256};
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;

use super::usage;
use super::{Backend, DockerfileBuild, Handle, Isolation, Launch, Reporter, Target, shell_quote};
use crate::msg;
use crate::runtime::container::HostLimits;
use crate::runtime::error::{Class, RunError};
use crate::runtime::log::Level;
use crate::runtime::task::AttemptEnd;

/// A resolved image: the tag, the image id and its RepoDigest, if any.
type ImageInfo = (String, String, Option<String>);

/// Each tag's image, once it's resolved: a tag that couldn't be (a pull that
/// failed, say) is tried again by the next attempt that needs it. The lock on
/// a tag is held while it's resolved, so that one attempt pulls it and the
/// others wait.
type Images = Arc<Mutex<HashMap<String, Arc<Mutex<Option<ImageInfo>>>>>>;

pub struct Docker {
    limits: HostLimits,
    images: Images,
}

/// The output of a `docker` command.
struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn docker(args: &[&str], env: &[(String, String)]) -> std::io::Result<Output> {
    let mut cmd = Command::new("docker");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    Ok(output(super::apart(&mut cmd).output()?))
}

/// Whether the `docker` command itself reads a variable of this name (where
/// the daemon is, its configuration, how to run at all), so that a task's
/// variable mustn't be in its environment.
fn client_reads(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("DOCKER_")
        || upper.starts_with("LD_")
        || upper.starts_with("XDG_")
        || matches!(
            upper.as_str(),
            "PATH"
                | "HOME"
                | "TMPDIR"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "NO_PROXY"
                | "ALL_PROXY"
                | "SSL_CERT_FILE"
                | "SSL_CERT_DIR"
        )
}

fn output(out: std::process::Output) -> Output {
    Output {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    }
}

fn docker_error(what: &str, e: impl std::fmt::Display) -> RunError {
    RunError::new(Class::Other("DockerException"), format!("{what}: {e}"))
}

/// Stop a container, without waiting.
pub fn kill(id: &str) {
    let id = id.to_string();
    std::thread::spawn(move || {
        let _ = docker(&["kill", &id], &[]);
    });
}

impl Docker {
    /// Check that Docker is available and find the resources it offers.
    pub fn new() -> Result<Docker, RunError> {
        let out = docker(&["info", "--format", "{{json .}}"], &[])
            .map_err(|e| docker_error("couldn't run docker", e))?;
        if !out.ok {
            return Err(docker_error("docker isn't available", out.stderr));
        }
        let info = Json::loads(&out.stdout).map_err(|e| docker_error("docker info", e))?;
        let field = |name: &str| match &info {
            Json::Object(m) => m.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()),
            _ => None,
        };
        let cpu = match field("NCPU") {
            Some(Json::Int(n)) if n > 0 => n,
            _ => super::host_resources().cpu,
        };
        let mem_bytes = match field("MemTotal") {
            Some(Json::Int(n)) if n > 0 => n,
            _ => super::host_resources().mem_bytes,
        };
        Ok(Docker {
            limits: HostLimits { cpu, mem_bytes },
            images: Arc::default(),
        })
    }
}

impl Backend for Docker {
    fn host_limits(&self) -> HostLimits {
        self.limits
    }

    fn isolation(&self) -> Isolation {
        Isolation::Docker
    }

    fn prepare_image(&self, image: &str, reporter: Reporter) {
        let mut tag = image.to_string();
        if !tag.contains(':') {
            tag.push_str(":latest");
        }
        let cell = self
            .images
            .lock()
            .expect("lock")
            .entry(tag.clone())
            .or_default()
            .clone();
        std::thread::spawn(move || {
            let result = {
                let mut resolved = cell.lock().unwrap_or_else(|e| e.into_inner());
                match &*resolved {
                    Some(info) => Ok(info.clone()),
                    None => resolve_tag(&tag, &reporter).inspect(|info| {
                        *resolved = Some(info.clone());
                    }),
                }
            };
            match result {
                Ok((tag, id, digest)) => {
                    reporter.log(
                        Level::Notice,
                        msg!(
                            "docker image",
                            tag = tag,
                            id = id,
                            RepoDigest = digest.clone().map_or(Json::Null, Json::Str)
                        ),
                    );
                    reporter.image(Ok(digest.unwrap_or(tag)));
                }
                Err(e) => reporter.image(Err(e)),
            }
        });
    }

    fn builds_images(&self) -> bool {
        true
    }

    fn build_image(&self, build: DockerfileBuild, reporter: Reporter) {
        std::thread::spawn(move || {
            reporter.log(
                Level::Warning,
                "runtime.inlineDockerfile is an experimental extension, subject to change",
            );
            let result = build_inline_dockerfile(&build, &reporter, None);
            reporter.image(result);
        });
    }

    fn start(&self, launch: Launch, reporter: Reporter) -> Handle {
        let handle = Handle::default();
        let h = handle.clone();
        std::thread::spawn(move || {
            let end = run(&launch, &reporter, &h);
            reporter.exited(end);
        });
        handle
    }
}

/// Find the image, pulling it if needed (miniwdl's `resolve_tag`).
fn resolve_tag(tag: &str, reporter: &Reporter) -> Result<ImageInfo, RunError> {
    let inspect = || docker(&["image", "inspect", "--format", "{{json .}}", tag], &[]);
    let mut out = inspect().map_err(|e| docker_error("couldn't run docker", e))?;
    if !out.ok {
        reporter.log(Level::Info, msg!("docker pull", tag = tag));
        let pull = super::prepare(
            Command::new("docker").args(["pull", "--quiet", tag]),
            None,
            None,
        )
        .map(output)
        .map_err(|e| docker_error("couldn't run docker", e))?;
        if !pull.ok {
            let lower = pull.stderr.to_lowercase();
            if lower.contains("not found")
                || lower.contains("manifest unknown")
                || lower.contains("does not exist")
                || lower.contains("pull access denied")
            {
                return Err(RunError::runtime(format!("docker image not found: {tag}")));
            }
            return Err(docker_error("docker pull failed", pull.stderr));
        }
        out = inspect().map_err(|e| docker_error("couldn't run docker", e))?;
        if !out.ok {
            return Err(RunError::runtime(format!("docker image not found: {tag}")));
        }
    }
    // `docker image inspect` prints a JSON array with one object, or with
    // --format, the object itself
    let attrs = Json::loads(&out.stdout).map_err(|e| docker_error("docker image inspect", e))?;
    let attrs = match attrs {
        Json::Array(mut items) if !items.is_empty() => items.remove(0),
        other => other,
    };
    let get = |name: &str| match &attrs {
        Json::Object(m) => m.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()),
        _ => None,
    };
    let id = match get("Id") {
        Some(Json::Str(s)) => s,
        _ => String::new(),
    };
    let digests: Vec<String> = match get("RepoDigests") {
        Some(Json::Array(items)) => items
            .into_iter()
            .filter_map(|d| match d {
                Json::Str(s) => Some(s),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let digest =
        (!digests.is_empty() && !digests.iter().any(|d| d == tag)).then(|| digests[0].clone());
    Ok((tag.to_string(), id, digest))
}

/// Held while building an image, so that one is built at a time.
static BUILDING: Mutex<()> = Mutex::new(());

/// The tag of the image built from a task's Dockerfile: named for the call,
/// and tagged with the digest of the Dockerfile.
fn inline_tag(dockerfile: &str, run_id: &str) -> String {
    let part1 = "miniwdl_auto_";
    let part3 = format!(":{}", base32_lower(&sha256(dockerfile.as_bytes())[..15]));
    let mut part2 = run_id.to_lowercase();
    if part2.contains('-') {
        part2 = part2.split('-').nth(1).unwrap_or_default().to_string();
    }
    let max = 63 - part1.len() - part3.len();
    format!(
        "{part1}{}{part3}",
        part2.chars().take(max).collect::<String>()
    )
}

/// An image's ID and tags, if there is one by that name.
fn image_tags(name: &str) -> Result<Option<(String, Vec<String>)>, RunError> {
    let out = docker(&["image", "inspect", "--format", "{{json .}}", name], &[])
        .map_err(|e| docker_error("couldn't run docker", e))?;
    if !out.ok {
        return Ok(None);
    }
    let attrs = Json::loads(&out.stdout).map_err(|e| docker_error("docker image inspect", e))?;
    let get = |key: &str| match &attrs {
        Json::Object(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()),
        _ => None,
    };
    let id = match get("Id") {
        Some(Json::Str(s)) => s,
        _ => String::new(),
    };
    let tags = match get("RepoTags") {
        Some(Json::Array(items)) => items
            .into_iter()
            .filter_map(|t| match t {
                Json::Str(s) if s != "<none>:<none>" => Some(s),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    Ok(Some((id, tags)))
}

/// Build a task's `runtime.inlineDockerfile`, unless an image built from the
/// same Dockerfile for a call of the same name is there already, retrying a
/// failed build up to `runtime.maxRetries` times (miniwdl's
/// `build_inline_dockerfile`). Returns the image's tag.
fn build_inline_dockerfile(
    build: &DockerfileBuild,
    reporter: &Reporter,
    tries: Option<i64>,
) -> Result<String, RunError> {
    const LOGGER: &str = "inlineDockerfile";
    let tag = inline_tag(&build.dockerfile, &build.run_id);
    if let Some((id, _)) = image_tags(&tag)? {
        reporter.log_to(
            LOGGER,
            Level::Notice,
            msg!("docker build cached", tag = tag, id = id),
        );
        return Ok(tag);
    }
    let build_logfile = py::join(&build.host_dir, "inlineDockerfile.log");
    let output = {
        let _building = BUILDING.lock().unwrap_or_else(|e| e.into_inner());
        reporter.log_to(
            LOGGER,
            Level::Info,
            msg!("starting docker build", tag = tag),
        );
        reporter.log_to(
            LOGGER,
            Level::Debug,
            msg!("Dockerfile", txt = build.dockerfile),
        );
        docker_build(&build.dockerfile, &tag)?
    };
    let write_log = |lines: &[String]| -> Result<(), RunError> {
        for line in lines {
            reporter.log_to(LOGGER, Level::Verbose, line.as_str());
        }
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&build_logfile, text).map_err(|e| RunError::os(&e, &build_logfile))
    };
    let lines = build_log(&String::from_utf8_lossy(&output.stdout));
    if !output.status.success() {
        let message = build_error(&String::from_utf8_lossy(&output.stderr));
        let tries = match tries {
            Some(tries) => tries - 1,
            None => build.max_retries,
        };
        if tries > 0 {
            reporter.log_to(
                LOGGER,
                Level::Error,
                msg!(
                    "failed docker build will be retried",
                    tries_remaining = tries,
                    msg = message
                ),
            );
            return build_inline_dockerfile(build, reporter, Some(tries));
        }
        write_log(&lines)?;
        reporter.log_to(
            LOGGER,
            Level::Error,
            msg!("docker build failed", msg = message, log = build_logfile),
        );
        return Err(RunError::new(Class::Other("BuildError"), message));
    }
    write_log(&lines)?;
    let (id, tags) = image_tags(&tag)?.unwrap_or_default();
    reporter.log_to(
        LOGGER,
        Level::Notice,
        msg!(
            "docker build",
            tag = tags.into_iter().next().unwrap_or_else(|| tag.clone()),
            id = id,
            log = build_logfile
        ),
    );
    Ok(tag)
}

/// `docker build` with the Dockerfile on standard input and no other files,
/// with the builder (not BuildKit) and options miniwdl's Docker library uses.
fn docker_build(dockerfile: &str, tag: &str) -> Result<std::process::Output, RunError> {
    super::prepare(
        Command::new("docker")
            .args(["build", "--rm=false", "--tag", tag, "-"])
            .env("DOCKER_BUILDKIT", "0"),
        Some(dockerfile.as_bytes().to_vec()),
        None,
    )
    .map_err(|e| docker_error("couldn't run docker", e))
}

/// The lines of a build's log as miniwdl writes them, from what `docker build`
/// prints: the builder's messages and the output of the Dockerfile's commands,
/// without what the command line adds (the size of the files sent and the
/// progress of pulling the base image).
fn build_log(stdout: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pulling = false;
    // the builder ends each piece of standard error it sends with this, and
    // miniwdl splits each piece into lines
    for line in stdout
        .split('\n')
        .flat_map(|l| l.split_inclusive("\x1b[0m"))
    {
        let line = line.trim_end();
        if line.starts_with("Sending build context to Docker daemon") {
            continue;
        }
        if pulling {
            if !line.starts_with(" ---> ") {
                continue;
            }
            pulling = false;
        }
        if let Some((_, instruction)) = line.strip_prefix("Step ").and_then(|l| l.split_once(" : "))
        {
            pulling = instruction
                .split_whitespace()
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("FROM"));
        }
        if !line.is_empty() {
            lines.push(line.to_string());
        }
    }
    lines
}

/// The builder's error message from what `docker build` prints to standard
/// error (after the notice that the builder is deprecated).
fn build_error(stderr: &str) -> String {
    let stderr = match stderr.strip_prefix("DEPRECATED:") {
        Some(rest) => rest.split_once("\n\n").map_or("", |(_, after)| after),
        None => stderr,
    };
    stderr.trim().to_string()
}

/// A unique container name that says which call it's for (miniwdl's
/// `unique_service_name`).
fn unique_name(run_id: &str) -> String {
    let mut bytes = [0u8; 15];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut bytes);
    }
    let prefix: String = run_id.chars().take(34).collect();
    format!("wdl-{prefix}-{}", base32_lower(&bytes))
}

/// A `--mount` field, quoted as CSV if needed.
fn mount_field(key: &str, value: &str) -> String {
    let field = format!("{key}={value}");
    if field.contains(',') || field.contains('"') {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field
    }
}

fn bind(host: &str, container: &str, writable: bool) -> String {
    let mut spec = format!(
        "type=bind,{},{}",
        mount_field("source", host),
        mount_field("target", container)
    );
    if !writable {
        spec.push_str(",readonly");
    }
    spec
}

fn run(launch: &Launch, reporter: &Reporter, handle: &Handle) -> AttemptEnd {
    let name = unique_name(&launch.run_id);
    let mut args: Vec<String> = vec![
        "create".into(),
        "--name".into(),
        name,
        "--label".into(),
        format!("miniwdl_run_id={}", launch.run_id),
        "--workdir".into(),
        format!("{}/work", launch.container_dir),
    ];
    for m in &launch.mounts {
        args.push("--mount".into());
        args.push(bind(&m.host_path, &m.container_path, m.writable));
    }
    // A value comes from the environment `docker create` is run with, so
    // that it isn't on a command line for all to see: unless the variable is
    // one that the `docker` command would read for itself, which is given
    // here with its value instead.
    let (to_client, own): (Vec<_>, Vec<_>) = launch
        .env
        .iter()
        .cloned()
        .partition(|(k, _)| client_reads(k));
    for (k, v) in &to_client {
        args.push("-e".into());
        args.push(format!("{k}={v}"));
    }
    for (k, _) in &own {
        args.push("-e".into());
        args.push(k.clone());
    }
    if let Some(user) = &launch.user {
        args.push("--user".into());
        args.push(user.clone());
    }
    for g in &launch.groups {
        args.push("--group-add".into());
        args.push(g.clone());
    }
    if launch.cpu > 0 {
        args.push("--cpus".into());
        args.push(launch.cpu.to_string());
    }
    if launch.memory_reservation > 0 {
        args.push("--memory-reservation".into());
        args.push(launch.memory_reservation.to_string());
    }
    if launch.memory_limit > 0 {
        args.push("--memory".into());
        args.push(launch.memory_limit.to_string());
    }
    if let Some(n) = &launch.network {
        args.push("--network".into());
        args.push(n.clone());
    }
    if launch.privileged {
        args.push("--cap-add".into());
        args.push("ALL".into());
    }
    // (in place of the image's ENTRYPOINT, as miniwdl's service has it: what
    // follows the image would otherwise be the entrypoint's arguments)
    args.push("--entrypoint".into());
    args.push("/bin/sh".into());
    args.push(launch.image.clone());
    args.push("-c".into());
    // then the container's cgroup counters, which `docker logs` shows
    args.push(usage::with_probe(
        &format!(
            "{} ../command >> ../stdout.txt 2>> ../stderr.txt",
            launch.command_shell
        ),
        "",
    ));
    reporter.log(Level::Debug, msg!("docker create", args = args.clone()));
    if handle.cancelled() {
        return AttemptEnd::Failed(RunError::terminated(true));
    }
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let created = match docker(&argv, &own) {
        Ok(o) if o.ok => o.stdout,
        Ok(o) => return AttemptEnd::Failed(docker_error("docker create failed", o.stderr)),
        Err(e) => return AttemptEnd::Failed(docker_error("couldn't run docker", e)),
    };
    let id = created
        .lines()
        .last()
        .unwrap_or_default()
        .trim()
        .to_string();
    let end = run_container(&id, launch.memory_limit, reporter, handle);
    // remove the container
    match docker(&["rm", "-f", &id], &[]) {
        Ok(o) if o.ok => {}
        Ok(o) => reporter.log(
            Level::Error,
            msg!("docker container removal error", exception = o.stderr),
        ),
        Err(e) => reporter.log(
            Level::Error,
            msg!("docker container removal error", exception = e.to_string()),
        ),
    }
    let success = matches!(end, AttemptEnd::Exited(code) if launch.success_exit_code(code));
    match chown(launch, reporter) {
        Err(e) if success => AttemptEnd::Failed(e),
        Err(e) => {
            reporter.log(
                Level::Error,
                msg!("post-task chown also failed", exception = e.message),
            );
            end
        }
        Ok(()) => end,
    }
}

fn run_container(id: &str, memory_limit: i64, reporter: &Reporter, handle: &Handle) -> AttemptEnd {
    let short: String = id.chars().take(12).collect();
    if !handle.set_target(Target::Container(id.to_string())) {
        return AttemptEnd::Failed(RunError::terminated(true));
    }
    match docker(&["start", id], &[]) {
        Ok(o) if o.ok => {}
        Ok(o) => {
            reporter.log(
                Level::Error,
                msg!(
                    "docker task failed to start",
                    container = short,
                    message = o.stderr.clone()
                ),
            );
            return AttemptEnd::Failed(RunError::runtime(format!(
                "docker task failed to start: {}",
                o.stderr
            )));
        }
        Err(e) => return AttemptEnd::Failed(docker_error("couldn't run docker", e)),
    }
    reporter.log(
        Level::Notice,
        msg!("docker task running", container = short),
    );
    reporter.running();
    let started = Instant::now();
    if handle.cancelled() {
        // cancelled before the target was known to the canceller
        let _ = docker(&["kill", id], &[]);
    }
    let exit_code = match docker(&["wait", id], &[]) {
        Ok(o) if o.ok => o.stdout.trim().parse::<i64>().unwrap_or(-1),
        Ok(o) => return AttemptEnd::Failed(docker_error("docker wait failed", o.stderr)),
        Err(e) => return AttemptEnd::Failed(docker_error("couldn't run docker", e)),
    };
    let wall = started.elapsed().as_secs_f64();
    let mut usage = match docker(&["logs", id], &[]) {
        Ok(o) if o.ok => Some(usage::parse_probe(&o.stdout, wall)),
        _ => None,
    };
    // a container that couldn't run the command reports why
    let mut oom = false;
    if let Ok(o) = docker(&["inspect", "--format", "{{json .State}}", id], &[])
        && o.ok
        && let Ok(Json::Object(state)) = Json::loads(&o.stdout)
    {
        let error = state
            .iter()
            .find(|(k, _)| k == "Error")
            .map(|(_, v)| v.clone());
        if let Some(Json::Str(e)) = error
            && !e.is_empty()
        {
            reporter.log(
                Level::Error,
                msg!("docker task error", container = short, message = e.clone()),
            );
        }
        if state
            .iter()
            .any(|(k, v)| k == "OOMKilled" && *v == Json::Bool(true))
        {
            oom = true;
            reporter.log(
                Level::Warning,
                msg!("docker task out of memory", container = short),
            );
        }
    }
    // (whatever became of its counters, the next attempt needs to know)
    if oom && usage.is_none() {
        usage = Some(usage::parse_probe("", wall));
    }
    // (killed for memory before it could say what it used, it used its limit)
    if let Some(u) = &mut usage {
        if oom && u.peak_memory_bytes.is_none() && memory_limit > 0 {
            u.peak_memory_bytes = Some(memory_limit);
        }
        u.out_of_memory |= oom;
        reporter.usage(u.clone());
    }
    let state = if exit_code == 0 { "complete" } else { "failed" };
    let m = msg!("docker task exit", state = state, exit_code = exit_code);
    reporter.log(
        if exit_code == 0 {
            Level::Notice
        } else {
            Level::Error
        },
        m,
    );
    AttemptEnd::Exited(exit_code)
}

/// Give the files the command made to the invoking user (miniwdl's `chown`),
/// through a container since they may belong to root.
fn chown(launch: &Launch, reporter: &Reporter) -> Result<(), RunError> {
    // SAFETY: geteuid and getegid have no preconditions.
    let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
    if !launch.chown || launch.user.is_some() || (euid == 0 && egid == 0) {
        return Ok(());
    }
    let paste = shell_quote(&format!("{}/{}", launch.container_dir, launch.work_name));
    let script = format!(
        "(find {paste} -type d -print0 && find {paste} -type f -print0 \\\n            && find {paste} -type l -print0) \\\n            | xargs -0 -P 10 chown -Ph {euid}:{egid}"
    );
    reporter.log(
        Level::Debug,
        msg!("post-task chown", script = script.clone()),
    );
    let name = unique_name(&format!("chown-{}", launch.run_id));
    let mount = bind(&launch.host_dir, &launch.container_dir, true);
    let out = docker(
        &[
            "run", "--rm", "--name", &name, "--mount", &mount, "alpine:3", "/bin/ash", "-eo",
            "pipefail", "-c", &script,
        ],
        &[],
    )
    .map_err(|e| docker_error("couldn't run docker", e))?;
    if !out.ok {
        return Err(RunError::new(
            Class::Other("AssertionError"),
            format!(
                "post-task chown failed: {}; try setting [file_io] chown = false",
                out.stderr
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_dockerfiles() {
        let df = "FROM ubuntu:20.04\nRUN echo built > /etc/marker && echo to-stderr >&2";
        assert_eq!(
            inline_tag(df, "built"),
            "miniwdl_auto_built:d2itcamfbsq5eg2gjyhagzox"
        );
        assert_eq!(
            inline_tag(df, "call-Built-2"),
            "miniwdl_auto_built:d2itcamfbsq5eg2gjyhagzox"
        );
        assert_eq!(inline_tag(df, &"x".repeat(40)).len(), 63);
        let stdout = concat!(
            "Sending build context to Docker daemon  2.048kB\r\r\n",
            "Step 1/2 : from ubuntu:20.04\n",
            "20.04: Pulling from library/ubuntu\n",
            "Digest: sha256:8feb\n",
            " ---> 8feb4d8ca535\n",
            "Step 2/2 : RUN echo built > /etc/marker && echo to-stderr >&2\n",
            " ---> Running in eee75d30582b\n",
            "\x1b[91mto-stderr\n",
            "\x1b[0m ---> abca18412fdc\n",
            "Successfully built abca18412fdc\n",
        );
        assert_eq!(
            build_log(stdout),
            [
                "Step 1/2 : from ubuntu:20.04",
                " ---> 8feb4d8ca535",
                "Step 2/2 : RUN echo built > /etc/marker && echo to-stderr >&2",
                " ---> Running in eee75d30582b",
                "\x1b[91mto-stderr",
                "\x1b[0m",
                " ---> abca18412fdc",
                "Successfully built abca18412fdc"
            ]
        );
        assert_eq!(
            build_error(
                "DEPRECATED: The legacy builder is deprecated.\n            BuildKit is \
                 disabled.\n\nThe command '/bin/sh -c exit 3' returned a non-zero code: 3\n"
            ),
            "The command '/bin/sh -c exit 3' returned a non-zero code: 3"
        );
    }

    #[test]
    fn names_and_mounts() {
        let n = unique_name("call-hello-0-Alyssa");
        assert!(
            n.starts_with("wdl-call-hello-0-Alyssa-") && n.len() <= 63,
            "{n}"
        );
        assert_eq!(
            bind("/a,b", "/mnt/x", false),
            "type=bind,\"source=/a,b\",target=/mnt/x,readonly"
        );
    }
}
