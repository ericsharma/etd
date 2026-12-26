//! A long run (a report, a meta run) and its askers: at most one goes on,
//! each who asks meanwhile joins it, and it goes on when they leave.
use std::future::Future;
use std::time::Duration;

use anyhow::bail;
use et_proto::{write_frame, Response};
use iroh::endpoint::SendStream;
use serde::Serialize;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::watch;
use tracing::warn;

/// A `ReportProgress` frame at least this often, so the asker knows the run
/// goes on (one call of the model takes 1–3 min).
const HEARTBEAT: Duration = Duration::from_secs(10);

/// Told the stage, and how much of it is done.
pub(crate) type Progress<'a> = &'a (dyn Fn(&str, u32, u32) + Send + Sync);

/// A run, as its askers see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Run {
    Working { stage: String, done: u32, total: u32 },
    Done(Result<String, String>),
}

/// The run's end of the channel. Its askers always get a `Done`: a run that
/// panics drops this, and without one the last `Working` would stay for good
/// and each later Refresh would join a run that is not there (Board #264).
#[derive(Debug)]
pub(crate) struct Runner(watch::Sender<Run>);

impl Runner {
    pub(crate) fn working(&self, stage: &str, done: u32, total: u32) {
        self.0.send_replace(Run::Working { stage: stage.into(), done, total });
    }

    /// The run's end: what it `made`, as JSON, or why not. `what` is for the
    /// log.
    pub(crate) fn done(self, what: &str, made: anyhow::Result<impl Serialize>) {
        let made = made.and_then(|made| Ok(serde_json::to_string(&made)?)).map_err(|e| {
            warn!("{what}: {e:#}");
            format!("{e:#}")
        });
        self.0.send_replace(Run::Done(made));
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.0.send_if_modified(|run| {
            let ended = matches!(run, Run::Done(_));
            if !ended {
                *run = Run::Done(Err("the run stopped before its end (a bug: see etd's log); try again".into()));
            }
            !ended
        });
    }
}

/// The run in `slot`, if it still goes on.
pub(crate) fn going_on(slot: Option<&watch::Receiver<Run>>) -> Option<watch::Receiver<Run>> {
    slot.filter(|r| !matches!(*r.borrow(), Run::Done(_))).cloned()
}

/// The run in `slot` that still goes on, else a new one: `make`, in its own
/// task, so it goes on if the asker leaves.
pub(crate) fn join_or_start<F>(
    slot: &mut Option<watch::Receiver<Run>>,
    (stage, total): (&str, u32),
    make: impl FnOnce(Runner) -> F,
) -> watch::Receiver<Run>
where
    F: Future<Output = ()> + Send + 'static,
{
    if let Some(run) = going_on(slot.as_ref()) {
        return run;
    }
    let (tx, rx) = watch::channel(Run::Working { stage: stage.into(), done: 0, total });
    *slot = Some(rx.clone());
    tokio::spawn(make(Runner(tx)));
    rx
}

/// Shows `run` to its asker as it goes on (`ReportProgress`), until its end:
/// the JSON it made, as `answer` puts it. None: the asker left.
pub(crate) async fn follow(
    mut run: watch::Receiver<Run>,
    send: &mut SendStream,
    answer: impl FnOnce(String) -> Response,
) -> Option<Response> {
    loop {
        let now = run.borrow_and_update().clone();
        match now {
            Run::Done(Ok(json)) => return Some(answer(json)),
            Run::Done(Err(e)) => return Some(Response::Error(e)),
            Run::Working { stage, done, total } => {
                write_frame(send, &Response::ReportProgress { stage, done, total }).await.ok()?;
            }
        }
        if let Ok(Err(_)) = tokio::time::timeout(HEARTBEAT, run.changed()).await {
            return Some(Response::Error("the run stopped".into()));
        }
    }
}

/// Waits for the run's end. True: it made something.
pub(crate) async fn ended(mut run: watch::Receiver<Run>) -> bool {
    run.wait_for(|run| matches!(run, Run::Done(_))).await.is_ok_and(|run| matches!(*run, Run::Done(Ok(_))))
}

/// `work` of a command in a terminal, until Ctrl-C or SIGTERM. The model has
/// a process group of its own, so it gets no Ctrl-C itself: it is stopped
/// when `work` is dropped.
pub(crate) async fn until_stopped<T>(work: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        made = work => made,
        _ = tokio::signal::ctrl_c() => bail!("stopped"),
        _ = term.recv() => bail!("stopped"),
    }
}
