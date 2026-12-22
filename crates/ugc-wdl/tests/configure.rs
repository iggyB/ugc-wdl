use std::path::PathBuf;
use std::process::Command;

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ugc_wdl(home: &PathBuf) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ugc-wdl"));
    cmd.env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_DIRS", home.join("etc"));
    cmd
}

#[test]
fn configure_show_prints_non_default_options_like_miniwdl() {
    let dir = scratch_dir("configure_show");
    let cfg = dir.join("t.cfg");
    std::fs::write(
        &cfg,
        "[scheduler]\ntask_concurrency = 4\n[call_cache]\nget = true\n",
    )
    .unwrap();

    let out = ugc_wdl(&dir)
        .env("MINIWDL__FILE_IO__ROOT", "/data")
        .args(["configure", "--show"])
        .arg(&cfg)
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Same text `miniwdl configure --show t.cfg` prints to stdout (miniwdl 1.15.0).
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "\n[call_cache]\nget = true\n\n[file_io]\nroot = /data\n\n[scheduler]\ntask_concurrency = 4\n"
    );
}

#[test]
fn configure_show_finds_xdg_config_home_file() {
    let dir = scratch_dir("configure_xdg");
    std::fs::create_dir_all(dir.join(".config")).unwrap();
    std::fs::write(
        dir.join(".config/miniwdl.cfg"),
        "\n[scheduler]\ncontainer_backend = slurm_singularity\n",
    )
    .unwrap();

    let out = ugc_wdl(&dir)
        .args(["configure", "--show"])
        .output()
        .unwrap();

    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "\n[scheduler]\ncontainer_backend = slurm_singularity\n"
    );
}

#[test]
fn configure_needs_a_terminal_to_ask() {
    let dir = scratch_dir("configure_terminal");
    let out = ugc_wdl(&dir)
        .arg("configure")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("`ugc-wdl configure` is for interactive use")
    );
    assert!(!dir.join(".config/miniwdl.cfg").exists());
}

#[test]
fn run_rejects_unknown_backend() {
    let dir = scratch_dir("run_backend");
    let cfg = dir.join("t.cfg");
    std::fs::write(&cfg, "[scheduler]\ncontainer_backend = kubernetes\n").unwrap();

    let out = ugc_wdl(&dir)
        .args(["run", "hello.wdl", "--cfg"])
        .arg(&cfg)
        .output()
        .unwrap();

    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unknown container_backend `kubernetes`")
    );
}
