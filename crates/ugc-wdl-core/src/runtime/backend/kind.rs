//! The names of the backends, as `[scheduler] container_backend` has them.

use std::fmt;
use std::str::FromStr;

/// A value of `[scheduler] container_backend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// Run the task command directly on this host, without a container.
    Local,
    /// `docker run`. miniwdl's `docker_swarm` is accepted as an alias.
    Docker,
    Podman,
    Udocker,
    Singularity,
    /// Submit each task to Slurm and run it in Singularity/Apptainer, compatible
    /// with the miniwdl-slurm plugin.
    SlurmSingularity,
    /// Submit each task to Slurm and run it directly on the node.
    SlurmLocal,
}

impl BackendKind {
    pub const ALL: [BackendKind; 7] = [
        BackendKind::Local,
        BackendKind::Docker,
        BackendKind::Podman,
        BackendKind::Udocker,
        BackendKind::Singularity,
        BackendKind::SlurmSingularity,
        BackendKind::SlurmLocal,
    ];

    pub fn name(self) -> &'static str {
        match self {
            BackendKind::Local => "local",
            BackendKind::Docker => "docker",
            BackendKind::Podman => "podman",
            BackendKind::Udocker => "udocker",
            BackendKind::Singularity => "singularity",
            BackendKind::SlurmSingularity => "slurm_singularity",
            BackendKind::SlurmLocal => "slurm_local",
        }
    }

    /// Whether the backend runs tasks through Slurm, so host CPU and memory
    /// limits don't apply.
    pub fn is_cluster(self) -> bool {
        matches!(
            self,
            BackendKind::SlurmSingularity | BackendKind::SlurmLocal
        )
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownBackend(pub String);

impl fmt::Display for UnknownBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let known: Vec<&str> = BackendKind::ALL.iter().map(|b| b.name()).collect();
        write!(
            f,
            "unknown container_backend `{}` (expected one of: {})",
            self.0,
            known.join(", ")
        )
    }
}

impl std::error::Error for UnknownBackend {}

impl FromStr for BackendKind {
    type Err = UnknownBackend;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "docker_swarm" => Ok(BackendKind::Docker),
            _ => BackendKind::ALL
                .into_iter()
                .find(|b| b.name() == s)
                .ok_or_else(|| UnknownBackend(s.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_miniwdl_and_plugin_names() {
        assert_eq!("docker_swarm".parse(), Ok(BackendKind::Docker));
        assert_eq!(
            "slurm_singularity".parse(),
            Ok(BackendKind::SlurmSingularity)
        );
        for kind in BackendKind::ALL {
            assert_eq!(kind.name().parse(), Ok(kind));
        }
        let err = "swarm".parse::<BackendKind>().unwrap_err();
        assert!(
            err.to_string()
                .starts_with("unknown container_backend `swarm`")
        );
    }
}
