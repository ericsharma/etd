//! `AgentStatus` (et-ios plans/004 Phase B): each agent's login, its limits
//! and its running processes on this machine, for the apps' Agents page.
//! It replaces the jq/curl script that the apps ran on each machine.
//!
//! A login's token stays on this machine: etd reads it, sends it only to
//! that agent's own API, in a header, and never puts it in a process's
//! arguments, where `ps` shows it to every account (Board #207). An agent
//! with no usage API gets "no usage report", never an estimate.
use std::collections::HashMap;
use std::future::Future;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use et_proto::agents::{AgentLogin, AgentStatus};
use tokio::sync::Mutex;

use crate::tmux::Env;

mod logins;
mod running;

/// A usage API is asked at most this often for one login, however many
/// devices ask etd.
const KEEP: Duration = Duration::from_secs(50);
/// After "rate limited", the API is left alone this long.
const RATE_WAIT: Duration = Duration::from_secs(300);

/// The answer, now.
pub async fn status(env: &Env, skip_usage: &[String]) -> AgentStatus {
    let asker = Asker { skip: skip_usage.to_vec() };
    let (logins, processes) = tokio::join!(logins::all(env, &asker), running::all(env));
    AgentStatus { logins, processes }
}

/// What a usage API answered.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Answer {
    Limits { limits: Vec<et_proto::agents::AgentLimit>, plan: Option<String> },
    Failed { error: String, rate_limited: bool },
}

/// Asks the usage APIs: not for the agents the asker skips, and not again
/// within `KEEP` (`RATE_WAIT` after a rate limit) for the same login.
pub(crate) struct Asker {
    skip: Vec<String>,
}

type Asked = HashMap<String, (Instant, Answer, u64)>;

impl Asker {
    pub(crate) async fn usage(&self, login: &mut AgentLogin, ask: impl Future<Output = Answer>) {
        if self.skip.contains(&login.agent) {
            login.usage = "skipped".into();
            return;
        }
        static ASKED: OnceLock<Mutex<Asked>> = OnceLock::new();
        let key = format!("{}:{}", login.agent, login.account.as_ref().or(login.email.as_ref()).map_or("", |s| s.as_str()));
        let mut asked = ASKED.get_or_init(Default::default).lock().await;
        let fresh = |(at, answer, _): &(Instant, Answer, u64)| {
            let limited = matches!(answer, Answer::Failed { rate_limited: true, .. });
            at.elapsed() < if limited { RATE_WAIT } else { KEEP }
        };
        let (answer, when) = match asked.get(&key).filter(|entry| fresh(entry)) {
            Some((_, answer, when)) => (answer.clone(), *when),
            None => {
                let answer = ask.await;
                let when = crate::config::now_secs();
                asked.insert(key, (Instant::now(), answer.clone(), when));
                (answer, when)
            }
        };
        login.usage = "api".into();
        match answer {
            Answer::Limits { limits, plan } => {
                login.as_of = Some(when);
                login.limits = limits;
                login.plan = plan.or(login.plan.take());
            }
            Answer::Failed { error, rate_limited } => {
                login.error = Some(error);
                login.rate_limited = rate_limited;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(agent: &str, email: &str) -> AgentLogin {
        AgentLogin { agent: agent.into(), email: Some(email.into()), ..Default::default() }
    }

    #[tokio::test]
    async fn a_login_is_asked_once_a_minute_and_a_skipped_one_never() {
        let asker = Asker { skip: vec!["grok".into()] };
        let asks = std::sync::atomic::AtomicU32::new(0);
        let ask = || async {
            asks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Answer::Limits { limits: vec![Default::default()], plan: Some("Plus".into()) }
        };
        let mut first = login("test-agent", "a@x");
        asker.usage(&mut first, ask()).await;
        let mut again = login("test-agent", "a@x");
        asker.usage(&mut again, ask()).await;
        assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!((again.usage.as_str(), again.limits.len(), again.plan.as_deref()), ("api", 1, Some("Plus")));
        assert!(again.as_of.is_some() && again.as_of == first.as_of);
        // Another login of the same agent is its own.
        asker.usage(&mut login("test-agent", "b@x"), ask()).await;
        assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 2);

        let mut skipped = login("grok", "a@x");
        asker.usage(&mut skipped, ask()).await;
        assert_eq!((skipped.usage.as_str(), skipped.limits.len()), ("skipped", 0));
        assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_failure_says_why_and_keeps_no_limits() {
        let asker = Asker { skip: vec![] };
        let mut failed = login("test-failing", "a@x");
        asker.usage(&mut failed, async { Answer::Failed { error: "expired".into(), rate_limited: true } }).await;
        assert_eq!((failed.error.as_deref(), failed.rate_limited, failed.as_of), (Some("expired"), true, None));
    }
}
