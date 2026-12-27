//! `Agents` (et-ios docs/PLAN-multi-agent.md §4.1): which AI agent CLIs this
//! machine has, their versions, and what etd does with each.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use et_proto::agents::{builtin, version_in, AgentOnMachine, AgentProfile, AgentsInfo};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::group::{run_with_group_timeout, GRACE};
use crate::logbook::reader::state_source;
use crate::tmux::Env;

const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
/// Installs change seldom; `--version` of a node CLI takes a second.
const KEEP: Duration = Duration::from_secs(60);

/// The answer, from the last 60 s if there is one.
pub async fn info(env: &Env) -> AgentsInfo {
    static LAST: OnceLock<Mutex<Option<(Instant, AgentsInfo)>>> = OnceLock::new();
    let mut last = LAST.get_or_init(|| Mutex::new(None)).lock().await;
    if let Some((_, info)) = last.as_ref().filter(|(at, _)| at.elapsed() < KEEP) {
        return info.clone();
    }
    let info = look(env).await;
    *last = Some((Instant::now(), info.clone()));
    info
}

/// Asks each built-in agent now, all at once; in the built-in order. What
/// runs live is the daemon's to say (server/dispatch.rs).
pub async fn look(env: &Env) -> AgentsInfo {
    let mut tasks = tokio::task::JoinSet::new();
    for (i, profile) in builtin().into_iter().enumerate() {
        let env = env.clone();
        tasks.spawn(async move { (i, on_machine(&profile, &env).await) });
    }
    let mut agents = tasks.join_all().await;
    agents.sort_by_key(|(i, _)| *i);
    AgentsInfo { agents: agents.into_iter().map(|(_, agent)| agent).collect(), live: None }
}

async fn on_machine(profile: &AgentProfile, env: &Env) -> AgentOnMachine {
    let mut agent = AgentOnMachine { id: profile.id.clone(), state: "none".into(), ..Default::default() };
    let Some(path) = profile.launch.first().and_then(|program| find(program, env)) else {
        return agent;
    };
    agent.version = version(&path, &profile.version_args, env).await.or_else(|| Some(String::new()));
    agent.path = Some(path.display().to_string());
    if profile.id == "pi" {
        // Only with etd's extension: without it, which file is whose nobody
        // can say (logbook/pi.rs).
        if crate::logbook::pi::installed(env) {
            (agent.transcript, agent.state) = (true, "transcript".into());
        } else {
            agent.setup_hint = Some("etd agents setup pi --write".into());
        }
        return agent;
    }
    if let Some(state) = state_source(&profile.id) {
        agent.transcript = true;
        agent.state = state.into();
    }
    (agent.alerts, agent.setup_hint) = crate::hook::others::alerts(&profile.id, env);
    agent
}

/// `program` in the login `PATH`.
pub(crate) fn find(program: &str, env: &Env) -> Option<PathBuf> {
    let path = env.get("PATH")?;
    std::env::split_paths(path).map(|dir| dir.join(program)).find(|p| executable(p))
}

fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// The version that `program` in the login `PATH` prints.
pub(crate) async fn installed_version(program: &str, env: &Env) -> Option<String> {
    version(&find(program, env)?, &["--version".to_string()], env).await
}

/// The version it prints; None if it prints none in time.
async fn version(path: &Path, args: &[String], env: &Env) -> Option<String> {
    let mut cmd = Command::new(path);
    cmd.args(args).env_clear().envs(env).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let output = run_with_group_timeout(&mut cmd, VERSION_TIMEOUT, GRACE).await.ok()?;
    version_in(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::script;
    use std::fs;

    #[tokio::test]
    async fn finds_agents_on_the_path_with_their_versions() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "claude", "echo '2.1.4 (Claude Code)'");
        script(bin.path(), "codex", "echo 'codex-cli 0.166.0'");
        // Prints no version: installed, version unknown.
        script(bin.path(), "grok", "echo hello");
        // Not executable: not installed.
        fs::write(bin.path().join("gemini"), "x").unwrap();
        let env: Env = [
            ("PATH".to_string(), format!("/nonexistent:{}", bin.path().display())),
            ("HOME".to_string(), bin.path().display().to_string()),
        ]
        .into();

        let info = look(&env).await;
        let by_id = |id: &str| info.agents.iter().find(|a| a.id == id).unwrap().clone();
        assert_eq!(info.agents.len(), 6);
        let claude = by_id("claude");
        assert_eq!(
            (claude.version.as_deref(), claude.transcript, claude.state.as_str(), claude.alerts),
            (Some("2.1.4"), true, "own", true)
        );
        assert_eq!(claude.path, Some(bin.path().join("claude").display().to_string()));
        let codex = by_id("codex");
        assert_eq!((codex.version.as_deref(), codex.transcript, codex.state.as_str()), (Some("0.166.0"), true, "transcript"));
        assert_eq!((codex.alerts, codex.setup_hint.as_deref()), (false, Some("etd agents setup codex --write")));
        assert_eq!(by_id("grok").version.as_deref(), Some(""));
        assert_eq!(by_id("gemini").version, None);
        // No Pi: the others are as they were.
        assert_eq!(by_id("pi"), AgentOnMachine { id: "pi".into(), state: "none".into(), ..Default::default() });
    }

    #[tokio::test]
    async fn pi_reads_its_transcripts_only_with_etds_extension() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "pi", "echo 1.12.0");
        let env: Env =
            [("PATH".to_string(), bin.path().display().to_string()), ("HOME".to_string(), bin.path().display().to_string())].into();
        let pi = |info: AgentsInfo| info.agents.into_iter().find(|a| a.id == "pi").unwrap();
        let before = pi(look(&env).await);
        assert_eq!((before.version.as_deref(), before.transcript, before.state.as_str()), (Some("1.12.0"), false, "none"));
        assert_eq!((before.alerts, before.setup_hint.as_deref()), (false, Some("etd agents setup pi --write")));
        crate::logbook::pi::setup(Some("--write"), &env).unwrap();
        let after = pi(look(&env).await);
        assert_eq!((after.transcript, after.state.as_str(), after.setup_hint), (true, "transcript", None));
    }
}
