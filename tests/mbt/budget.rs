//! `specs/budget.qnt`: the memory that the in-memory stores and staged writes
//! count together.

use std::cell::{OnceCell, RefCell};
use std::collections::BTreeSet;
use std::error::Error;
use std::path::Path;
use std::rc::Rc;

use flare::limits::SharedByteBudget;
use flare::{
    FlareError, InMemoryFirestore, InMemoryStorage, Io, Runtime, RuntimeLimits, Services, Storage,
    StorageMetadata, StorageObjectPath,
};
use serde_json::{json, Value as Json};

use crate::block::Block;
use crate::itf::{text, traces, variant};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The bytes that a size of 1 in the model stands for.
const UNIT: usize = 1000;
const REFUSED: &str = "in-memory backend byte limit exceeded";
/// Tells the test that a step of a block is done.
const SEEN: &str = "File.write(\"step\", \"\")";

/// Reads the ledger of the runtime, also in the middle of a script.
#[derive(Clone, Default)]
struct Meter {
    ledger: Rc<OnceCell<SharedByteBudget>>,
    seen: Rc<RefCell<Vec<usize>>>,
}

impl Meter {
    fn used(&self) -> usize {
        self.ledger.get().unwrap().used()
    }
}

impl Io for Meter {
    fn read(&self, _path: &Path, _max_bytes: Option<usize>) -> Result<Vec<u8>> {
        unreachable!("no script reads a file")
    }

    fn write(&mut self, _path: &Path, _content: &[u8], _max_bytes: Option<usize>) -> Result<()> {
        self.seen.borrow_mut().push(self.used());
        Ok(())
    }
}

/// The runtime gives its ledger only to the stores.
struct MeteredStorage {
    store: InMemoryStorage,
    meter: Meter,
}

impl Storage for MeteredStorage {
    fn set_shared_memory_budget(&mut self, budget: SharedByteBudget) {
        self.meter.ledger.get_or_init(|| budget.clone());
        self.store.set_shared_memory_budget(budget);
    }

    fn upload(
        &mut self,
        path: &StorageObjectPath,
        data: &[u8],
        content_type: &str,
    ) -> Result<StorageMetadata> {
        self.store.upload(path, data, content_type)
    }

    fn download(&self, path: &StorageObjectPath) -> Result<Vec<u8>> {
        self.store.download(path)
    }

    fn metadata(&self, path: &StorageObjectPath) -> Result<StorageMetadata> {
        self.store.metadata(path)
    }

    fn delete(&mut self, path: &StorageObjectPath) -> Result<()> {
        self.store.delete(path)
    }
}

struct Metered {
    runtime: Runtime<InMemoryFirestore, MeteredStorage>,
    meter: Meter,
}

impl Metered {
    fn new(limit: usize) -> Self {
        let meter = Meter::default();
        let storage = MeteredStorage {
            store: InMemoryStorage::default(),
            meter: meter.clone(),
        };
        let services = Services::in_memory()
            .with_storage(storage)
            .with_io(meter.clone());
        let limits = RuntimeLimits::default().with_max_in_memory_backend_bytes(limit);
        let runtime = Runtime::from_services_with_limits(services, limits);
        Self { runtime, meter }
    }

    /// What is counted after each step of a script, and how the script ends.
    fn run(&mut self, script: &str) -> Vec<(String, usize)> {
        let end = match self.runtime.run(script) {
            Ok(_) => "ok".to_string(),
            Err(error) => match error.downcast_ref::<FlareError>().unwrap().message.as_str() {
                message if message.starts_with(REFUSED) => REFUSED.to_string(),
                message => message.to_string(),
            },
        };
        let seen = self.meter.seen.take().into_iter();
        let steps = seen.map(|used| ("ok".to_string(), used));
        steps.chain([(end, self.meter.used())]).collect()
    }
}

/// How much a write counts in a block, and its document afterwards.
fn sizes(write: &str) -> (usize, usize) {
    let steps = Metered::new(usize::MAX).run(&format!("batch {{\n{write}\n{SEEN}\n}}"));
    (steps[0].1, steps[1].1)
}

