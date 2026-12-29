//! Sandbox hook. Every process the daemon starts for an agent (harness
//! sessions and `agent.exec`) goes through [`apply`].
//!
//! TODO(#9): tier 1 OS sandbox (Seatbelt on macOS, Landlock or bubblewrap
//! plus seccomp on Linux): writes only inside the workdir and mounts, no
//! secret locations, network through the allowlist, and the CPU and memory
//! limits from the spec. Today this only sets the workdir and env.

use cortadis_daemon_protocol::agent::AgentSpec;
use tokio::process::Command;

pub fn apply(spec: &AgentSpec, workdir: &str, cmd: &mut Command) {
    cmd.current_dir(workdir)
        .envs(&spec.env)
        .env("CORTADIS_AGENT", &spec.name)
        .env("CORTADIS_ISOLATION", spec.isolation.as_str())
        .env("CORTADIS_NETWORK", spec.network.as_str());
}
