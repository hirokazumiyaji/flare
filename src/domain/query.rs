//! Which documents a query gives, and in which order. No backend uses the rules
//! of its server for that: they differ for values of different types and for
//! values that Flare cannot represent.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use super::paths::{DocumentPath, QueryFieldPath};
use crate::domain::firestore_limits::{
    MAX_IN_FILTER_VALUES, MAX_NOT_IN_FILTER_VALUES, MAX_QUERY_STRING_BYTES,
};
use crate::domain::writes::values::check_timestamp;
use crate::value::{Direction, QueryOp, QueryRef, QuerySource, Value};

/// Compares a field of a document with a value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QueryFilter {
    field: QueryFieldPath,
    op: QueryOp,
    value: Value,
}

impl QueryFilter {
    /// Refuses what Firestore does not compare. A reference that is compared
    /// with `__name__` becomes its path.
    pub fn new(field: QueryFieldPath, op: QueryOp, value: Value) -> Result<Self, Box<dyn Error>> {
        let value = if field.is_document_id() {
            let unsupported = match op {
                QueryOp::ArrayContains => Some("array_contains"),
                QueryOp::ArrayContainsAny => Some("array_contains_any"),
                _ => None,
            };
            if let Some(op) = unsupported {
                return Err(format!("{op} filter is not supported on {field}").into());
            }
            match (op, value) {
                (QueryOp::In | QueryOp::NotIn, Value::Array(items)) => {
                    let paths = items.into_inner().into_iter().map(to_document_path);
                    Value::from(paths.collect::<Result<Vec<_>, _>>()?)
                }
                (_, value) => to_document_path(value)?,
            }
        } else {
            check_operand(field.as_str(), &value)?;
            value
        };
        let list = match op {
            QueryOp::In => Some(("in", MAX_IN_FILTER_VALUES)),
            QueryOp::ArrayContainsAny => Some(("array_contains_any", MAX_IN_FILTER_VALUES)),
            QueryOp::NotIn => Some(("not-in", MAX_NOT_IN_FILTER_VALUES)),
            _ => None,
        };
        if let Some((op, max)) = list {
            let Value::Array(items) = &value else {
                return Err(format!("{op} filter requires an array value").into());
            };
            if items.len() > max {
                return Err(format!("{op} filters support at most {max} elements").into());
            }
        }
        Ok(Self { field, op, value })
    }

    fn selects(&self, path: &DocumentPath, fields: &BTreeMap<String, Value>) -> bool {
        if self.field.is_document_id() {
            return self.accepts(&Value::Str(path.clone().into()));
        }
        self.field
            .lookup(fields)
            .is_some_and(|value| self.accepts(value))
    }

    pub fn field(&self) -> &QueryFieldPath {
        &self.field
    }

    pub fn op(&self) -> QueryOp {
        self.op
    }

    pub fn value(&self) -> &Value {
        &self.value
    }

    pub(crate) fn into_value(self) -> Value {
        self.value
    }

    /// Whether the filter selects a document with this `value` in the field.
    /// No filter selects a document without the field, and only `==` finds
    /// `nil`, as in Firestore.
    fn accepts(&self, value: &Value) -> bool {
        fn items(value: &Value) -> &[Value] {
            match value {
                Value::Array(items) => items,
                _ => &[],
            }
        }
        let operand = &self.value;
        if *value == Value::Nil {
            return matches!(self.op, QueryOp::Eq) && *operand == Value::Nil;
        }
        let compares =
            |accept: fn(Ordering) -> bool| value.cmp_for_where(operand).is_some_and(accept);
        match self.op {
            QueryOp::Eq => value == operand,
            QueryOp::Ne => value != operand,
            QueryOp::Gt => compares(Ordering::is_gt),
            QueryOp::Ge => compares(Ordering::is_ge),
            QueryOp::Lt => compares(Ordering::is_lt),
            QueryOp::Le => compares(Ordering::is_le),
            QueryOp::In => items(operand).contains(value),
            QueryOp::NotIn => !items(operand)
                .iter()
                .any(|item| item == value || *item == Value::Nil),
            QueryOp::ArrayContains => *operand != Value::Nil && items(value).contains(operand),
            QueryOp::ArrayContainsAny => items(value)
                .iter()
                .any(|item| *item != Value::Nil && items(operand).contains(item)),
        }
    }
}

