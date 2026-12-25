//! What a write does to a document. Both backends use this, so that they
//! cannot disagree.

use std::collections::BTreeMap;
use std::error::Error;

use super::{
    expand_merge_set_leaves, insert_at_field_path, plan_update_writes, remove_at_field_path,
    split_write_values, validate_firestore_document_depth, validate_firestore_entity_size,
    validate_firestore_fields, WriteValues,
};
use crate::domain::memory::{record_bytes, value_bytes};
use crate::domain::paths::DocumentPath;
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
    /// The keys are names of fields.
    Replace(WriteValues),
    /// The keys are field paths.
    Merge {
        values: WriteValues,
        must_exist: bool,
    },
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
        validate_firestore_fields(&data, false)?;
        let values = split_write_values(&data);
        if !values.deletes.is_empty() {
            return Err("delete_field() cannot be used with set() without merge".into());
        }
        let change = Change::Replace(values);
        Ok(Self { path, change })
    }

    /// Writes the fields in `data` and keeps the others of the document. The
    /// keys are field paths like `address.city`. A Map in `data` is not a value
    /// but has more fields, unless it is empty.
    pub fn merge(
        path: DocumentPath,
        data: BTreeMap<String, Value>,
    ) -> Result<Self, Box<dyn Error>> {
        validate_firestore_fields(&data, true)?;
        let values = plan_update_writes(&expand_merge_set_leaves(data)?)?;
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
        validate_firestore_fields(&data, true)?;
        let values = plan_update_writes(&data)?;
        let must_exist = true;
        let change = Change::Merge { values, must_exist };
        Ok(Self { path, change })
    }

    pub fn delete(path: DocumentPath) -> Self {
        let change = Change::Delete;
        Self { path, change }
    }

    pub fn path(&self) -> &DocumentPath {
        &self.path
    }

    /// Estimated heap bytes while it waits for the end of a block: those of a
    /// document with what it carries.
    pub(crate) fn bytes(&self) -> usize {
        let path = self.path.len();
        let (Change::Replace(values) | Change::Merge { values, .. }) = &self.change else {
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
        let plain = values.plain.values().map(value_bytes);
        let names = values.keys().map(String::len);
        let record = record_bytes(names.chain([path]));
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
        let (mut document, values) = match &self.change {
            Change::Delete => return Ok(None),
            Change::Replace(values) => (BTreeMap::new(), values),
            Change::Merge { values, must_exist } => match current {
                None if *must_exist => {
                    return Err(format!("document not found: {}", self.path).into())
                }
                current => (current.cloned().unwrap_or_default(), values),
            },
        };
        for key in &values.deletes {
            remove_at_field_path(&mut document, &self.segments(key))?;
        }
        for (key, value) in &values.plain {
            insert_at_field_path(&mut document, &self.segments(key), value.clone())?;
        }
        for (key, transform) in &values.transforms {
            let segments = self.segments(key);
            let value = transform.resolve(value_at(&document, &segments), &mut request_time)?;
            insert_at_field_path(&mut document, &segments, value)?;
        }
        validate_firestore_entity_size(&document)?;
        validate_firestore_document_depth(&document)?;
        Ok(Some(document))
    }

    fn segments<'a>(&self, key: &'a str) -> Vec<&'a str> {
        match self.change {
            Change::Merge { .. } => key.split('.').collect(),
            Change::Replace(_) | Change::Delete => vec![key],
        }
    }
}

impl Transform {
    /// The new value of a field that has the value `current`.
    fn resolve(
        &self,
        current: Option<&Value>,
        request_time: &mut impl FnMut() -> Result<Timestamp, Box<dyn Error>>,
    ) -> Result<Value, Box<dyn Error>> {
        let items = || match current {
            Some(Value::Array(items)) => items.to_vec(),
            _ => vec![],
        };
        Ok(match self {
            Self::ServerTimestamp => Value::Timestamp(request_time()?),
            Self::Increment(n) => match current {
                Some(Value::Int(current)) => Value::Int(current.saturating_add(*n)),
                _ => Value::Int(*n),
            },
            Self::ArrayUnion(added) => {
                let mut items = items();
                for item in added.iter() {
                    if !items.contains(item) {
                        items.push(item.clone());
                    }
                }
                Value::from(items)
            }
            Self::ArrayRemove(removed) => {
                let mut items = items();
                items.retain(|item| !removed.contains(item));
                Value::from(items)
            }
        })
    }
}

fn value_at<'a>(document: &'a BTreeMap<String, Value>, segments: &[&str]) -> Option<&'a Value> {
    let (first, rest) = segments.split_first()?;
    match (document.get(*first)?, rest) {
        (value, []) => Some(value),
        (Value::Map(fields), rest) => value_at(fields, rest),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
