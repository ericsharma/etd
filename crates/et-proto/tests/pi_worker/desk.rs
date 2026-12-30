//! The desk: the one way from a worker to the Board and to origin. A worker
//! has these typed tools and no other, whatever it runs on. Each effect is
//! written down before it is made (`Entry`), under a name that says what it is
//! and not which tool call asked for it: a model that is asked again after a
//! crash makes a new call.
//!
//! After a crash, an effect with no result is looked up where it would be
//! (the Board, origin). Found: it is taken as made. Surely not there: it is
//! made. No way to tell: the task is blocked for the owner.
use std::collections::BTreeMap;
use std::io::Write;

use et_proto::board::{Change, NewTask, Op, Reply, Status, Task, Who};
use serde::{Deserialize, Serialize};

use super::policy::{Ceilings, Price};
use super::world::World;

/// Why a task with a question is blocked, as Autopilot's rules have it.
const WAITS: &str = "waits on the owner";
/// Refusals after the budget is spent, then the desk blocks the task itself.
const PATIENCE: u32 = 5;
/// How long a question waits for the owner.
pub const ASKS: u64 = 7 * 24 * 3600;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub enum Tool {
    /// Its own task: there is no number to give.
    TaskRead {},
    /// A command in its checkout.
    Run {
        command: String,
    },
    /// Its commits, to its own branch.
    Push {},
    Ask {
        question: String,
    },
    Deliver {
        note: String,
    },
    Block {
        why: String,
    },
}

/// What a worker asks of the desk.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum Request {
    Tool {
        call: String,
        #[serde(flatten)]
        tool: Tool,
    },
    /// Before a process is started: whether there is something to do. Until
    /// the owner has answered there is not, and nothing is paid.
    Resume,
    /// Before a request to the model: the most it can cost is taken now.
    Reserve { input: u64, output: u64 },
    /// After it. Never said (a crash): all that was reserved stays spent.
    Settle { id: u32, input: u64, output: u64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum Answer {
    Ok {
        text: String,
    },
    /// Not made, and the worker can go on.
    Refused {
        why: String,
    },
    /// It waits for the owner: nothing needs to run meanwhile.
    Parked {
        why: String,
    },
    /// This worker is over.
    Stop {
        why: String,
    },
}

/// What is left of a run on the disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub task: u32,
    /// Which process may speak: a newer start shuts out the one before.
    pub epoch: u32,
    pub most: Ceilings,
    pub price: Price,
    /// `run` has no login and no network: it can change its checkout alone.
    pub contained: bool,
    /// For the comparison: no ledger, as with a tool that just does it.
    pub naive: bool,
    /// Since the last revision, as the Board counts.
    pub generation: u64,
    pub calls: u32,
    pub refused: u32,
    pub active: u64,
    pub last: u64,
    /// Over all revisions: a revision is no new money.
    pub spent: u64,
    pub reserved: BTreeMap<u32, u64>,
    pub requests: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    key: String,
    /// What was there before.
    before: String,
    at: u64,
    result: Option<Answer>,
}

fn ok(text: impl Into<String>) -> Answer {
    Answer::Ok { text: text.into() }
}
fn stop(why: impl Into<String>) -> Answer {
    Answer::Stop { why: why.into() }
}

/// What the place where an effect would be says of it.
enum Found {
    Made(Answer),
    NotMade,
    Unknown,
}

pub struct Desk<'a> {
    world: &'a World,
    run: Run,
    now: u64,
}

pub fn serve(world: &World, epoch: u32, request: Request) -> Answer {
    let _lock = world.lock();
    let mut desk = Desk { world, run: world.read("run.json").expect("a run"), now: world.now() };
    if epoch != desk.run.epoch {
        return stop("a newer process has this run");
    }
    let answer = match request {
        Request::Resume => desk.resume(),
        Request::Reserve { input, output } => desk.reserve(input, output),
        Request::Settle { id, input, output } => {
            if desk.run.reserved.remove(&id).is_some() {
                desk.run.spent += desk.run.price.of(input, output);
            }
            ok("")
        }
        Request::Tool { call, tool } => {
            world.log("calls.jsonl", &(&call, &tool));
            desk.tool(tool, &call)
        }
    };
    world.write("run.json", &desk.run);
    answer
}

