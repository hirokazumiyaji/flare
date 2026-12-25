//! What a write does to a document. Both backends plan a commit with this
//! module before they change anything, so that they cannot disagree.

use std::collections::BTreeMap;
use std::error::Error;

use super::{
    expand_merge_set_leaves, insert_at_field_path, plan_update_writes, remove_at_field_path,
    split_write_values, validate_firestore_document_depth, validate_firestore_entity_size,
    validate_write_op, WriteOp, WriteValues,
};
use crate::domain::paths::DocumentPath;
use crate::value::{Shared, Timestamp, Value};

#[derive(Debug)]
pub(crate) struct WritePlan {
    pub(crate) path: DocumentPath,
    pub(crate) change: Change,
}

#[derive(Debug)]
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

impl WritePlan {
    pub(crate) fn new(op: WriteOp) -> Result<Self, Box<dyn Error>> {
        validate_write_op(&op)?;
        let (path, change) = match op {
            WriteOp::Delete { path } => (path, Change::Delete),
            WriteOp::Set {
                path,
                data,
                merge: false,
            } => {
                let values = split_write_values(&data);
                if !values.deletes.is_empty() {
                    return Err("delete_field() cannot be used with set() without merge".into());
                }
                (path, Change::Replace(values))
            }
            WriteOp::Set {
                path,
                data,
                merge: true,
            } => {
                let values = plan_update_writes(&expand_merge_set_leaves(data)?)?;
                let must_exist = false;
                (path, Change::Merge { values, must_exist })
            }
            WriteOp::Update { path, data } => {
                let values = plan_update_writes(&data)?;
                let must_exist = true;
                (path, Change::Merge { values, must_exist })
            }
        };
        Ok(Self { path, change })
    }

    /// The document after the write, or `None` if the write deletes it.
    ///
    /// `request_time` is called for every `server_timestamp()`. The caller
    /// makes sure that it is the same time in the whole commit.
    pub(crate) fn apply(
        &self,
        current: Option<&BTreeMap<String, Value>>,
        request_time: &mut impl FnMut() -> Result<Timestamp, Box<dyn Error>>,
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
            let value = transform.resolve(value_at(&document, &segments), request_time)?;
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