/// The names of documents are only compared with other names.
fn to_document_path(value: Value) -> Result<Value, Box<dyn Error>> {
    match value {
        Value::Str(path) => Ok(Value::Str(DocumentPath::try_from(path)?.into())),
        Value::DocRef(reference) => Ok(Value::Str(reference.path.into())),
        other => Err(format!(
            "__name__ filter requires a document path string or doc(), got {}",
            other.inspect()
        )
        .into()),
    }
}

/// Refuses what a script cannot write to a document: a filter with it would
/// find nothing, and the script would not know why.
fn check_operand(field: &str, value: &Value) -> Result<(), Box<dyn Error>> {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            Value::Nil | Value::Bool(_) | Value::Int(_) | Value::DocRef(_) => {}
            Value::Str(text) => check_length(field, text.len())?,
            Value::Bytes(bytes) => check_length(field, bytes.len())?,
            Value::Timestamp(time) => check_timestamp(time, field)?,
            Value::Array(items) => pending.extend(items.iter()),
            Value::Map(fields) => pending.extend(fields.values()),
            _ => return Err(format!("unsupported value in query: {}", value.inspect()).into()),
        }
    }
    Ok(())
}

/// Firestore compares only the beginning of a longer text or byte sequence, so
/// it refuses one in a filter.
fn check_length(field: &str, bytes: usize) -> Result<(), Box<dyn Error>> {
    if bytes >= MAX_QUERY_STRING_BYTES {
        return Err(format!("value for {field} is too large to be used in a query").into());
    }
    Ok(())
}

pub(crate) type QueryMatch<P, D> = Result<(P, D), Box<dyn Error>>;

impl QueryRef {
    /// Whether a document with this path is in the collection, or in one of
    /// the collection group.
    #[inline]
    pub(crate) fn covers(&self, path: &DocumentPath) -> bool {
        match &self.source {
            QuerySource::Collection(source) => {
                let Some((parent, [b'/', name @ ..])) =
                    path.as_bytes().split_at_checked(source.len())
                else {
                    return false;
                };
                parent == source.as_bytes() && !name.contains(&b'/')
            }
            QuerySource::CollectionGroup(id) => {
                let (collection, _) = path.rsplit_once('/').expect("a document has a collection");
                collection
                    .strip_suffix(id.as_str())
                    .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
            }
        }
    }

    /// Whether the filters select a document.
    #[inline]
    pub(crate) fn selects(&self, path: &DocumentPath, fields: &BTreeMap<String, Value>) -> bool {
        self.filters
            .iter()
            .all(|filter| filter.selects(path, fields))
    }

    /// `order_by` also selects: a document without one of its fields has no
    /// place in the order.
    pub(crate) fn has_order_fields(&self, fields: &BTreeMap<String, Value>) -> bool {
        self.order_by
            .iter()
            .all(|(field, _)| field.is_document_id() || field.lookup(fields).is_some())
    }

    /// Documents that are equal in every field of `order_by` are in the order
    /// of their paths.
    #[inline]
    fn compare<P, D>(&self, (left_path, left): &(P, D), (right_path, right): &(P, D)) -> Ordering
    where
        P: Borrow<DocumentPath>,
        D: Borrow<BTreeMap<String, Value>>,
    {
        let by_path = || left_path.borrow().cmp(right_path.borrow());
        for (field, direction) in &self.order_by {
            let ordering = if field.is_document_id() {
                by_path()
            } else {
                let (Some(left), Some(right)) =
                    (field.lookup(left.borrow()), field.lookup(right.borrow()))
                else {
                    unreachable!("a document without the field was not dropped")
                };
                left.cmp_for_order(right)
            };
            match direction {
                _ if ordering.is_eq() => {}
                Direction::Asc => return ordering,
                Direction::Desc => return ordering.reverse(),
            }
        }
        by_path()
    }

    /// How many of `matches` the script would get without `offset` and
    /// `limit`.
    pub(crate) fn count_in<P, D: Borrow<BTreeMap<String, Value>>>(
        &self,
        matches: impl IntoIterator<Item = QueryMatch<P, D>>,
        max_results: usize,
    ) -> Result<i64, Box<dyn Error>> {
        within_budget(matches, max_results).try_fold(0, |count, matched| {
            let (_, fields) = matched?;
            Ok(count + i64::from(self.has_order_fields(fields.borrow())))
        })
    }

