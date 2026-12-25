//! `specs/transaction.qnt`: `batch`, `transaction` and what a rollback leaves.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicI64, Ordering};

use flare::firestore::{QueryCandidates, WriteOp};
use flare::value::{QueryRef, Timestamp};
use flare::{
    Firestore, FlareError, InMemoryFirestore, Io, Runtime, RuntimeLimits, Services, Value,
};
use serde_json::{json, Value as Json};

use crate::itf::{text, traces, variant};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// What makes a block fail that the model calls `Refused`, and how the script
/// ends then.
const REFUSALS: [(&str, &str); 4] = [
    ("raise(\"refused\")", "Runtime"),
    ("[0, 0, 0, 0, 0, 0, 0, 0, 0, 0]", "Budget"),
    ("update(\"c/none\", {v: 0})", "Backend"),
    ("File.read(\"panic\")", "panic"),
];
/// Exceeded by the array above.
const MAX_VALUE_NODES: usize = 10;

struct Backend<F: Firestore> {
    store: F,
    /// The collection of the documents that the model has.
    collection: String,
    /// Whether every commit has a time of its own.
    times_differ: bool,
}

/// What the script, its backend and the test share.
struct Replay<F: Firestore> {
    trace: Vec<Json>,
    /// How the script ends when a block fails that the model calls `Refused`.
    refused: &'static str,
    /// The last step that has been compared.
    step: usize,
    backend: Backend<F>,
    /// Whether the backend has a transaction that nobody has closed.
    open: bool,
    /// How many blocks have changed the store.
    applied: usize,
    /// What the store has for each time of the clock in the model.
    times: BTreeMap<String, String>,
    mismatch: Option<String>,
}

impl<F: Firestore> Replay<F> {
    /// The content of the next action, if that is its name.
    fn next(&self, name: &str) -> Option<&Json> {
        let (next, content) = variant(&self.trace.get(self.step + 1)?["lastAction"]);
        (next == name).then_some(content)
    }

    /// The model decides whether the answer to a commit gets lost, and whether
    /// the store has the writes nevertheless.
    fn commit(
        &mut self,
        writes: Vec<WriteOp>,
        commit: fn(&mut F, Vec<WriteOp>) -> Result<()>,
    ) -> Result<()> {
        let leave = self.next("Leave");
        let arrives = leave.and_then(|leave| leave["outcome"]["value"].as_bool());
        let changes_store = leave.is_some() && !writes.is_empty();
        if arrives != Some(false) {
            commit(&mut self.backend.store, writes)?;
            self.applied += usize::from(changes_store);
        }
        match arrives {
            None => Ok(()),
            Some(_) => Err("the answer got lost".into()),
        }
    }

    /// Go to the next step, where the script has got `result`, and compare.
    fn advance(&mut self, result: &str) {
        if let Some(write) = self.next("WriteByOthers") {
            let value = Value::Int(write["v"].as_i64().unwrap());
            let write = WriteOp::Set {
                path: path(&self.backend.collection, write),
                data: BTreeMap::from([("v".to_string(), value)]),
                merge: false,
            };
            self.backend.store.apply(vec![write]).unwrap();
        }
        self.step += 1;
        let Some(state) = self.trace.get(self.step).cloned() else {
            self.mismatch = Some("the script goes on after the last step".to_string());
            return;
        };
        let action = &state["lastAction"];
        let (name, content) = variant(action);
        let expected = match name {
            "Get" => match (variant(&content["got"]), variant(&state["staging"])) {
                (("Got", document), _) => self.document(document, result),
                (_, ("Batch", _)) => "get is not allowed inside batch".to_string(),
                _ => "get is not allowed after the first write in a transaction".to_string(),
            },
            _ if state["ok"] == true => "ok".to_string(),
            _ if content["outcome"]["tag"] == "Refused" => self.refused.to_string(),
            _ => "Backend".to_string(),
        };
        let mut expected = vec![expected];
        let mut actual = vec![result.to_string()];
        for (name, document) in state["docs"].as_object().unwrap() {
            let path = format!("{}/{name}", self.backend.collection);
            let stored = self.backend.store.get(&path).unwrap();
            let stored = stored.unwrap_or(Value::Nil).inspect();
            expected.push(self.document(document, &stored));
            actual.push(stored);
        }
        let (open, applied) = (&state["open"], &state["applied"]);
        expected.push(format!("open: {open}, applied: {applied}"));
        actual.push(format!("open: {}, applied: {}", self.open, self.applied));
        if expected != actual && self.mismatch.is_none() {
            let step = self.step;
            self.mismatch = Some(format!(
                "step {step}, {action}\nexpected {expected:?}\nbut got  {actual:?}"
            ));
        }
    }

