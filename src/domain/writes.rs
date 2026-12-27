//! What a write does to a document. Both backends use this, so that they
//! cannot disagree.

pub(super) mod values;

use std::collections::{BTreeMap, HashSet};
use std::error::Error;

use values::{check_document_size, check_fields};

use crate::domain::memory::{record_bytes, value_bytes};
use crate::domain::paths::{DocumentPath, UpdateFieldPath};
use crate::value::{Shared, Timestamp, Value};

/// A write to one document. It is checked when it is made, so a backend that
/// gets one has nothing to refuse but the document that it is for.
#[derive(Debug, Clone)]
pub struct WriteOp {
    pub(crate) path: DocumentPath,
    pub(crate) change: Change,
}

#[derive(Debug, Clone)]
pub(crate) enum Change {
    Delete,
    Replace {
        values: WriteValues,
        must_not_exist: bool,
    },
    Merge {
        values: WriteValues,
        must_exist: bool,
    },
}

/// What a write does to the fields, in the order of the emulator: it deletes,
/// then writes, then computes.
#[derive(Debug, Clone, Default)]
pub(crate) struct WriteValues {
    pub(crate) deletes: Vec<UpdateFieldPath>,
    pub(crate) plain: Vec<(UpdateFieldPath, Value)>,
    pub(crate) transforms: Vec<(UpdateFieldPath, Transform)>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Transform {
    ServerTimestamp,
    Increment(i64),
    ArrayUnion(Shared<Vec<Value>>),
    ArrayRemove(Shared<Vec<Value>>),
}

impl WriteOp {
    /// Puts `data` in the place of the document. Its keys are names of fields.
    pub fn set(path: DocumentPath, data: BTreeMap<String, Value>) -> Result<Self, Box<dyn Error>> {
        Self::replace(path, data, false)
    }

    pub fn create(
        path: DocumentPath,
        data: BTreeMap<String, Value>,
    ) -> Result<Self, Box<dyn Error>> {
        Self::replace(path, data, true)
    }

    fn replace(
        path: DocumentPath,
        data: BTreeMap<String, Value>,
        must_not_exist: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let values = WriteValues::new(check_fields(data, UpdateFieldPath::from_name)?);
        if !values.deletes.is_empty() {
            let operation = match must_not_exist {
                true => "create()",
                false => "set() without merge",
            };
            return Err(format!("delete_field() cannot be used with {operation}").into());
        }
        let change = Change::Replace {
            values,
            must_not_exist,
        };
        Ok(Self { path, change })
    }

    /// Writes the fields in `data` and keeps the others of the document. The
    /// keys are field paths like `address.city`. A Map in `data` is not a value
    /// but has more fields, unless it is empty.
    pub fn merge(
        path: DocumentPath,
        data: BTreeMap<String, Value>,
    ) -> Result<Self, Box<dyn Error>> {
        let mut fields = BTreeMap::new();
        for (path, value) in check_fields(data, str::parse)? {
            add_leaves(&mut fields, path, value)?;
        }
        let values = WriteValues::without_overlaps(fields)?;
        let must_exist = false;
        let change = Change::Merge { values, must_exist };
        Ok(Self { path, change })
    }

    /// Writes the fields in `data`, whose keys are field paths, to a document
    /// that has to exist.
    pub fn update(
        path: DocumentPath,
        data: BTreeMap<String, Value>,
    ) -> Result<Self, Box<dyn Error>> {
        let values = WriteValues::without_overlaps(check_fields(data, str::parse)?)?;
        let must_exist = true;
        let change = Change::Merge { values, must_exist };
        Ok(Self { path, change })
    }

    pub fn delete(path: DocumentPath) -> Self {
        let change = Change::Delete;
        Self { path, change }
    }

    pub(crate) fn required_existence(&self) -> Option<bool> {
        match self.change {
            Change::Replace { must_not_exist, .. } => must_not_exist.then_some(false),
            Change::Merge { must_exist, .. } => must_exist.then_some(true),
            Change::Delete => None,
        }
    }

    pub fn path(&self) -> &DocumentPath {
        &self.path
    }