    /// The documents of `matches` that the script gets.
    pub(crate) fn page_of<P, D>(
        &self,
        matches: impl IntoIterator<Item = QueryMatch<P, D>>,
        max_results: usize,
    ) -> Result<Vec<(P, D)>, Box<dyn Error>>
    where
        P: Borrow<DocumentPath>,
        D: Borrow<BTreeMap<String, Value>>,
    {
        let mut page = Page::new(self);
        for matched in within_budget(matches, max_results) {
            let (path, fields) = matched?;
            page.push(path, fields);
        }
        Ok(page.finish())
    }
}

/// Collects the documents that the script gets while the matches arrive.
///
/// With `limit`, it holds less than twice the documents up to the end of the
/// page: what is certain to come after that is dropped.
pub(crate) struct Page<'a, P, D> {
    query: &'a QueryRef,
    /// `offset` and `limit` together.
    end: usize,
    rows: Vec<(P, D)>,
}

impl<'a, P: Borrow<DocumentPath>, D: Borrow<BTreeMap<String, Value>>> Page<'a, P, D> {
    pub(crate) fn new(query: &'a QueryRef) -> Self {
        let offset = query.offset.unwrap_or(0);
        let limit = query.limit.unwrap_or(usize::MAX);
        Self {
            query,
            end: offset.saturating_add(limit),
            rows: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, path: P, fields: D) {
        if !self.query.has_order_fields(fields.borrow()) {
            return;
        }
        let row = (path, fields);
        if let (1, [best]) = (self.end, self.rows.as_mut_slice()) {
            if self.query.compare(&row, best).is_lt() {
                *best = row;
            }
            return;
        }
        self.rows.push(row);
        if self.rows.len() >= self.end.saturating_mul(2) {
            let query = self.query;
            self.rows
                .select_nth_unstable_by(self.end, |left, right| query.compare(left, right));
            self.rows.truncate(self.end);
        }
    }

    pub(crate) fn finish(mut self) -> Vec<(P, D)> {
        let offset = self.query.offset.unwrap_or(0);
        if offset >= self.rows.len() || offset == self.end {
            return Vec::new();
        }
        let compare = |left: &(P, D), right: &(P, D)| self.query.compare(left, right);
        if offset > 0 {
            self.rows.select_nth_unstable_by(offset, compare);
        }
        if self.end < self.rows.len() {
            self.rows[offset..].select_nth_unstable_by(self.end - offset, compare);
            self.rows.truncate(self.end);
        }
        self.rows[offset..].sort_by(compare);
        self.rows.into_iter().skip(offset).collect()
    }
}

/// A query has more matches than the budget allows. The runtime tells it from
/// the failures of a backend by its type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueryResultLimitExceeded {
    pub(crate) max_results: usize,
}

impl fmt::Display for QueryResultLimitExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "query result limit exceeded (max {})", self.max_results)
    }
}

impl Error for QueryResultLimitExceeded {}

