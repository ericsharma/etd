//! A script of the Board on any machine of the network.
use std::time::Duration;

use anyhow::{bail, Context};
use et_proto::{read_frame, write_frame, Request, Response};

use super::gate::Here;
use super::store::Store;
use super::FORWARD_TIMEOUT;

/// Runs `script` on `machine` (`Exec`, in its daemon's login environment).
pub(super) async fn run_on(here: &Here<'_>, store: &Store, machine: &str, script: &str) -> anyhow::Result<()> {
    output_on(here, store, machine, script, FORWARD_TIMEOUT).await.map(drop)
}

/// `run_on`, with what the script printed.
pub(super) async fn output_on(here: &Here<'_>, store: &Store, machine: &str, script: &str, wait: Duration) -> anyhow::Result<String> {
    match exec_on(here, store, machine, script, wait).await? {
        (Some(0), output) => Ok(output),
        (exit_code, output) => {
            let code = exit_code.map_or("a signal".to_string(), |c| format!("exit {c}"));
            bail!("{machine}: {code}: {}", output.trim())
        }
    }
}

/// In an error: the machine could not be reached (off, asleep, or its etd is
/// stopped), so the work can wait until it is back.
#[derive(Debug)]
struct Off;

impl std::fmt::Display for Off {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("off or asleep")
    }
}

pub(super) fn is_off(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Off>().is_some()
}

/// `script` on `machine`: its exit code (`None`: a signal) and what it printed.
/// `wait`: for an answer from another machine.
pub(super) async fn exec_on(
    here: &Here<'_>,
    store: &Store,
    machine: &str,
    script: &str,
    wait: Duration,
) -> anyhow::Result<(Option<i32>, String)> {
    let response = if machine == here.own {
        let env = match store.env.get() {
            Some(env) => env.clone(),
            None => crate::tmux::login_env().await,
        };
        crate::ops::exec(&env, script).await
    } else {
        let id = crate::local::machine(here.paths, here.endpoint.id(), machine)?;
        let asked = async {
            let conn = here.connections.to(here.endpoint, id).await.map_err(|e| e.context(Off))?;
            let answer = async {
                let (mut send, mut recv) = conn.open_bi().await?;
                write_frame(&mut send, &Request::Exec { script: script.to_string() }).await?;
                send.finish()?;
                read_frame::<Response>(&mut recv).await?.context("no answer")
            };
            // An open connection to a machine that fell asleep ends within
            // 15 s (`local::IDLE_TIMEOUT`).
            answer.await.map_err(|e| if conn.close_reason().is_some() { e.context(Off) } else { e })
        };
        tokio::time::timeout(wait, asked).await.with_context(|| format!("{machine} did not answer in {} s", wait.as_secs()))??
    };
    match response {
        Response::ExecResult { output, exit_code, .. } => Ok((exit_code, String::from_utf8_lossy(&output).into_owned())),
        Response::Error(e) => bail!("{machine}: {e}"),
        other => bail!("{machine}: unexpected answer {other:?}"),
    }
}
