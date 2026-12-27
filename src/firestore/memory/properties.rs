//! Compares `InMemoryFirestore::apply` with a model that knows a document only
//! by its leaves: the path and the value of everything but Maps with fields.

use std::sync::atomic::{AtomicI64, Ordering};

use proptest::collection::{btree_map, vec};
use proptest::prelude::*;

use super::*;
use crate::error::BudgetError;

type Path = Vec<String>;
type Leaves = BTreeMap<Path, Value>;
type Documents = BTreeMap<DocumentPath, Leaves>;
type Write = (Kind, DocumentPath, BTreeMap<String, Value>);

#[derive(Clone, Copy, Debug)]
enum Kind {
    Delete,
    Set,
    Merge,
    Update,
}

fn write_op((kind, path, data): Write) -> Result<WriteOp, Box<dyn Error>> {
    match kind {
        Kind::Delete => Ok(WriteOp::delete(path)),
        Kind::Set => WriteOp::set(path, data),
        Kind::Merge => WriteOp::merge(path, data),
        Kind::Update => WriteOp::update(path, data),
    }
}

fn arb_write() -> impl Strategy<Value = Write> {
    let scalar = prop_oneof![
        Just(Value::Nil),
        (0..3i64).prop_map(Value::Int),
        "[xy]".prop_map(Value::from),
    ];
    let items = vec(scalar.clone(), 0..4);
    let map = btree_map("[ab]", scalar.clone(), 0..3).prop_map(Value::from);
    let nested = btree_map("[ab]", prop_oneof![scalar.clone(), map.clone()], 0..3);
    let field = prop_oneof![
        scalar,
        map,
        nested.prop_map(Value::from),
        items.clone().prop_map(Value::from),
        items
            .clone()
            .prop_map(|items| Value::ArrayUnion(items.into())),
        items.prop_map(|items| Value::ArrayRemove(items.into())),
        (-2..3i64).prop_map(Value::Increment),
        Just(Value::ServerTimestamp),
        Just(Value::DeleteField),
    ];
    // Few paths, so that the writes meet each other.
    let key = prop_oneof![4 => "[ab](\\.[ab])?", 1 => "[ab](\\.[ab]){2}"];
    let data = btree_map(key, field, 0..4);
    let path = "users/[ab]".prop_map(|path| path.parse().unwrap());
    let kind = prop_oneof![
        1 => Just(Kind::Delete),
        2 => Just(Kind::Set),
        2 => Just(Kind::Merge),
        3 => Just(Kind::Update),
    ];
    (kind, path, data)
}

fn leaves(path: Path, value: &Value) -> Leaves {
    match value {
        Value::Map(fields) if !fields.is_empty() => {
            let below = |name: &String| [path.clone(), vec![name.clone()]].concat();
            let fields = fields.iter();
            fields
                .flat_map(|(name, value)| leaves(below(name), value))
                .collect()
        }
        _ => Leaves::from([(path, value.clone())]),
    }
}

/// The documents after a commit, or `None` if it fails.
fn commit(documents: &Documents, writes: &[Write], now: &Value) -> Option<Documents> {
    let mut documents = documents.clone();
    for (kind, path, data) in writes {
        let split = |key: &String| key.split('.').map(str::to_string).collect::<Path>();
        let mut fields = Vec::new();
        let mut document = match kind {
            Kind::Delete => {
                documents.remove(path);
                continue;
            }
            Kind::Merge => {
                fields.extend(
                    data.iter()
                        .flat_map(|(key, value)| leaves(split(key), value)),
                );
                documents.get(path).cloned().unwrap_or_default()
            }
            Kind::Set => {
                if data.values().any(|value| *value == Value::DeleteField) {
                    return None;
                }
                fields.extend(
                    data.iter()
                        .map(|(name, value)| (vec![name.clone()], value.clone())),
                );
                Leaves::new()
            }
            Kind::Update => {
                fields.extend(data.iter().map(|(key, value)| (split(key), value.clone())));
                documents.get(path)?.clone()
            }
        };
        // Transforms see what the rest of the write leaves.
        fields.sort_by_key(|(_, value)| is_transform(value));
        for (i, (a, x)) in fields.iter().enumerate() {
            for (b, y) in &fields[..i] {
                let nested = a.starts_with(b) || b.starts_with(a);
                if a == b || nested && is_transform(x) == is_transform(y) {
                    return None;
                }
            }
        }
        for (field, value) in fields {
            write_field(&mut document, field, value, now)?;
        }
        documents.insert(path.clone(), document);
    }
    Some(documents)
}