/// Creates or replaces a record that counts `bytes`.
fn store(name: &str, kind: &str, bytes: usize) -> String {
    let record = |padding: usize| match kind {
        "Document" => format!("set(\"c/{name}\", {{t: {:?}}})", "x".repeat(padding)),
        "Reference" => {
            let part = |i| format!("doc(\"c/x{}\")", "x".repeat((padding + i) / 8));
            let parts: Vec<_> = (0..8).map(part).collect();
            format!("set(\"c/{name}\", {{t: [{}]}})", parts.join(", "))
        }
        "Metadata" => {
            let subtype = "x".repeat(padding);
            format!("storage_upload({name:?}, bytes([]), \"x/x{subtype}\")")
        }
        // A password has up to 4,096 characters.
        "User" => {
            let password = "\u{1F511}".repeat(padding / 4) + &"x".repeat(padding % 4);
            format!("auth_sign_up(\"{name}@example.com\", \"secret{password}\")")
        }
        _ => panic!("unknown kind {kind}"),
    };
    let least = Metered::new(usize::MAX).run(&record(0))[0].1;
    record(bytes - least)
}

/// Stages a write that counts `carried`, for a document that counts `stored`.
fn stage(name: &str, carried: usize, stored: usize) -> String {
    let write = |maps: usize, kept: usize, removed: usize| {
        format!(
            "set(\"c/{name}\", {{t: {:?}, {:?}: nil, r: array_remove([{:?}])}}, merge: true)",
            "x".repeat(kept),
            vec!["m"; maps + 1].join("."),
            "x".repeat(removed),
        )
    };
    // Only the document has the Maps, and only the write has what it removes.
    let fitting = (1..20).find_map(|maps| {
        let (least_carried, least_stored) = sizes(&write(maps, 0, 0));
        let kept = stored.checked_sub(least_stored)?;
        let removed = carried.checked_sub(least_carried + kept)?;
        Some(write(maps, kept, removed))
    });
    fitting.unwrap_or_else(|| panic!("no write counts {carried}, then {stored}"))
}

fn bytes(size: &Json) -> usize {
    size.as_u64().unwrap() as usize * UNIT
}

/// The script for the first steps, and how many they are. A block is one
/// script, whatever happens in it.
fn script(steps: &[Json]) -> (String, usize) {
    let (name, content) = variant(&steps[0]["lastAction"]);
    let script = match name {
        "SetLimit" => String::new(),
        "Store" => {
            let kind = text(&content["kind"]["tag"]);
            store(text(&content["name"]), kind, bytes(&content["bytes"]))
        }
        "Delete" => {
            let name = text(content);
            match text(&steps[0]["kinds"][name]["tag"]) {
                "Metadata" => format!("storage_delete({name:?})"),
                _ => format!("delete(\"c/{name}\")"),
            }
        }
        "Enter" => return block(steps),
        _ => panic!("unknown action {name}"),
    };
    (script, 1)
}

fn block(steps: &[Json]) -> (String, usize) {
    let mut block = Block::default();
    block.read(SEEN.to_string());
    for (step, state) in steps.iter().enumerate().skip(1) {
        let (name, content) = variant(&state["lastAction"]);
        match name {
            "Stage" => {
                let (carried, stored) = (bytes(&content["carried"]), bytes(&content["stored"]));
                let write = stage(text(&content["name"]), carried, stored);
                block.write(format!("{write}\n{SEEN}"));
            }
            "Rescue" => block.rescue(content.as_u64().unwrap() as usize, SEEN),
            "Commit" => return (block.script("batch", ""), step + 1),
            "Abort" => return (block.script("batch", "raise(\"abort\")"), step + 1),
            _ => panic!("unknown action {name}"),
        }
        if state["inBlock"] == false {
            return (block.script("batch", ""), step + 1);
        }
    }
    panic!("a block without an end")
}