    /// Estimated heap bytes while it waits for the end of a block: those of a
    /// document with what it carries.
    pub(crate) fn bytes(&self) -> usize {
        let path = self.path.len();
        let (Change::Replace { values, .. } | Change::Merge { values, .. }) = &self.change else {
            return record_bytes([path]);
        };
        let sentinel = value_bytes(&Value::Nil);
        let deletes = values.deletes.iter().map(|_| sentinel);
        let transforms = values.transforms.iter();
        let transforms = transforms.map(|(_, transform)| match transform {
            Transform::ArrayUnion(items) | Transform::ArrayRemove(items) => {
                value_bytes(&Value::Array(items.clone()))
            }
            Transform::ServerTimestamp | Transform::Increment(_) => sentinel,
        });
        let plain = values.plain.iter().map(|(_, value)| value_bytes(value));
        let paths = values.paths().map(|path| path.names().join(".").len());
        let record = record_bytes(paths.chain([path]));
        let values = deletes.chain(transforms).chain(plain);
        values.fold(record, usize::saturating_add)
    }

    /// The document after the write, or `None` if the write deletes it.
    ///
    /// `current` is the document before it. `request_time` is called for every
    /// `server_timestamp()`, and has to return the same time for all writes of
    /// a commit.
    pub fn apply(
        &self,
        current: Option<&BTreeMap<String, Value>>,
        mut request_time: impl FnMut() -> Result<Timestamp, Box<dyn Error>>,
    ) -> Result<Option<BTreeMap<String, Value>>, Box<dyn Error>> {
        match (self.required_existence(), current) {
            (Some(false), Some(_)) => {
                return Err(format!("document already exists: {}", self.path).into())
            }
            (Some(true), None) => return Err(format!("document not found: {}", self.path).into()),
            _ => {}
        }
        let (mut document, values) = match &self.change {
            Change::Delete => return Ok(None),
            Change::Replace { values, .. } => (BTreeMap::new(), values),
            Change::Merge { values, .. } => (current.cloned().unwrap_or_default(), values),
        };
        for path in &values.deletes {
            path.write(&mut document, None)?;
        }
        for (path, value) in &values.plain {
            path.write(&mut document, Some(value.clone()))?;
        }
        for (path, transform) in &values.transforms {
            let value = transform.resolve(path.lookup(&document), &mut request_time)?;
            path.write(&mut document, Some(value))?;
        }
        check_document_size(&document)?;
        Ok(Some(document))
    }
}

/// A Map that is merged is not a value but has more fields, unless it is empty.
fn add_leaves(
    leaves: &mut BTreeMap<UpdateFieldPath, Value>,
    path: UpdateFieldPath,
    value: Value,
) -> Result<(), Box<dyn Error>> {
    match value {
        Value::Map(fields) if !fields.is_empty() => {
            for (name, value) in fields.into_inner() {
                add_leaves(leaves, path.child(&name)?, value)?;
            }
        }
        _ if leaves.contains_key(&path) => {
            return Err(format!("merge set produced duplicate field path \"{path}\"").into());
        }
        value => {
            leaves.insert(path, value);
        }
    }
    Ok(())
}

impl WriteValues {
    fn new(fields: impl IntoIterator<Item = (UpdateFieldPath, Value)>) -> Self {
        let mut values = Self::default();
        for (path, value) in fields {
            let transform = match value {
                Value::ServerTimestamp => Transform::ServerTimestamp,
                Value::Increment(n) => Transform::Increment(n),
                Value::ArrayUnion(items) => Transform::ArrayUnion(items),
                Value::ArrayRemove(items) => Transform::ArrayRemove(items),
                Value::DeleteField => {
                    values.deletes.push(path);
                    continue;
                }
                value => {
                    values.plain.push((path, value));
                    continue;
                }
            };
            values.transforms.push((path, transform));
        }
        values
    }

    /// Firestore refuses a write to a field and to one in it. A computed value
    /// is not in the same list there, so it may be in a field that is written.
    fn without_overlaps(
        fields: impl IntoIterator<Item = (UpdateFieldPath, Value)>,
    ) -> Result<Self, Box<dyn Error>> {
        let values = Self::new(fields);
        let written = values.written_paths();
        let computed = values.transforms.iter().map(|(path, _)| path);
        for mut paths in [Vec::from_iter(written), Vec::from_iter(computed)] {
            paths.sort();
            if let Some(pair) = paths.windows(2).find(|pair| pair[0].contains(pair[1])) {
                return Err(format!("overlapping field paths: {} and {}", pair[0], pair[1]).into());
            }
        }
        Ok(values)
    }

