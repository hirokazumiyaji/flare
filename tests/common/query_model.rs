//! Spec §7 as a model: what a query returns for a set of documents. It shares
//! no code with the crate's matching and ordering, so a backend that agrees
//! with it for random documents and queries follows the specification.
#![allow(dead_code)]

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::error::Error;

use flare::firestore::WriteOp;
use flare::value::{Direction, DocRef, QueryFilter, QueryOp, QueryRef, QuerySource, Timestamp};
use flare::{DocumentPath, Firestore, Value};
use proptest::collection::{btree_map, vec};
use proptest::option;
use proptest::prelude::*;
use proptest::sample::{select, subsequence};
use proptest::test_runner::TestCaseError;

type Fields = BTreeMap<String, Value>;
type Row = (DocumentPath, Fields);

/// The one field of a generated query that no query may name.
const INVALID_FIELD: &str = "a..b";

/// A value as it is compared. The variants are in the order of the types, and
/// the derived order is the one the specification describes for each of them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Nil,
    Bool(bool),
    Int(i64),
    Timestamp(i64),
    Str(Vec<u8>),
    Bytes(Vec<u8>),
    DocRef(Vec<u8>),
    Array(Vec<Key>),
    Map(Vec<(Vec<u8>, Key)>),
}

impl Key {
    pub fn of(value: &Value) -> Self {
        match value {
            Value::Nil => Self::Nil,
            Value::Bool(bool) => Self::Bool(*bool),
            Value::Int(int) => Self::Int(*int),
            Value::Timestamp(timestamp) => Self::Timestamp(timestamp.seconds),
            Value::Str(text) => Self::Str(text.as_bytes().to_vec()),
            Value::Bytes(bytes) => Self::Bytes(bytes.to_vec()),
            Value::DocRef(DocRef { path }) => Self::DocRef(path.as_bytes().to_vec()),
            Value::Array(items) => Self::Array(items.iter().map(Self::of).collect()),
            Value::Map(map) => Self::Map(
                map.iter()
                    .map(|(key, value)| (key.as_bytes().to_vec(), Self::of(value)))
                    .collect(),
            ),
            other => panic!("not a document value: {other:?}"),
        }
    }

    /// A `__name__` filter takes a path as a string or as a reference.
    fn into_name(self) -> Self {
        match self {
            Self::DocRef(path) => Self::Str(path),
            Self::Array(names) => Self::Array(names.into_iter().map(Self::into_name).collect()),
            name => name,
        }
    }

    /// How the two compare, if `<` and `>` are defined between them.
    fn cmp_same_type(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Bool(_), Self::Bool(_))
            | (Self::Int(_), Self::Int(_))
            | (Self::Timestamp(_), Self::Timestamp(_))
            | (Self::Str(_), Self::Str(_))
            | (Self::Bytes(_), Self::Bytes(_)) => Some(self.cmp(other)),
            _ => None,
        }
    }

    fn items(&self) -> &[Self] {
        match self {
            Self::Array(items) => items,
            _ => &[],
        }
    }
}

#[derive(Debug, Clone)]
pub struct Case {
    /// Every path a case can use, with the fields of those that exist.
    documents: Vec<(DocumentPath, Option<Fields>)>,
    queries: Vec<QueryRef>,
}

/// Documents below `root` and queries for the collection `root/id` or for the
/// collection group `id`. All values of a case are made of the same few
/// scalars, because few queries would select anything otherwise.
pub fn arb_case(root: &str, id: &str) -> impl Strategy<Value = Case> {
    let collection = format!("{root}/{id}");
    let paths: Vec<_> = ["a", "a_", "b", "é"]
        .iter()
        .map(|name| format!("{collection}/{name}"))
        .flat_map(|path| {
            let nested = format!("{path}/{id}/a");
            let similar = format!("{path}/x{id}/a");
            [path, nested, similar].map(|path| path.parse::<DocumentPath>().unwrap())
        })
        .collect();
    let sources = vec![
        QuerySource::Collection(collection.parse().unwrap()),
        QuerySource::CollectionGroup(id.parse().unwrap()),
    ];
    vec(arb_scalar(), 4).prop_flat_map(move |scalars| {
        let value = arb_field_value(select(scalars)).boxed();
        let fields = option::weighted(0.7, arb_fields(value.clone()));
        let query = arb_query(sources.clone(), value, paths.clone());
        let paths = paths.clone();
        (vec(fields, paths.len()), vec(query, 1..8)).prop_map(move |(documents, queries)| Case {
            documents: paths.iter().cloned().zip(documents).collect(),
            queries,
        })
    })
}