    /// How `inspect` writes a document of the model.
    fn document(&mut self, document: &Json, actual: &str) -> String {
        let (name, content) = variant(document);
        match name {
            "Missing" => "nil".to_string(),
            "Value" => format!("{{\"v\" => {content}}}"),
            "Stamp" => {
                let is_known =
                    self.backend.times_differ && self.times.values().any(|t| t == actual);
                let is_new = actual.contains("Timestamp") && !is_known;
                let time = if is_new { actual } else { "a new time" };
                let known = self.times.entry(content.to_string());
                known.or_insert_with(|| time.to_string()).clone()
            }
            _ => panic!("unknown document {document}"),
        }
    }
}

fn path(collection: &str, content: &Json) -> String {
    format!("{collection}/{}", text(&content["path"]))
}

/// The emulator would keep the locks of a transaction that nobody ends.
impl<F: Firestore> Drop for Replay<F> {
    fn drop(&mut self) {
        let _ = self.backend.store.abort_transaction();
    }
}

struct Shared<F: Firestore>(Rc<RefCell<Replay<F>>>);

impl<F: Firestore> Clone for Shared<F> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<F: Firestore> Firestore for Shared<F> {
    fn get(&self, path: &str) -> Result<Option<Value>> {
        self.0.borrow().backend.store.get(path)
    }

    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<()> {
        self.0.borrow_mut().commit(writes, F::apply)
    }

    fn run_query(&self, _query: &QueryRef) -> Result<QueryCandidates> {
        unreachable!("the model has no queries")
    }

    fn begin_transaction(&mut self) -> Result<()> {
        let mut replay = self.0.borrow_mut();
        if replay.open {
            return Err("a transaction is open".into());
        }
        replay.backend.store.begin_transaction()?;
        replay.open = true;
        Ok(())
    }

    fn transaction_get(&self, path: &str) -> Result<Option<Value>> {
        self.0.borrow().backend.store.transaction_get(path)
    }

    fn commit_transaction(&mut self, writes: Vec<WriteOp>) -> Result<()> {
        let mut replay = self.0.borrow_mut();
        replay.commit(writes, F::commit_transaction)?;
        replay.open = false;
        Ok(())
    }

    fn abort_transaction(&mut self) -> Result<()> {
        let mut replay = self.0.borrow_mut();
        let block = replay.next("Enter").or(replay.next("Leave"));
        if block.is_some_and(|block| block["rollbackOk"] == false) {
            return Err("the rollback failed".into());
        }
        replay.backend.store.abort_transaction()?;
        replay.open = false;
        Ok(())
    }
}

/// Through its files, a script hands over to the test in the middle of a block.
impl<F: Firestore> Io for Shared<F> {
    fn read(&self, _path: &Path, _max_bytes: Option<usize>) -> Result<Vec<u8>> {
        // Unlike `panic!`, this prints nothing.
        resume_unwind(Box::new("panic"))
    }

    fn write(&mut self, _path: &Path, result: &[u8], _max_bytes: Option<usize>) -> Result<()> {
        self.0.borrow_mut().advance(std::str::from_utf8(result)?);
        Ok(())
    }
}

/// The script for a step. `seen` says what happens to its result.
fn step(collection: &str, action: &Json, seen: fn(&str) -> String) -> String {
    let (name, content) = variant(action);
    match name {
        "Write" => {
            let (name, write) = variant(content);
            let (path, value) = (path(collection, write), &write["v"]);
            let write = match name {
                "OpSet" => format!("set({path:?}, {{v: {value}}})"),
                "OpSetStamp" => format!("set({path:?}, {{v: server_timestamp()}})"),
                "OpUpdate" => format!("update({path:?}, {{v: {value}}})"),
                "OpDelete" => format!("delete({path:?})"),
                _ => panic!("unknown write {content}"),
            };
            format!("{write}\n{}", seen("\"ok\""))
        }
        "Get" => seen(&format!(
            "try {{ inspect(get({:?})) }} rescue |e| {{ e.message }}",
            path(collection, content)
        )),
        "WriteByOthers" => seen("\"ok\""),
        _ => panic!("unknown action {action}"),
    }
}

