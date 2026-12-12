//! Tear model: `DurableLog` against the Durable Streams Protocol's
//! idempotent-producer and closure rules (PROTOCOL.md §4.1, §5.2.1, §5.3),
//! upstream `durable-streams/durable-streams` at the pin in
//! `docs/parity/upstream.toml`.
//!
//! Two hosts run the same action: `mem` ([`MemLog`]) and `file`
//! ([`FileLog`], which can also be reopened from disk). Every reply is judged
//! against the protocol's validation table, given only what the test has
//! already seen accepted, and the two kernels must give the same answer.
//!
//! The test state is the producer state the protocol defines and nothing
//! more: per producer the current `(epoch, last_seq)`, plus the closing
//! triple. It is what a reply must be judged against; it is not a second log.

use std::collections::BTreeMap;
use std::path::PathBuf;

use elm_effect_journal::durable_log::{AppendError, DurableLog, FileLog, MemLog, Offset};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tear_host::{Choice, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World, g};

/// Producers the model draws from. Two are enough to interleave.
const PRODUCERS: [&str; 2] = ["a", "b"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Action {
    /// `POST` with producer headers.
    Append {
        p: String,
        epoch: u64,
        seq: u64,
        body: u64,
    },
    /// `POST` with producer headers and `Stream-Closed: true`.
    AppendClose {
        p: String,
        epoch: u64,
        seq: u64,
        body: u64,
    },
    /// `POST` with `Stream-Closed: true` and no body.
    Close,
    /// Retention: drop records before the record at `at` (mod the length).
    Compact { at: u64 },
    /// Restart: the file kernel is closed and reopened; memory is unchanged.
    Reopen,
}

/// A protocol-level verdict, independent of the kernel's error type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
    /// 200: a fresh append at this offset.
    Ok { offset: String },
    /// Compaction or reopen happened (or was a no-op).
    Done,
    /// The kernel's error, by variant name.
    Err { error: String },
}

fn envelope(p: &str, epoch: u64, seq: u64, body: u64) -> String {
    json!({
        "v": 1,
        "producer": { "producer_id": p, "epoch": epoch, "seq": seq },
        "payload": { "body": body },
    })
    .to_string()
}

fn variant(e: &AppendError) -> String {
    match e {
        AppendError::NotAnEnvelope(_) => "not_an_envelope",
        AppendError::PartialIdentity => "partial_identity",
        AppendError::UnknownVersion(_) => "unknown_version",
        AppendError::SeqGap { .. } => "seq_gap",
        AppendError::StaleEpoch { .. } => "stale_epoch",
        AppendError::PayloadMismatch { .. } => "payload_mismatch",
        AppendError::UnknownOffset => "unknown_offset",
        AppendError::Storage(_) => "storage",
        AppendError::Unavailable(_) => "unavailable",
        AppendError::Closed => "closed",
    }
    .to_string()
}

fn offset_reply(r: Result<Offset, AppendError>) -> Reply {
    match r {
        Ok(Offset::At(o)) => Reply::Ok { offset: o },
        Ok(other) => Reply::Err {
            error: format!("sentinel offset minted: {other:?}"),
        },
        Err(e) => Reply::Err { error: variant(&e) },
    }
}

/// One kernel under test.
pub enum Kernel {
    Mem(MemLog),
    File { log: Option<FileLog>, path: PathBuf },
}

impl Kernel {
    fn log(&self) -> &dyn DurableLog {
        match self {
            Kernel::Mem(log) => log,
            Kernel::File { log, .. } => log.as_ref().expect("file log open"),
        }
    }