    pub(crate) fn written_paths(&self) -> impl Iterator<Item = &UpdateFieldPath> {
        self.plain.iter().map(|(path, _)| path).chain(&self.deletes)
    }

    pub(crate) fn paths(&self) -> impl Iterator<Item = &UpdateFieldPath> {
        let computed = self.transforms.iter().map(|(path, _)| path);
        self.written_paths().chain(computed)
    }
}

impl Transform {
    /// The new value of a field that has the value `current`.
    fn resolve(
        &self,
        current: Option<&Value>,
        request_time: &mut impl FnMut() -> Result<Timestamp, Box<dyn Error>>,
    ) -> Result<Value, Box<dyn Error>> {
        let items = match current {
            Some(Value::Array(items)) => items.as_slice(),
            _ => &[],
        };
        Ok(match self {
            Self::ServerTimestamp => Value::Timestamp(request_time()?),
            Self::Increment(n) => match current {
                Some(Value::Int(current)) => Value::Int(current.saturating_add(*n)),
                _ => Value::Int(*n),
            },
            Self::ArrayUnion(added) => {
                let mut seen = HashSet::<&Value>::from_iter(items);
                let new = added.iter().filter(|item| seen.insert(*item));
                Value::from(Vec::from_iter(items.iter().chain(new).cloned()))
            }
            Self::ArrayRemove(removed) => {
                let removed = HashSet::<&Value>::from_iter(removed);
                let rest = items.iter().filter(|item| !removed.contains(*item));
                Value::from(Vec::from_iter(rest.cloned()))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::collection::vec;
    use proptest::prelude::*;

    use super::*;
    use crate::domain::firestore_limits::MAX_MAP_NESTING_LEVELS;
    use crate::domain::memory::document_bytes;

    type Make = fn(DocumentPath, BTreeMap<String, Value>) -> Result<WriteOp, Box<dyn Error>>;

    fn make(function: Make, data: BTreeMap<String, Value>) -> Result<(), String> {
        let write = function("c/d".parse().unwrap(), data);
        write.map(drop).map_err(|error| error.to_string())
    }

    #[test]
    fn a_field_is_written_once() {
        let [set, merge, update] = [WriteOp::set as Make, WriteOp::merge, WriteOp::update];
        let one = || Value::Int(1);
        let map = |fields: &[&str]| {
            let fields = fields.iter().map(|name| (name.to_string(), Value::Int(1)));
            Value::from(BTreeMap::from_iter(fields))
        };
        let overlap = || Err("overlapping field paths: a and a.b".to_string());
        let twice = || Err("merge set produced duplicate field path \"a.b\"".to_string());
        for (function, data, expected) in [
            (update, [("a", one()), ("a.b", one())], overlap()),
            (
                update,
                [("a", Value::DeleteField), ("a.b", one())],
                overlap(),
            ),
            (
                update,
                [("a", one()), ("a.b", Value::DeleteField)],
                overlap(),
            ),
            (
                update,
                [("a", Value::Increment(1)), ("a.b", Value::ServerTimestamp)],
                overlap(),
            ),
            (merge, [("a", map(&[])), ("a.b", one())], overlap()),
            (merge, [("a", map(&["b"])), ("a.b", one())], twice()),
            (merge, [("a", map(&["b"])), ("a.c", one())], Ok(())),
            (update, [("a", one()), ("ab", one())], Ok(())),
            // A value is computed after the others are written.
            (update, [("a", one()), ("a.b", Value::Increment(1))], Ok(())),
            (
                update,
                [("a", Value::ServerTimestamp), ("a.b", one())],
                Ok(()),
            ),
            // These are the names of two fields.
            (set, [("a", one()), ("a.b", one())], Ok(())),
        ] {
            let shown = format!("{data:?}");
            let data = data.map(|(key, value)| (key.to_string(), value));
            assert_eq!(make(function, data.into()), expected, "{shown}");
        }
    }

    #[test]
    fn a_field_is_found_among_many() {
        // Comparing every pair took more than five seconds.
        let keys = (0..40_000).map(|i| format!("k{i}"));
        let mut data = BTreeMap::from_iter(keys.map(|key| (key, Value::Nil)));
        assert_eq!(make(WriteOp::update, data.clone()), Ok(()));
        data.extend(["k7.a", "k7.b"].map(|key| (key.to_string(), Value::Nil)));
        let overlap = "overlapping field paths: k7 and k7.a".to_string();
        assert_eq!(make(WriteOp::update, data), Err(overlap));
    }

    #[test]
    fn a_waiting_write_counts_like_a_document_with_its_data() {
        let path: DocumentPath = "c/d".parse().unwrap();
        let items = || vec![Value::from("text"), Value::Nil].into();
        let data = BTreeMap::from([
            ("a.b".to_string(), Value::Array(items())),
            ("added".to_string(), Value::ArrayUnion(items())),
            ("removed".to_string(), Value::ArrayRemove(items())),
            ("sum".to_string(), Value::Increment(1)),
            ("time".to_string(), Value::ServerTimestamp),
            ("gone".to_string(), Value::DeleteField),
        ]);
        let bytes = document_bytes(&path, &data);
        for write in [WriteOp::update, WriteOp::merge] {
            assert_eq!(write(path.clone(), data.clone()).unwrap().bytes(), bytes);
        }
        let nothing = document_bytes(&path, &BTreeMap::new());
        assert_eq!(WriteOp::delete(path).bytes(), nothing);
    }

    fn nested_map(levels: usize) -> Value {
        (0..levels).fold(Value::Int(1), |value, _| {
            BTreeMap::from([("a".to_string(), value)]).into()
        })
    }

    #[test]
    fn the_levels_are_counted_from_the_place_in_the_document() {
        let too_deep = || Err("Property p contains an invalid nested entity.".to_string());
        let max = MAX_MAP_NESTING_LEVELS;
        let too_long = || {
            let path = "p.q".to_string() + &".a".repeat(max - 1);
            let reason = "field path must have at most 20 segments";
            Err(format!("invalid field path: {path} ({reason})"))
        };
        for (function, key, levels, expected) in [
            // The key of a replacement is a name.
            (WriteOp::set as Make, "p.q", max, Ok(())),
            (WriteOp::update, "p", max, Ok(())),
            (WriteOp::update, "p", max + 1, too_deep()),
            (WriteOp::update, "p.q", max - 1, Ok(())),
            (WriteOp::update, "p.q", max, too_deep()),
            // A merge needs a path to the value in the Maps.
            (WriteOp::merge, "p.q", max - 2, Ok(())),
            (WriteOp::merge, "p.q", max - 1, too_long()),
        ] {
            let data = BTreeMap::from([(key.to_string(), nested_map(levels))]);
            assert_eq!(make(function, data), expected, "{key}: {levels}");
        }
    }

    /// How many Maps are in each other. An array is not a level.
    fn levels(value: &Value) -> usize {
        match value {
            Value::Map(fields) => 1 + fields.values().map(levels).max().unwrap_or(0),
            Value::Array(items) => items.iter().map(levels).max().unwrap_or(0),
            _ => 0,
        }
    }

    proptest! {
        /// A write is checked without the document that it is for. This is
        /// enough, because it knows where in the document its values will be.
        #[test]
        fn no_write_makes_a_document_too_deep(
            writes in vec((0..3usize, vec("[ab]", 1..=20), 0..=20usize, 0..3usize), 1..8),
        ) {
            let mut document = BTreeMap::new();
            for (function, names, depth, kind) in writes {
                let value = nested_map(depth);
                let value = match kind {
                    0 => value,
                    1 => vec![value].into(),
                    _ => Value::ArrayUnion(vec![value].into()),
                };
                let function = [WriteOp::set as Make, WriteOp::merge, WriteOp::update][function];
                let data = BTreeMap::from([(names.join("."), value)]);
                let written = function("c/d".parse().unwrap(), data)
                    .and_then(|write| write.apply(Some(&document), || Ok(Timestamp { seconds: 0 })));
                if let Ok(Some(written)) = written {
                    document = written;
                }
                for value in document.values() {
                    prop_assert!(levels(value) <= MAX_MAP_NESTING_LEVELS);
                }
            }
        }
    }
}