/// All of `matches`, unless there are more than `max_results`: the first one
/// too many is an error, and none is asked for after it.
fn within_budget<T>(
    matches: impl IntoIterator<Item = Result<T, Box<dyn Error>>>,
    max_results: usize,
) -> impl Iterator<Item = Result<T, Box<dyn Error>>> {
    matches
        .into_iter()
        .enumerate()
        .map(move |(index, matched)| {
            let row = matched?;
            if index >= max_results {
                return Err(QueryResultLimitExceeded { max_results }.into());
            }
            Ok(row)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::firestore_limits::MAX_TIMESTAMP_SECONDS;
    use crate::value::{DocRef, Timestamp};

    fn filter(field: &str, op: QueryOp, value: Value) -> Result<QueryFilter, String> {
        let filter = QueryFilter::new(field.parse().unwrap(), op, value);
        filter.map_err(|error| error.to_string())
    }

    fn list(items: impl IntoIterator<Item = Value>) -> Value {
        Value::from(items.into_iter().collect::<Vec<_>>())
    }

    fn map(value: Value) -> Value {
        Value::from(BTreeMap::from([("k".to_string(), value)]))
    }

    fn bytes(length: usize) -> Value {
        Value::Bytes(vec![0; length].into())
    }

    fn time(seconds: i64) -> Value {
        Value::Timestamp(Timestamp { seconds })
    }

    fn reference(path: &str) -> Value {
        let path = path.parse().unwrap();
        Value::DocRef(DocRef { path })
    }

    #[test]
    fn scope_matches_complete_collection_segments() {
        for (name, path, direct, group) in [
            ("日", "日/x", true, true),
            ("日", "teams/t/日/x", false, true),
            ("日", "毎日/x", false, false),
            ("日", "日記/x", false, false),
            ("日", "日/x/items/y", false, false),
            ("a", "日/x", false, false),
            ("a", "a/x/a/y", false, true),
            ("abc", "a/x", false, false),
            ("users", "teams/t/myusers/x", false, false),
        ] {
            let path = path.parse().unwrap();
            let mut query = QueryRef {
                source: QuerySource::Collection(name.parse().unwrap()),
                filters: vec![],
                order_by: vec![],
                offset: None,
                limit: None,
            };
            assert_eq!(query.covers(&path), direct, "{name}, {path}");
            query.source = QuerySource::CollectionGroup(name.parse().unwrap());
            assert_eq!(query.covers(&path), group, "{name}, {path}");
        }
    }

    #[test]
    fn a_refusal_says_what_is_wrong() {
        use QueryOp::{ArrayContains, ArrayContainsAny, Eq, In, Lt, Ne, NotIn};
        let large = || Value::from("界".repeat(500));
        let ones = |length| list(vec![Value::Int(1); length]);
        let too_large = "value for f is too large to be used in a query";
        let no_path = "__name__ filter requires a document path string or doc(), got ";
        for (field, op, value, expected) in [
            ("f", Eq, large(), too_large),
            ("f", Eq, bytes(1500), too_large),
            ("f", Eq, list([map(list([map(large())]))]), too_large),
            ("f", In, list([Value::Int(1), bytes(1500)]), too_large),
            (
                "f",
                Eq,
                time(MAX_TIMESTAMP_SECONDS + 1),
                "Timestamp seconds exceeds limit for field \"f\".",
            ),
            ("f", In, large(), too_large),
            (
                "f",
                Lt,
                Value::ServerTimestamp,
                "unsupported value in query: ServerTimestamp",
            ),
            (
                "f",
                In,
                list([map(list([Value::Opaque("Double(1.5)".into())]))]),
                "unsupported value in query: Double(1.5)",
            ),
            ("f", In, map(ones(1)), "in filter requires an array value"),
            (
                "f",
                NotIn,
                Value::Nil,
                "not-in filter requires an array value",
            ),
            (
                "f",
                ArrayContainsAny,
                Value::Int(1),
                "array_contains_any filter requires an array value",
            ),
            ("f", In, ones(31), "in filters support at most 30 elements"),
            (
                "f",
                ArrayContainsAny,
                ones(31),
                "array_contains_any filters support at most 30 elements",
            ),
            (
                "f",
                NotIn,
                ones(11),
                "not-in filters support at most 10 elements",
            ),
            (
                "__name__",
                ArrayContains,
                reference("c/d"),
                "array_contains filter is not supported on __name__",
            ),
            (
                "__name__",
                ArrayContainsAny,
                list([reference("c/d")]),
                "array_contains_any filter is not supported on __name__",
            ),
            ("__name__", Eq, Value::Int(1), &format!("{no_path}1")),
            ("__name__", Ne, Value::Nil, &format!("{no_path}nil")),
            (
                "__name__",
                In,
                list([reference("c/d"), map(Value::Nil)]),
                &format!("{no_path}{{\"k\" => nil}}"),
            ),
            (
                "__name__",
                In,
                list([Value::from("c")]),
                "invalid document path: c (expected an even number of segments)",
            ),
            (
                "__name__",
                NotIn,
                reference("c/d"),
                "not-in filter requires an array value",
            ),
        ] {
            assert_eq!(filter(field, op, value), Err(expected.to_string()));
        }
    }

    #[test]
    fn a_filter_takes_what_firestore_compares() {
        use QueryOp::{ArrayContains, ArrayContainsAny, Eq, In, NotIn};
        let longest = Value::from("界".repeat(499) + "ab");
        for (op, value) in [
            (Eq, longest.clone()),
            (Eq, bytes(1499)),
            (Eq, time(MAX_TIMESTAMP_SECONDS)),
            (ArrayContains, map(longest.clone())),
            (In, list(vec![longest.clone(); 30])),
            (ArrayContainsAny, list(vec![longest.clone(); 30])),
            (NotIn, list(vec![longest; 10])),
        ] {
            let filter = filter("f", op, value.clone()).unwrap();
            assert_eq!((filter.op(), filter.value()), (op, &value));
        }
    }

    /// The limit for a text is not one for a path: every id may be that long.
    #[test]
    fn names_of_documents_are_compared_as_paths() {
        let id = "x".repeat(1500);
        let path = format!("{id}/{id}");
        let name = |op, value| filter("__name__", op, value).unwrap().into_value();
        let text = Value::from(path.as_str());
        assert_eq!(name(QueryOp::Eq, text.clone()), text);
        assert_eq!(name(QueryOp::Gt, reference(&path)), text);
        let both = list([reference(&path), text.clone()]);
        assert_eq!(name(QueryOp::In, both), list([text.clone(), text]));
    }

    #[test]
    fn ordered_windows_match_full_order_across_offsets_and_ties() {
        let candidates: Vec<_> = (0..1000)
            .map(|i| {
                let n = i * 617 % 1000;
                let path: DocumentPath = format!("c/{n:04}").parse().unwrap();
                let mut fields = BTreeMap::from([("group".into(), Value::Int(n % 3))]);
                if n % 11 != 0 {
                    let meta = BTreeMap::from([("rank".into(), Value::Int(n % 5))]);
                    fields.insert("meta".into(), Value::from(meta));
                }
                (path, fields)
            })
            .collect();
        let mut expected: Vec<_> = (0..1000).filter(|n| n % 11 != 0).collect();
        expected.sort_by_key(|&n| (n % 3, std::cmp::Reverse(n % 5), n));
        let order = vec![
            ("group".parse().unwrap(), Direction::Asc),
            ("meta.rank".parse().unwrap(), Direction::Desc),
        ];
        for (start, count) in [
            (0, Some(0)),
            (0, Some(1)),
            (1, Some(10)),
            (31, Some(30)),
            (480, Some(11)),
            (900, Some(1)),
            (900, Some(20)),
            (908, None),
            (909, Some(1)),
            (3, Some(usize::MAX)),
            (usize::MAX, Some(1)),
        ] {
            let query = QueryRef {
                source: QuerySource::Collection("c".parse().unwrap()),
                filters: vec![],
                order_by: order.clone(),
                offset: Some(start),
                limit: count,
            };
            let inputs = || candidates.iter().map(|(path, fields)| Ok((path, fields)));
            let page = query.page_of(inputs(), candidates.len()).unwrap();
            let paths = page.into_iter().map(|(path, _)| path.to_string());
            let wanted = expected
                .iter()
                .skip(start)
                .take(count.unwrap_or(usize::MAX))
                .map(|n| format!("c/{n:04}"));
            assert!(paths.eq(wanted), "offset {start}, limit {count:?}");
            assert!(query.page_of(inputs(), candidates.len() - 1).is_err());
        }
    }

    #[test]
    fn a_page_drops_what_comes_after_its_end() {
        let query = QueryRef {
            source: QuerySource::Collection("c".parse().unwrap()),
            filters: vec![],
            order_by: vec![("n".parse().unwrap(), Direction::Asc)],
            offset: Some(30),
            limit: Some(50),
        };
        let mut page = Page::new(&query);
        for n in (0..1000).map(|i| i * 617 % 1000) {
            let fields = BTreeMap::from([("n".into(), Value::Int(n))]);
            let path: DocumentPath = format!("c/{n}").parse().unwrap();
            page.push(path, fields);
            assert!(page.rows.len() < 160);
        }
        let paths = page.finish().into_iter().map(|(path, _)| path.to_string());
        let expected = (30..80).map(|n| format!("c/{n}"));
        assert!(paths.eq(expected));
    }
}