    fn apply(&mut self, action: Action) -> Result<Reply, Failure> {
        Ok(match action {
            Action::Append {
                p,
                epoch,
                seq,
                body,
            } => offset_reply(self.log().append_json(&envelope(&p, epoch, seq, body))),
            Action::AppendClose {
                p,
                epoch,
                seq,
                body,
            } => offset_reply(
                self.log()
                    .append_json_and_close(&envelope(&p, epoch, seq, body)),
            ),
            Action::Close => match self.log().close() {
                Ok(()) => Reply::Done,
                Err(e) => Reply::Err { error: variant(&e) },
            },
            Action::Compact { at } => {
                let records = self
                    .log()
                    .read_from(&Offset::Start)
                    .map_err(|e| Failure::assert("read", format!("read failed: {e}")))?;
                if records.is_empty() {
                    Reply::Done
                } else {
                    let (offset, _) = &records[(at as usize) % records.len()];
                    match self.log().compact_before(offset) {
                        Ok(_) => Reply::Done,
                        Err(e) => Reply::Err { error: variant(&e) },
                    }
                }
            }
            Action::Reopen => {
                if let Kernel::File { log, path } = self {
                    drop(log.take());
                    *log =
                        Some(FileLog::open(path.clone()).map_err(|e| {
                            Failure::assert("reopen", format!("reopen failed: {e}"))
                        })?);
                }
                Reply::Done
            }
        })
    }

    fn snapshot(&self) -> Value {
        let records: Vec<Value> = self
            .log()
            .read_from(&Offset::Start)
            .map(|rs| {
                rs.into_iter()
                    .map(|(o, m)| {
                        let Offset::At(o) = o else {
                            return json!(null);
                        };
                        json!([o, m])
                    })
                    .collect()
            })
            .unwrap_or_default();
        json!({ "records": records, "closed": self.log().is_closed() })
    }
}

pub struct LogHost {
    file: bool,
}

impl Host for LogHost {
    type App = Kernel;
    type Action = Action;
    type Reply = Reply;
    type Snap = Value;

    fn open(&self, ctx: &HostCtx) -> Result<Kernel, Failure> {
        if !self.file {
            return Ok(Kernel::Mem(MemLog::new()));
        }
        let dir = PathBuf::from(&ctx.data_dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| Failure::assert("open", format!("data dir: {e}")))?;
        let path = dir.join(format!("log-{}.jsonl", ctx.seed));
        let _ = std::fs::remove_file(&path);
        let log =
            FileLog::open(&path).map_err(|e| Failure::assert("open", format!("open: {e}")))?;
        Ok(Kernel::File {
            log: Some(log),
            path,
        })
    }

    fn act(&self, app: &mut Kernel, action: Action, _ctx: &HostCtx) -> Result<Reply, Failure> {
        app.apply(action)
    }

    fn observe(&self, app: &Kernel, _ctx: &HostCtx) -> Option<Value> {
        Some(app.snapshot())
    }

    fn close(&self, app: Kernel, _ctx: &HostCtx) {
        if let Kernel::File { log, path } = app {
            drop(log);
            let _ = std::fs::remove_file(&path);
            let mut lock = path.into_os_string();
            lock.push(".lock");
            let _ = std::fs::remove_file(PathBuf::from(lock));
        }
    }
}

/// The protocol's producer state, plus what closure needs.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Protocol {
    /// producer -> (epoch, last_seq)
    producers: BTreeMap<String, (u64, u64)>,
    /// (producer, epoch, seq) -> (body, offset) for every accepted append.
    accepted: BTreeMap<String, (u64, String)>,
    closed: bool,
    closed_by: Option<(String, u64, u64)>,
    /// Highest offset handed out so far.
    tail: Option<String>,
    /// The verdict the protocol requires for the action in flight.
    pending: Option<Expect>,
}

/// What the protocol says the reply must be.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "must", rename_all = "snake_case")]
enum Expect {
    /// 200 with a fresh offset after the tail the test saw before the action.
    Fresh { after: Option<String> },
    /// 204 duplicate. `offset` is the original offset when the test saw it.
    Duplicate { offset: Option<String> },
    /// 204 duplicate in protocol terms, but the bytes differ: a kernel may
    /// either answer duplicate (the protocol never compares bodies) or refuse
    /// with a payload mismatch (stricter, allowed).
    DuplicateOrMismatch,
    /// 403 stale epoch.
    StaleEpoch,
    /// 400: a new epoch must start at seq 0.
    BadEpochSeq,
    /// 409 sequence gap.
    Gap,
    /// 409 with `Stream-Closed: true`.
    Closed,
    /// No verdict to check (close, compact, reopen).
    Any,
}