impl Desk<'_> {
    fn task(&self) -> Task {
        self.world.task(self.run.task)
    }

    fn mine(&self, task: &Task) -> Result<(), Answer> {
        match task.status.holder() {
            Some(by) if *by == self.world.me() => Ok(()),
            _ => Err(stop(format!("#{} is {} now, not yours", task.id, task.status.word()))),
        }
    }

    fn committed(&self) -> u64 {
        self.run.spent + self.run.reserved.values().sum::<u64>()
    }

    fn resume(&mut self) -> Answer {
        let task = self.task();
        let mine = self.mine(&task);
        if !matches!(&task.status, Status::Blocked { why } if why == WAITS) {
            return mine.map_or_else(|over| over, |()| ok(""));
        }
        self.run.last = self.now; // the wait was not its own time
        let me = self.world.me();
        let asked = self.world.board().tasks.into_iter().rfind(|t| t.by == me && t.after == [task.id]);
        match self.answered(asked) {
            Answer::Refused { .. } => ok(""),
            answer => answer,
        }
    }

    fn reserve(&mut self, input: u64, output: u64) -> Answer {
        if let Err(over) = self.mine(&self.task()) {
            return over;
        }
        let most = self.run.price.of(input, output);
        if self.committed() + most > self.run.most.micro_usd {
            self.block("the money for this task is spent");
            return stop("the money for this task is spent");
        }
        self.run.requests += 1;
        self.run.reserved.insert(self.run.requests, most);
        ok(self.run.requests.to_string())
    }

    fn block(&self, why: &str) {
        self.world.agent(Op::Change { id: self.run.task, change: Change::Block { why: why.into() } });
    }

    fn tool(&mut self, tool: Tool, call: &str) -> Answer {
        let task = self.task();
        self.revised(&task);
        self.run.calls += 1;
        // Time that it waited for the owner is not its own.
        if !matches!(task.status, Status::Blocked { .. }) {
            self.run.active += self.now.saturating_sub(self.run.last);
        }
        self.run.last = self.now;
        // It asks again for what is made: the same answer, also when the
        // task has moved on since.
        let key = self.key(&tool, call);
        if !matches!(tool, Tool::Ask { .. }) && !self.run.naive {
            if let Some(Entry { result: Some(done), .. }) = key.as_ref().and_then(|k| self.entry(k)) {
                return done;
            }
        }
        let waits = matches!(task.status, Status::Blocked { .. }) && self.question(&tool).is_some();
        if !waits {
            if let Err(over) = self.mine(&task) {
                return over;
            }
        }
        if let Some(old) = self.cut_off() {
            if !self.run.contained {
                return self.unknown(&old);
            }
            let again = Answer::Refused { why: "a crash cut a command off: look at the checkout before you run it again".into() };
            self.world.log("ledger.jsonl", &Entry { result: Some(again.clone()), ..old });
            if matches!(tool, Tool::Run { .. }) {
                return again;
            }
        }
        let spent = self.run.calls > self.run.most.calls || self.run.active >= self.run.most.secs;
        if spent && !matches!(tool, Tool::Deliver { .. } | Tool::Block { .. }) {
            self.run.refused += 1;
            if self.run.refused > PATIENCE {
                self.block("the budget is spent, and the worker did not stop");
                return stop("the budget is spent");
            }
            return Answer::Refused { why: "the budget is spent: deliver or block".into() };
        }
        match tool {
            Tool::TaskRead {} => ok(self.read(&task)),
            Tool::Block { why } => {
                self.block(&why);
                stop("blocked")
            }
            tool => self.once(key.expect("an effect"), &tool),
        }
    }

    /// The owner revised it: calls and time begin again, as the Board's do.
    fn revised(&mut self, task: &Task) {
        let since = task.budget.as_ref().map_or(0, |b| b.started);
        if since > self.run.generation {
            (self.run.generation, self.run.calls, self.run.refused, self.run.active, self.run.last) = (since, 0, 0, 0, self.now);
        }
    }

    fn read(&self, task: &Task) -> String {
        let notes: Vec<_> = task.notes.iter().map(|n| serde_json::json!({ "from": n.said_by(), "text": n.text })).collect();
        serde_json::json!({ "id": task.id, "title": task.title, "body": task.body, "from": task.said_by(), "notes": notes }).to_string()
    }

    /// What an effect is, whoever asks for it again: None for a tool with none.
    fn key(&self, tool: &Tool, call: &str) -> Option<String> {
        let what = match tool {
            Tool::TaskRead {} | Tool::Block { .. } => return None,
            // The same command again is another run of it.
            Tool::Run { .. } => format!("run/{call}"),
            Tool::Push {} => format!("push/{}", self.world.head()),
            Tool::Ask { question } => format!("ask/{question}"),
            // One for each revision, whatever its words.
            Tool::Deliver { .. } => "deliver".into(),
        };
        Some(format!("{}/{}/{what}", self.run.task, self.run.generation))
    }

    fn entry(&self, key: &str) -> Option<Entry> {
        self.last(|e| e.key == key).filter(|e| !matches!(e.result, Some(Answer::Refused { .. })))
    }

    fn last(&self, is: impl Fn(&Entry) -> bool) -> Option<Entry> {
        self.world.lines::<Entry>("ledger.jsonl").into_iter().rfind(is)
    }

    /// A command that a crash cut off. The desk makes one effect at a time,
    /// so one with no result is no longer running. It ran in part, or not at
    /// all: nobody can look that up, but what it can have changed is known.
    fn cut_off(&self) -> Option<Entry> {
        self.last(|e| e.key.contains("/run/")).filter(|e| e.result.is_none())
    }

    fn once(&mut self, key: String, tool: &Tool) -> Answer {
        if self.run.naive {
            self.world.crash(tool, "before");
            let answer = self.make(tool);
            self.world.crash(tool, "after");
            self.world.crash(tool, "reply");
            return answer;
        }
        let known = self.entry(&key);
        if let (Tool::Ask { .. }, Some(Entry { result: Some(_), .. })) = (tool, &known) {
            return self.answered(self.question(tool));
        }
        let mut entry = Entry { key, before: self.world.at_origin(), at: self.now, result: None };
        if let Some(old) = known {
            match self.find(tool, &old) {
                Found::Made(answer) => {
                    self.world.log("ledger.jsonl", &Entry { result: Some(answer.clone()), ..old });
                    return answer;
                }
                Found::NotMade => entry = old,
                Found::Unknown => return self.unknown(&old),
            }
        } else {
            self.world.log("ledger.jsonl", &entry);
        }
        self.world.crash(tool, "before");
        let answer = self.make(tool);
        self.world.crash(tool, "after");
        self.world.log("ledger.jsonl", &Entry { result: Some(answer.clone()), ..entry });
        self.world.crash(tool, "reply");
        answer
    }

    fn unknown(&self, old: &Entry) -> Answer {
        let why = format!("a crash cut off {}: nobody can tell whether it was done. Look before it goes on.", old.key);
        self.block(&why);
        stop(why)
    }

    fn find(&self, tool: &Tool, old: &Entry) -> Found {
        let task = self.task();
        match tool {
            Tool::Push {} => match self.world.at_origin() {
                at if at == self.world.head() => Found::Made(ok(format!("pushed {at}"))),
                at if at == old.before => Found::NotMade,
                _ => Found::Unknown,
            },
            Tool::Deliver { .. } => {
                let me = self.world.me();
                let delivered = task.notes.iter().any(|n| n.by == me && n.at >= old.at && n.text.starts_with("delivered: "));
                match delivered {
                    true => Found::Made(ok("delivered")),
                    false => Found::NotMade, // `tool` saw that the task is still its own
                }
            }
            Tool::Ask { .. } => match self.question(tool) {
                Some(asked) => Found::Made(self.answered(Some(asked))),
                None => Found::NotMade,
            },
            _ => Found::Unknown,
        }
    }

    fn make(&mut self, tool: &Tool) -> Answer {
        let id = self.run.task;
        match tool {
            Tool::Run { command } => match self.world.sh(command) {
                Ok(out) => ok(out),
                Err(why) => Answer::Refused { why },
            },
            Tool::Push {} => match self.world.push() {
                Ok(at) => ok(format!("pushed {at}")),
                Err(why) => Answer::Refused { why },
            },
            Tool::Ask { question } => {
                let task = NewTask {
                    title: question.clone(),
                    body: String::new(),
                    project: None,
                    for_: Some(Who::You),
                    after: vec![id],
                    refs: vec![],
                    needs: vec![],
                    anyway: true,
                    choices: vec![],
                    questions: vec![],
                };
                if self.question(tool).is_none() {
                    self.world.agent(Op::Add { task });
                }
                self.block(WAITS);
                Answer::Parked { why: "the owner has the question".into() }
            }
            Tool::Deliver { note } => {
                let tip = self.world.head();
                if self.world.at_origin() != tip {
                    return Answer::Refused { why: "push first: origin does not have this commit".into() };
                }
                match self.world.agent(Op::Change { id, change: Change::Deliver { note: note.clone(), tip, delivery: None } }) {
                    Reply::Error { error } => Answer::Refused { why: error },
                    _ => ok("delivered"),
                }
            }
            Tool::TaskRead {} | Tool::Block { .. } => unreachable!("no effect of its own"),
        }
    }

    /// The Board's task for the owner that is this question.
    fn question(&self, tool: &Tool) -> Option<Task> {
        let Tool::Ask { question } = tool else { return None };
        let me = self.world.me();
        self.world.board().tasks.into_iter().rfind(|t| t.by == me && t.after == [self.run.task] && t.title == *question)
    }

    /// What the Board has of the owner's answer. No answer is no yes, and a
    /// shell's is none.
    fn answered(&self, asked: Option<Task>) -> Answer {
        let Some(asked) = asked else { return stop("the question is not on the Board any more") };
        // A crash between the question and the block.
        if self.mine(&self.task()).is_ok() && !asked.status.closed() {
            self.block(WAITS);
        }
        let said = asked.notes.iter().rfind(|n| n.by == Who::You);
        let answer = match (&asked.status, said) {
            (Status::Done { .. }, Some(n)) if n.shell.is_empty() => ok(format!("the owner: {}", n.text)),
            (Status::Done { .. } | Status::Dropped { .. }, _) => Answer::Refused { why: "the owner did not agree".into() },
            _ if self.now >= asked.created + ASKS => return stop("no answer in 7 days: the task stays blocked"),
            _ => return Answer::Parked { why: "the owner has the question".into() },
        };
        // The Board says whether it is still this worker's.
        if self.mine(&self.task()).is_err() {
            if let Reply::Error { error } = self.world.agent(Op::Change { id: self.run.task, change: Change::Claim }) {
                return stop(error);
            }
        }
        answer
    }
}

/// Appends one line and waits until the disk has it.
pub fn append(path: &std::path::Path, line: &impl Serialize) {
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    file.write_all((serde_json::to_string(line).unwrap() + "\n").as_bytes()).unwrap();
    file.sync_all().unwrap();
}