/// The script for the steps from `first` on. A block is one script, whatever
/// happens in it.
fn script(collection: &str, trace: &[Json], first: usize, refusal: &str) -> String {
    let action = &trace[first]["lastAction"];
    let kind = match variant(action) {
        ("Enter", content) => text(&content["kind"]),
        _ => return step(collection, action, str::to_string),
    };
    let seen = |result: &str| format!("File.write(\"step\", {result})");
    let states = trace[first..].iter();
    let block: Vec<_> = states
        .take_while(|state| state["staging"]["tag"] != "Normal")
        .collect();
    let mut lines = vec![seen("\"ok\"")];
    // The lines of the writes that are staged.
    let mut writes = Vec::new();
    for state in block.iter().skip(1) {
        let action = &state["lastAction"];
        match variant(action) {
            ("Rescue", kept) => {
                let kept = kept.as_u64().unwrap() as usize;
                let undone = writes.drain(kept..).next().unwrap_or(lines.len());
                let seen = seen("\"ok\"");
                lines.push(format!("raise(\"undo\")\n}} rescue {{\n{seen}\n}}"));
                lines[undone].insert_str(0, "try {\n");
            }
            (name, _) => {
                if name == "Write" {
                    writes.push(lines.len());
                }
                lines.push(step(collection, action, seen));
            }
        }
    }
    let end = match trace.get(first + block.len()) {
        None => "raise(\"the trace ends here\")",
        Some(leave) if leave["lastAction"]["value"]["outcome"]["tag"] == "Refused" => refusal,
        Some(_) => "",
    };
    format!("{kind} {{\n{}\n{end}\n}}\n\"ok\"", lines.join("\n"))
}

fn replay<F: Firestore + 'static>(
    trace: &[Json],
    (refusal, refused): (&str, &'static str),
    backend: Backend<F>,
) -> std::result::Result<(), String> {
    let collection = backend.collection.clone();
    let shared = Shared(Rc::new(RefCell::new(Replay {
        trace: trace.to_vec(),
        refused,
        step: 0,
        backend,
        open: false,
        applied: 0,
        times: BTreeMap::new(),
        mismatch: None,
    })));
    let services = Services::in_memory()
        .with_firestore(shared.clone())
        .with_io(shared.clone());
    let mut limits = RuntimeLimits::default();
    limits.max_value_nodes = Some(MAX_VALUE_NODES);
    let mut runtime = Runtime::from_services_with_limits(services, limits);
    loop {
        let first = shared.0.borrow().step + 1;
        if first == trace.len() {
            return Ok(());
        }
        let script = script(&collection, trace, first, refusal);
        let result = match catch_unwind(AssertUnwindSafe(|| runtime.run(&script))) {
            Ok(Ok(Value::Str(result))) => result.to_string(),
            Ok(Ok(other)) => other.inspect(),
            Ok(Err(error)) => {
                let kind = error.downcast_ref::<FlareError>().unwrap().kind;
                format!("{kind:?}")
            }
            Err(_) => "panic".to_string(),
        };
        let mut replay = shared.0.borrow_mut();
        if replay.step + 1 < trace.len() {
            replay.advance(&result);
        }
        if let Some(mismatch) = replay.mismatch.take() {
            return Err(format!("{mismatch}\nin the script\n{script}"));
        }
    }
}

fn in_memory() -> Backend<InMemoryFirestore> {
    let clock = AtomicI64::new(0);
    let clock = move || {
        let seconds = clock.fetch_add(1, Ordering::Relaxed);
        Ok(Timestamp { seconds })
    };
    Backend {
        store: InMemoryFirestore::with_clock(clock),
        collection: "c".to_string(),
        times_differ: true,
    }
}

#[test]
fn the_runtime_does_what_the_model_does() {
    for (name, trace) in traces("transaction") {
        for refusal in REFUSALS {
            if let Err(mismatch) = replay(&trace, refusal, in_memory()) {
                panic!("{name}, refused by {refusal:?}\n{mismatch}");
            }
        }
    }
}