fn key(p: &str, epoch: u64, seq: u64) -> String {
    format!("{p}/{epoch}/{seq}")
}

impl Protocol {
    /// PROTOCOL.md §5.2.1 "Validation Logic" and "Stream Closure with
    /// Idempotent Producers", in the reference server's order: a closed
    /// stream answers before producer validation (store.ts `append`).
    fn judge(&self, p: &str, epoch: u64, seq: u64, body: u64) -> Expect {
        if self.closed {
            return if self.closed_by == Some((p.to_string(), epoch, seq)) {
                match self.accepted.get(&key(p, epoch, seq)) {
                    Some((b, _)) if *b != body => Expect::DuplicateOrMismatch,
                    found => Expect::Duplicate {
                        offset: found.map(|a| a.1.clone()),
                    },
                }
            } else {
                Expect::Closed
            };
        }
        let Some(&(cur_epoch, last)) = self.producers.get(p) else {
            return if seq == 0 { self.fresh() } else { Expect::Gap };
        };
        if epoch < cur_epoch {
            return Expect::StaleEpoch;
        }
        if epoch > cur_epoch {
            return if seq == 0 {
                self.fresh()
            } else {
                Expect::BadEpochSeq
            };
        }
        if seq <= last {
            return match self.accepted.get(&key(p, epoch, seq)) {
                Some((b, o)) if *b == body => Expect::Duplicate {
                    offset: Some(o.clone()),
                },
                Some(_) => Expect::DuplicateOrMismatch,
                // Accepted under this epoch, but not by an append the test
                // can name (it cannot happen in this model) — still a dup.
                None => Expect::Duplicate { offset: None },
            };
        }
        if seq == last + 1 {
            self.fresh()
        } else {
            Expect::Gap
        }
    }

    fn fresh(&self) -> Expect {
        Expect::Fresh {
            after: self.tail.clone(),
        }
    }

    fn accept(&mut self, p: &str, epoch: u64, seq: u64, body: u64, offset: &str) {
        self.producers.insert(p.to_string(), (epoch, seq));
        self.accepted
            .insert(key(p, epoch, seq), (body, offset.to_string()));
        if self.tail.as_deref().is_none_or(|t| t < offset) {
            self.tail = Some(offset.to_string());
        }
    }
}

/// Known, documented divergences from the protocol. Each one ends a trial
/// quietly (tear `known_bug`) so runs keep exploring past it; `--masks run`
/// turns them back into failures. They are listed in docs/parity/conformance.md.
fn known(expect: &Expect, reply: &Reply) -> Option<&'static str> {
    match (expect, reply) {
        // D2: a new epoch with seq != 0 is answered as a sequence gap (409)
        // where the protocol says 400 Bad Request.
        (Expect::BadEpochSeq, Reply::Err { error }) if error == "seq_gap" => {
            Some("ds-new-epoch-nonzero-seq-is-gap")
        }
        // D4: a stale-epoch append on a closed stream is fenced (403) where
        // the reference server answers 409 Stream-Closed first.
        (Expect::Closed, Reply::Err { error }) if error == "stale_epoch" => {
            Some("ds-closed-checked-after-epoch")
        }
        // D1: retrying an accepted triple whose record retention dropped is
        // answered as a sequence gap; the protocol says any seq <= lastSeq in
        // the current epoch is a 204 duplicate (compaction drops the dedupe
        // entry with the record, durable_log.rs `compact_to`). On a closed
        // stream the same retry of the closing append answers `closed`.
        (Expect::Duplicate { .. } | Expect::DuplicateOrMismatch, Reply::Err { error })
            if error == "seq_gap" || error == "closed" =>
        {
            Some("ds-duplicate-after-compaction-is-gap")
        }
        // D6: a replayed triple with different bytes on a closed stream is
        // refused as a payload mismatch before the closed check (the
        // reference server answers 409 Stream-Closed). Both are refusals.
        (Expect::Closed, Reply::Err { error }) if error == "payload_mismatch" => {
            Some("ds-mismatch-checked-before-closed")
        }
        _ => None,
    }
}