fn arb_query(
    sources: Vec<QuerySource>,
    value: BoxedStrategy<Value>,
    paths: Vec<DocumentPath>,
) -> impl Strategy<Value = QueryRef> {
    let order_by = prop_oneof![
        15 => subsequence(vec!["a", "b", "m.x", "m", "__name__"], 0..3).prop_shuffle(),
        1 => Just(vec!["a", INVALID_FIELD]),
    ];
    let directions = vec(select(vec![Direction::Asc, Direction::Desc]), 2);
    (
        select(sources),
        vec(arb_filter(value, paths), 0..3),
        (order_by, directions),
        option::of(0..5usize),
        option::of(0..5usize),
    )
        .prop_map(
            |(source, filters, (fields, directions), offset, limit)| QueryRef {
                source,
                filters,
                order_by: fields
                    .into_iter()
                    .map(str::to_string)
                    .zip(directions)
                    .collect(),
                offset,
                limit,
            },
        )
}

pub fn arb_scalar() -> impl Strategy<Value = Value> + Clone {
    prop_oneof![
        Just(Value::Nil),
        any::<bool>().prop_map(Value::Bool),
        (-1..2i64).prop_map(Value::Int),
        (-1..2i64).prop_map(|seconds| Value::Timestamp(Timestamp { seconds })),
        select(vec!["", "a", "ab", "b", "é"]).prop_map(Value::from),
        select(vec![&b""[..], b"a", b"ab", b"\xff"]).prop_map(|bytes| Value::Bytes(bytes.into())),
        select(vec!["c/a", "c/b"]).prop_map(|path| Value::DocRef(DocRef {
            path: path.parse().unwrap()
        })),
    ]
}

pub fn arb_field_value(
    scalar: impl Strategy<Value = Value> + Clone + 'static,
) -> impl Strategy<Value = Value> {
    let map = btree_map(select(vec!["x", "y"]), scalar.clone(), 0..3).prop_map(|map| {
        let fields = map.into_iter().map(|(key, value)| (key.to_string(), value));
        Value::from(fields.collect::<Fields>())
    });
    let item = prop_oneof![3 => scalar.clone(), 1 => map.clone()];
    prop_oneof![
        3 => scalar,
        1 => vec(item, 0..3).prop_map(Value::from),
        1 => map,
    ]
}

fn arb_fields(value: BoxedStrategy<Value>) -> impl Strategy<Value = Fields> {
    vec(option::weighted(0.8, value), 3).prop_map(|values| {
        ["a", "b", "m"]
            .into_iter()
            .zip(values)
            .filter_map(|(name, value)| Some((name.to_string(), value?)))
            .collect()
    })
}

fn arb_filter(
    value: BoxedStrategy<Value>,
    paths: Vec<DocumentPath>,
) -> impl Strategy<Value = QueryFilter> {
    use QueryOp::{ArrayContains, ArrayContainsAny, Eq, Ge, Gt, In, Le, Lt, Ne, NotIn};
    let ops = vec![Eq, Ne, Gt, Ge, Lt, Le, In, NotIn];
    let field_ops = [ops.clone(), vec![ArrayContains, ArrayContainsAny]].concat();
    let operand = |op, value: BoxedStrategy<Value>| match op {
        In | NotIn | ArrayContainsAny => vec(value, 0..4).prop_map(Value::from).boxed(),
        _ => value,
    };
    let fields = prop_oneof![15 => select(vec!["a", "b", "m.x", "m"]), 1 => Just(INVALID_FIELD)];
    let field = (fields, select(field_ops)).prop_flat_map(move |(field, op)| {
        operand(op, value.clone()).prop_map(move |value| (field, op, value))
    });
    let name = (select(paths), any::<bool>()).prop_map(|(path, as_text)| match as_text {
        true => Value::from(path.as_str()),
        false => Value::DocRef(DocRef { path }),
    });
    let name = select(ops).prop_flat_map(move |op| {
        operand(op, name.clone().boxed()).prop_map(move |value| ("__name__", op, value))
    });
    prop_oneof![5 => field, 1 => name].prop_map(|(field, op, value)| QueryFilter {
        field: field.to_string(),
        op,
        value,
    })
}

fn lookup(path: &str, fields: &Fields, field: &str) -> Option<Key> {
    if field == "__name__" {
        return Some(Key::Str(path.as_bytes().to_vec()));
    }
    let (first, nested) = match field.split_once('.') {
        Some((first, nested)) => (first, Some(nested)),
        None => (field, None),
    };
    match (fields.get(first)?, nested) {
        (value, None) => Some(Key::of(value)),
        (Value::Map(map), Some(nested)) => Some(Key::of(map.get(nested)?)),
        _ => None,
    }
}