/// Whether something writes while a transaction is open that has read. The
/// emulator lets it wait until the transaction ends.
#[cfg(feature = "emulator")]
fn waits_for_a_lock(trace: &[Json]) -> bool {
    let mut has_read = false;
    trace.windows(2).any(|states| {
        let (before, after) = (&states[0]["staging"]["tag"], &states[1]["staging"]["tag"]);
        let writes = match text(&states[1]["lastAction"]["tag"]) {
            "WriteByOthers" => true,
            "Write" => after == "Normal",
            "Leave" => before == "Batch",
            action => {
                has_read |= action == "Get" && after == "Transaction";
                false
            }
        };
        has_read &= states[1]["open"] == true;
        has_read && writes
    })
}

#[cfg(feature = "emulator")]
#[test]
fn the_emulator_does_what_the_model_does() {
    let emulator = || flare::FirestoreEmulator::try_from_env().unwrap();
    if emulator().is_none() {
        return;
    }
    let mut traces = traces("transaction");
    let all = traces.len();
    traces.retain(|(_, trace)| !waits_for_a_lock(trace));
    assert!(traces.len() > all / 2, "only {} traces", traces.len());
    for (name, trace) in traces {
        for refusal in REFUSALS {
            let backend = Backend {
                store: emulator().unwrap(),
                collection: crate::common::test_collection("mbt"),
                // The times of flare are seconds.
                times_differ: false,
            };
            if let Err(mismatch) = replay(&trace, refusal, backend) {
                panic!("{name}, refused by {refusal:?}\n{mismatch}");
            }
        }
    }
}

#[test]
fn a_wrong_step_is_found_where_it_is() {
    let other = json!({"tag": "Value", "value": 7});
    for (name, trace) in traces("transaction") {
        for step in 1..trace.len() {
            let is_get = trace[step]["lastAction"]["tag"] == "Get";
            let result = if is_get {
                "/lastAction/value/got"
            } else {
                "/ok"
            };
            for field in ["/docs/a", "/docs/b", "/open", "/applied", result] {
                let mut trace = trace.clone();
                let value = trace[step].pointer_mut(field).unwrap();
                *value = match value {
                    Json::Bool(value) => json!(!*value),
                    Json::Number(value) => json!(value.as_u64().unwrap() + 1),
                    _ if field == result => json!({"tag": "Got", "value": other}),
                    _ => other.clone(),
                };
                let mismatch = replay(&trace, REFUSALS[0], in_memory()).unwrap_err();
                assert!(
                    mismatch.starts_with(&format!("step {step}, ")),
                    "{name}, {field} of step {step}\n{mismatch}"
                );
            }
        }
    }
}

#[test]
fn the_traces_have_every_action_of_the_model() {
    let traces = traces("transaction");
    let actions = traces.iter().flat_map(|(_, trace)| trace).map(|state| {
        let (name, content) = variant(&state["lastAction"]);
        let rollback = match content["rollbackOk"] {
            Json::Bool(false) => ", rollback fails",
            _ => "",
        };
        match name {
            "Enter" => format!("Enter {}{rollback}", text(&content["kind"])),
            "Get" => format!("Get {}", text(&content["got"]["tag"])),
            "Leave" => {
                let (outcome, arrives) = variant(&content["outcome"]);
                format!("Leave {outcome} {arrives}{rollback}")
            }
            "Write" => format!("Write {}", text(&content["tag"])),
            _ => name.to_string(),
        }
    });
    let actions: BTreeSet<_> = actions.collect();
    for action in [
        "Enter batch",
        "Enter transaction",
        "Enter transaction, rollback fails",
        "Get Got",
        "Get GotRefused",
        "Leave Applied []",
        "Leave Refused []",
        "Leave Refused [], rollback fails",
        "Leave Unknown false",
        "Leave Unknown false, rollback fails",
        "Leave Unknown true",
        "Leave Unknown true, rollback fails",
        "Rescue",
        "Write OpDelete",
        "Write OpSet",
        "Write OpSetStamp",
        "Write OpUpdate",
        "WriteByOthers",
    ] {
        assert!(
            actions.contains(action),
            "no trace has {action}: {actions:?}"
        );
    }
}