pub struct DurableLogTest;

impl Test for DurableLogTest {
    type State = Protocol;
    type Action = Action;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "durable-log-protocol".to_owned(),
            description: Some(
                "MemLog and FileLog against the Durable Streams idempotent-producer and closure rules"
                    .to_owned(),
            ),
            max_steps: Some(14),
            bug: None,
            services: None,
            hosts: vec!["mem".to_owned(), "file".to_owned()],
            concurrency: None,
            allow_pending: None,
            processes: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new()
            .host("mem", LogHost { file: false })
            .host("file", LogHost { file: true })
    }

    fn state(&self) -> Protocol {
        Protocol::default()
    }

    fn choices(&self, w: &World<'_, Protocol>) -> Vec<Choice<Action>> {
        let mut out = Vec::new();
        for p in PRODUCERS {
            let (epoch, next) = match w.state.producers.get(p) {
                Some(&(e, s)) => (e, s + 1),
                None => (0, 0),
            };
            // The well-behaved producer: next seq in its epoch.
            out.push(
                Choice::exact(Action::Append {
                    p: p.into(),
                    epoch,
                    seq: next,
                    body: next,
                })
                .weight(6),
            );
            // A retry of its last append, same bytes.
            if next > 0 {
                out.push(
                    Choice::exact(Action::Append {
                        p: p.into(),
                        epoch,
                        seq: next - 1,
                        body: next - 1,
                    })
                    .weight(3),
                );
            }
            // A client that closes on an append it already sent.
            if next > 0 {
                out.push(
                    Choice::exact(Action::AppendClose {
                        p: p.into(),
                        epoch,
                        seq: next - 1,
                        body: next - 1,
                    })
                    .weight(1),
                );
            }
            // A restart: next epoch, seq 0.
            out.push(
                Choice::exact(Action::Append {
                    p: p.into(),
                    epoch: epoch + 1,
                    seq: 0,
                    body: 100 + epoch,
                })
                .weight(1),
            );
            // Close with the final append, and a retry of that close.
            out.push(
                Choice::exact(Action::AppendClose {
                    p: p.into(),
                    epoch,
                    seq: next,
                    body: next,
                })
                .weight(1),
            );
        }
        // Anything at all: a zombie, a gap, a changed body.
        out.push(
            Choice::generated(
                "append",
                g::object([
                    ("op", g::constant("append")),
                    ("p", g::element(PRODUCERS)),
                    ("epoch", g::int(0, 2)),
                    ("seq", g::int(0, 3)),
                    ("body", g::int(0, 3)),
                ]),
            )
            .weight(3),
        );
        out.push(Choice::exact(Action::Close).weight(1));
        out.push(
            Choice::generated(
                "compact",
                g::object([("op", g::constant("compact")), ("at", g::int(0, 4))]),
            )
            .weight(2),
        );
        out.push(Choice::exact(Action::Reopen).weight(2));
        out
    }

    fn act(&self, w: &mut World<'_, Protocol>, action: Action) -> Result<(), Failure> {
        w.state.pending = Some(match &action {
            Action::Append {
                p,
                epoch,
                seq,
                body,
            }
            | Action::AppendClose {
                p,
                epoch,
                seq,
                body,
            } => w.state.judge(p, *epoch, *seq, *body),
            _ => Expect::Any,
        });
        w.send("mem", action.clone());
        w.send("file", action);
        Ok(())
    }

    fn reply(&self, w: &mut World<'_, Protocol>, sent: &Sent, reply: Value) -> Result<(), Failure> {
        let action: Action = sent
            .decode()
            .map_err(|e| Failure::assert("decode", format!("action: {e}")))?;
        let got: Reply = serde_json::from_value(reply)
            .map_err(|e| Failure::assert("decode", format!("reply: {e}")))?;
        let expect = w.state.pending.clone().unwrap_or(Expect::Any);
        let host = sent.host.clone();

        if let Some(name) = known(&expect, &got) {
            return Err(Failure::known_bug(name).with_issue("docs/parity/conformance.md"));
        }
        // D5: an append-and-close whose triple is a duplicate on an open
        // stream. The reference server answers 204 and leaves the stream
        // open (store.ts returns before the close); our kernels close it.
        if matches!(action, Action::AppendClose { .. })
            && matches!(expect, Expect::Duplicate { .. })
            && !w.state.closed
            && matches!(got, Reply::Ok { .. })
        {
            return Err(Failure::known_bug("ds-duplicate-append-close-closes")
                .with_issue("docs/parity/conformance.md"));
        }

        let ok = match (&expect, &got) {
            (Expect::Any, _) => true,
            (Expect::Fresh { after }, Reply::Ok { offset }) => {
                after.as_deref().is_none_or(|t| t < offset.as_str())
            }
            (Expect::Duplicate { offset: want }, Reply::Ok { offset }) => {
                want.as_ref().is_none_or(|w| w == offset)
            }
            (Expect::DuplicateOrMismatch, Reply::Ok { .. }) => true,
            (Expect::DuplicateOrMismatch, Reply::Err { error }) => error == "payload_mismatch",
            (Expect::StaleEpoch, Reply::Err { error }) => error == "stale_epoch",
            (Expect::BadEpochSeq, Reply::Err { .. }) => true,
            (Expect::Gap, Reply::Err { error }) => error == "seq_gap",
            (Expect::Closed, Reply::Err { error }) => error == "closed",
            _ => false,
        };
        if !ok {
            return Err(Failure::mismatch(
                format!("protocol-{}", tag(&expect)),
                json!(expect),
                json!({ "host": host, "reply": got }),
            ));
        }

        // Only the first host's reply moves the protocol state; the second
        // must agree with the first (`kernels-agree` in `check`).
        if host == "mem" {
            match (&action, &got) {
                (
                    Action::Append {
                        p,
                        epoch,
                        seq,
                        body,
                    },
                    Reply::Ok { offset },
                ) if matches!(expect, Expect::Fresh { .. }) => {
                    w.state.accept(p, *epoch, *seq, *body, offset);
                }
                (
                    Action::AppendClose {
                        p,
                        epoch,
                        seq,
                        body,
                    },
                    Reply::Ok { offset },
                ) => {
                    if matches!(expect, Expect::Fresh { .. }) {
                        w.state.accept(p, *epoch, *seq, *body, offset);
                    }
                    if matches!(expect, Expect::Fresh { .. }) || w.state.closed {
                        w.state.closed = true;
                        w.state.closed_by = Some((p.clone(), *epoch, *seq));
                    }
                }
                (Action::Close, Reply::Done) => w.state.closed = true,
                _ => {}
            }
        }
        Ok(())
    }

    fn check(&self, w: &World<'_, Protocol>) -> Result<(), Failure> {
        let mem = w.snapshot("mem");
        let file = w.snapshot("file");
        if let (Some(mem), Some(file)) = (mem, file) {
            if mem != file {
                return Err(Failure::mismatch(
                    "kernels-agree",
                    mem.clone(),
                    file.clone(),
                ));
            }
            // Offsets strictly increase in read order.
            if let Some(records) = mem["records"].as_array() {
                let offsets: Vec<&str> = records.iter().filter_map(|r| r[0].as_str()).collect();
                if offsets.windows(2).any(|w| w[0] >= w[1]) {
                    return Err(Failure::assert(
                        "offsets-increase",
                        format!("read order is not offset order: {offsets:?}"),
                    ));
                }
            }
            if mem["closed"].as_bool() != Some(w.state.closed) {
                return Err(Failure::mismatch(
                    "closure-is-monotonic",
                    json!(w.state.closed),
                    mem["closed"].clone(),
                ));
            }
        }
        Ok(())
    }
}

fn tag(e: &Expect) -> &'static str {
    match e {
        Expect::Fresh { .. } => "fresh",
        Expect::Duplicate { .. } => "duplicate",
        Expect::DuplicateOrMismatch => "duplicate-or-mismatch",
        Expect::StaleEpoch => "stale-epoch",
        Expect::BadEpochSeq => "bad-epoch-seq",
        Expect::Gap => "gap",
        Expect::Closed => "closed",
        Expect::Any => "any",
    }
}