fn is_transform(value: &Value) -> bool {
    use Value::{ArrayRemove, ArrayUnion, Increment, ServerTimestamp};
    matches!(
        value,
        ServerTimestamp | Increment(_) | ArrayUnion(_) | ArrayRemove(_)
    )
}

fn write_field(document: &mut Leaves, field: Path, value: Value, now: &Value) -> Option<()> {
    let empty_map = Value::from(BTreeMap::new());
    let above = || (1..field.len()).map(|n| &field[..n]);
    if above().any(|path| document.get(path).is_some_and(|value| *value != empty_map)) {
        return None;
    }
    let current = document.get(&field).cloned();
    let items = match &current {
        Some(Value::Array(items)) => items.to_vec(),
        _ => vec![],
    };
    let value = match value {
        Value::DeleteField => None,
        Value::ServerTimestamp => Some(now.clone()),
        Value::Increment(n) => match current {
            Some(Value::Int(current)) => Some(Value::Int(current + n)),
            _ => Some(Value::Int(n)),
        },
        Value::ArrayUnion(added) => {
            let mut items = items;
            for item in added.iter() {
                if !items.contains(item) {
                    items.push(item.clone());
                }
            }
            Some(items.into())
        }
        Value::ArrayRemove(removed) => {
            let kept = items.into_iter().filter(|item| !removed.contains(item));
            Some(kept.collect::<Vec<_>>().into())
        }
        value => Some(value),
    };
    let leaves_before = document.len();
    document.retain(|path, _| !path.starts_with(&field));
    if let Some(value) = value {
        above().for_each(|path| drop(document.remove(path)));
        document.extend(leaves(field, &value));
    } else if document.len() < leaves_before {
        // A Map that loses its last field stays.
        let parent = field[..field.len() - 1].to_vec();
        if !parent.is_empty() && !document.keys().any(|path| path.starts_with(&parent)) {
            document.insert(parent, empty_map);
        }
    }
    Some(())
}

proptest! {
    #[test]
    fn commits_agree_with_a_model_of_leaves(
        commits in vec(vec(arb_write(), 1..4), 1..24),
        max_bytes in prop_oneof![Just(None), (0..12_000usize).prop_map(Some)],
    ) {
        let ticks = Arc::new(AtomicI64::new(0));
        let clock = ticks.clone();
        let mut firestore = InMemoryFirestore::with_clock(move || {
            Ok(Timestamp { seconds: clock.fetch_add(1, Ordering::Relaxed) })
        });
        firestore.set_shared_memory_budget(SharedByteBudget::new(max_bytes));
        let mut documents = Documents::new();
        for writes in commits {
            let time = ticks.load(Ordering::Relaxed);
            let expected = commit(&documents, &writes, &Value::Timestamp(Timestamp { seconds: time }));
            let stamped = format!("{writes:?}").contains("ServerTimestamp");
            let writes: Result<_, _> = writes.into_iter().map(write_op).collect();
            match writes.and_then(|writes| firestore.apply(writes)) {
                Err(error) if error.is::<BudgetError>() => {
                    prop_assert!(max_bytes.is_some());
                }
                applied => {
                    prop_assert_eq!(applied.is_ok(), expected.is_some(), "{:?}", applied);
                    documents = expected.unwrap_or(documents);
                }
            }
            let mut stored = Documents::new();
            let mut bytes = 0;
            for (path, doc) in &firestore.docs {
                let fields_of = doc.fields.iter().flat_map(|(name, value)| leaves(vec![name.clone()], value));
                stored.insert(path.clone(), fields_of.collect());
                prop_assert_eq!(doc.bytes, document_bytes(path, &doc.fields));
                bytes += doc.bytes;
            }
            prop_assert_eq!(&stored, &documents);
            prop_assert_eq!(firestore.memory.held(), bytes);
            prop_assert!(ticks.load(Ordering::Relaxed) - time <= i64::from(stamped));
        }
    }
}