/// The trace with an end: its last block is left, and every record that can be
/// deleted is deleted, which shows whether the stores have what the model has.
fn complete(mut trace: Vec<Json>) -> Vec<Json> {
    let last = trace.last().unwrap().clone();
    let held = last["held"].as_object().unwrap();
    let mut ledger: u64 = held.values().map(|size| size.as_u64().unwrap()).sum();
    let mut add = |action: &str, content: Json, ledger: u64| {
        let mut state = last.clone();
        state["lastAction"] = json!({"tag": action, "value": content});
        state["ledger"] = json!(ledger);
        state["inBlock"] = json!(false);
        state["ok"] = json!(true);
        trace.push(state);
    };
    if last["inBlock"] == true {
        add("Abort", json!([]), ledger);
    }
    for (name, size) in held {
        let size = size.as_u64().unwrap();
        match text(&last["kinds"][name]["tag"]) {
            "User" => {}
            "Metadata" if size == 0 => {}
            _ => {
                ledger -= size;
                add("Delete", json!(name), ledger);
            }
        }
    }
    trace
}

fn replay(trace: &[Json]) -> std::result::Result<(), String> {
    let mut metered = Metered::new(bytes(&trace[0]["limit"]));
    let mut step = 1;
    while step < trace.len() {
        let (script, steps) = script(&trace[step..]);
        if trace[step]["lastAction"]["tag"] == "SetLimit" {
            let limits = metered.runtime.limits();
            let limit = bytes(&trace[step]["limit"]);
            let limits = limits.with_max_in_memory_backend_bytes(limit);
            metered.runtime.set_limits(limits);
        }
        let mut actual = metered.run(&script).into_iter();
        for state in &trace[step..step + steps] {
            let action = &state["lastAction"];
            let end = match state["ok"] == true {
                true if action["tag"] == "Abort" => "abort",
                true => "ok",
                false => REFUSED,
            };
            let expected = Some((end.to_string(), bytes(&state["ledger"])));
            let actual = actual.next();
            if actual != expected {
                return Err(format!(
                    "step {step}, {action}\nexpected {expected:?}\nbut got  {actual:?}"
                ));
            }
            step += 1;
        }
    }
    Ok(())
}

#[test]
fn the_runtime_counts_what_the_model_counts() {
    for (name, trace) in traces("budget") {
        if let Err(mismatch) = replay(&complete(trace)) {
            panic!("{name}\n{mismatch}");
        }
    }
}

#[test]
fn a_wrong_step_is_found_where_it_is() {
    for (name, trace) in traces("budget") {
        let trace = complete(trace);
        for step in 1..trace.len() {
            let ledger = trace[step]["ledger"].as_u64().unwrap();
            let is_ok = trace[step]["ok"] == true;
            for (field, wrong) in [("ledger", json!(ledger + 1)), ("ok", json!(!is_ok))] {
                let mut trace = trace.clone();
                trace[step][field] = wrong;
                let mismatch = replay(&trace).unwrap_err();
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
    let traces = traces("budget");
    let actions = traces.iter().flat_map(|(_, trace)| trace).map(|state| {
        let (name, content) = variant(&state["lastAction"]);
        let refused = if state["ok"] == true { "" } else { ", refused" };
        match name {
            "Store" => format!("Store {}{refused}", text(&content["kind"]["tag"])),
            "Stage" => {
                let sizes = [&content["carried"], &content["stored"]].map(Json::as_u64);
                format!("Stage {:?}{refused}", sizes[0].cmp(&sizes[1]))
            }
            _ => format!("{name}{refused}"),
        }
    });
    let actions: BTreeSet<_> = actions.collect();
    for action in [
        "Abort",
        "Commit",
        "Commit, refused",
        "Delete",
        "Enter",
        "Rescue",
        "SetLimit",
        "Stage Equal",
        "Stage Greater",
        "Stage Greater, refused",
        "Stage Less",
        "Store Document",
        "Store Document, refused",
        "Store Metadata",
        "Store Metadata, refused",
        "Store Reference",
        "Store Reference, refused",
        "Store User",
        "Store User, refused",
    ] {
        assert!(
            actions.contains(action),
            "no trace has {action}: {actions:?}"
        );
    }
}