fn selects(filter: &QueryFilter, path: &str, fields: &Fields) -> bool {
    let Some(field) = lookup(path, fields, &filter.field) else {
        return false;
    };
    let operand = match filter.field.as_str() {
        "__name__" => Key::of(&filter.value).into_name(),
        _ => Key::of(&filter.value),
    };
    if field == Key::Nil {
        return filter.op == QueryOp::Eq && operand == Key::Nil;
    }
    let ordering = field.cmp_same_type(&operand);
    match filter.op {
        QueryOp::Eq => field == operand,
        QueryOp::Ne => field != operand,
        QueryOp::Lt => ordering.is_some_and(Ordering::is_lt),
        QueryOp::Le => ordering.is_some_and(Ordering::is_le),
        QueryOp::Gt => ordering.is_some_and(Ordering::is_gt),
        QueryOp::Ge => ordering.is_some_and(Ordering::is_ge),
        QueryOp::In => operand.items().contains(&field),
        QueryOp::NotIn => ![&Key::Nil, &field]
            .iter()
            .any(|key| operand.items().contains(key)),
        QueryOp::ArrayContains => operand != Key::Nil && field.items().contains(&operand),
        QueryOp::ArrayContainsAny => field
            .items()
            .iter()
            .any(|item| *item != Key::Nil && operand.items().contains(item)),
    }
}

fn belongs_to(source: &QuerySource, path: &str) -> bool {
    let (collection, _) = path.rsplit_once('/').expect("a document path");
    match source {
        QuerySource::Collection(source) => collection == source.as_str(),
        QuerySource::CollectionGroup(id) => collection.rsplit('/').next() == Some(id),
    }
}

fn compare(order_by: &[(String, Direction)], left: &Row, right: &Row) -> Ordering {
    order_by
        .iter()
        .map(|(field, direction)| {
            let key = |(path, fields): &Row| lookup(path, fields, field);
            match direction {
                Direction::Asc => key(left).cmp(&key(right)),
                Direction::Desc => key(right).cmp(&key(left)),
            }
        })
        .find(|ordering| ordering.is_ne())
        .unwrap_or_else(|| left.0.cmp(&right.0))
}

impl Case {
    /// How many documents the filters select, which is what the budget limits,
    /// and those that have every field of the order, in that order.
    fn answer(&self, query: &QueryRef) -> Result<(usize, Vec<Row>), String> {
        let order = || query.order_by.iter().map(|(field, _)| field);
        let mut named = query.filters.iter().map(|f| &f.field).chain(order());
        if named.any(|field| field == INVALID_FIELD) {
            return Err("invalid field path: a..b (empty field segment)".to_string());
        }
        let mut rows: Vec<Row> = self
            .documents
            .iter()
            .filter_map(|(path, fields)| Some((path.clone(), fields.clone()?)))
            .filter(|(path, _)| belongs_to(&query.source, path))
            .filter(|(path, fields)| query.filters.iter().all(|f| selects(f, path, fields)))
            .collect();
        let selected = rows.len();
        rows.retain(|(path, fields)| order().all(|field| lookup(path, fields, field).is_some()));
        rows.sort_by(|left, right| compare(&query.order_by, left, right));
        Ok((selected, rows))
    }

    /// Store the documents in `backend`, then compare its answers.
    pub fn check(&self, backend: &mut impl Firestore) -> Result<(), TestCaseError> {
        let writes = self.documents.iter().cloned();
        let writes = writes.map(|(path, fields)| match fields {
            Some(data) => WriteOp::Set {
                path,
                data,
                merge: false,
            },
            None => WriteOp::Delete { path },
        });
        backend.apply(writes.collect()).unwrap();
        let mut queries = self.queries.iter();
        queries.try_for_each(|query| self.check_query(query, backend))
    }

    /// Run the query in every way there is, with result budgets around what it
    /// needs.
    fn check_query(&self, query: &QueryRef, backend: &impl Firestore) -> Result<(), TestCaseError> {
        let answer = self.answer(query);
        let selected = answer.as_ref().map_or(0, |(selected, _)| *selected);
        let count = answer.clone().map(|(_, rows)| rows.len() as i64);
        let page = answer.map(|(_, rows)| {
            let rows = rows.into_iter().skip(query.offset.unwrap_or(0));
            rows.take(query.limit.unwrap_or(usize::MAX))
                .collect::<Vec<_>>()
        });
        let text = |error: Box<dyn Error>| error.to_string();
        prop_assert_eq!(&backend.run_query_page(query).map_err(text), &page);
        prop_assert_eq!(&backend.count_query(query).map_err(text), &count);
        for max in [0, selected.saturating_sub(1), selected, selected + 1] {
            let exceeded = format!("query result limit exceeded (max {max})");
            let bounded_count = match selected > max {
                true => Err(exceeded.clone()),
                false => count.clone(),
            };
            let bounded_page = match selected > max && query.limit != Some(0) {
                true => Err(exceeded),
                false => page.clone(),
            };
            prop_assert_eq!(
                backend.run_query_bounded(query, max).map_err(text),
                bounded_page
            );
            prop_assert_eq!(
                backend.count_query_bounded(query, max).map_err(text),
                bounded_count
            );
        }
        Ok(())
    }
}
