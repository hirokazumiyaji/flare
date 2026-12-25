use std::collections::BTreeMap;
use std::error::Error;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ast::Stmt;
use crate::domain::accounting::Measure;
use crate::domain::paths::{CollectionGroupId, CollectionPath, DocumentPath, QueryFieldPath};
use crate::error::check_limit;

mod inspect;
mod shared;
mod text;

pub(crate) use inspect::LimitedText;
pub use shared::Shared;
pub use text::Text;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Str(Text),
    /// UTF-8 ではないデータも失わず保持するバイナリ値。
    /// `bytes([0, 255])` で生成し、Storage の内容として往返する。
    Bytes(Arc<[u8]>),
    Bool(bool),
    Nil,
    Array(Shared<Vec<Value>>),
    Map(Shared<BTreeMap<String, Value>>),
    Timestamp(Timestamp),
    ServerTimestamp,
    ArrayUnion(Shared<Vec<Value>>),
    ArrayRemove(Shared<Vec<Value>>),
    DeleteField,
    Increment(i64),
    /// emulator が読んだ flare 外の型(double / geo_point)の表示専用値。
    /// スクリプトからは生成できず、書き戻しもできない。
    Opaque(String),
    /// A local Firebase Auth session.  This is intentionally a distinct value
    /// from a Map so token fields cannot be accidentally interpolated by the
    /// ordinary `inspect`/`to_s` paths.
    AuthSession(Box<crate::auth::AuthSession>),
    /// A token projected out of an AuthSession for script field access.  The
    /// raw token is never represented as a script Value.
    RedactedToken(&'static str),
    Module(BuiltinModule),
    DocRef(DocRef),
    CollectionRef(CollectionRef),
    CollectionGroupRef(CollectionGroupRef),
    QueryRef(Shared<QueryRef>),
    Func(Arc<UserFunc>),
}

// Every array element and map entry is a whole `Value`, so one large variant
// would multiply the memory of all of them. Box such a variant instead.
const _: () = assert!(std::mem::size_of::<Value>() <= 32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinModule {
    Firestore,
    Auth,
    Storage,
    IO,
    File,
    JSON,
    CSV,
    YAML,
}

impl BuiltinModule {
    pub fn name(self) -> &'static str {
        match self {
            Self::Firestore => "Firestore",
            Self::Auth => "Auth",
            Self::Storage => "Storage",
            Self::IO => "IO",
            Self::File => "File",
            Self::JSON => "JSON",
            Self::CSV => "CSV",
            Self::YAML => "YAML",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "Firestore" => Some(Self::Firestore),
            "Auth" => Some(Self::Auth),
            "Storage" => Some(Self::Storage),
            "IO" => Some(Self::IO),
            "File" => Some(Self::File),
            "JSON" => Some(Self::JSON),
            "CSV" => Some(Self::CSV),
            "YAML" => Some(Self::YAML),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Timestamp {
    pub seconds: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DocRef {
    pub path: DocumentPath,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CollectionRef {
    pub path: CollectionPath,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CollectionGroupRef {
    pub id: CollectionGroupId,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryRef {
    pub source: QuerySource,
    pub filters: Vec<QueryFilter>,
    pub order_by: Vec<(QueryFieldPath, Direction)>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum QuerySource {
    Collection(CollectionPath),
    CollectionGroup(CollectionGroupId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    In,
    NotIn,
    ArrayContains,
    ArrayContainsAny,
}

impl QueryOp {
    pub fn parse(s: &str) -> Result<Self, Box<dyn Error>> {
        Ok(match s {
            "==" => Self::Eq,
            "!=" => Self::Ne,
            ">" => Self::Gt,
            ">=" => Self::Ge,
            "<" => Self::Lt,
            "<=" => Self::Le,
            "in" => Self::In,
            "not-in" => Self::NotIn,
            "array_contains" => Self::ArrayContains,
            "array_contains_any" => Self::ArrayContainsAny,
            other => return Err(format!("unsupported query op: {other}").into()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Asc,
    Desc,
}

impl Direction {
    pub fn parse(s: &str) -> Result<Self, Box<dyn Error>> {
        Ok(match s {
            "asc" => Self::Asc,
            "desc" => Self::Desc,
            other => {
                return Err(format!(
                    "order_by direction must be \"asc\" or \"desc\", got {other:?}"
                )
                .into())
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryFilter {
    pub field: QueryFieldPath,
    pub op: QueryOp,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UserFunc {
    pub params: Arc<[crate::ast::FuncParam]>,
    pub body: Arc<[Stmt]>,
}

impl UserFunc {
    pub fn new(
        params: impl Into<Arc<[crate::ast::FuncParam]>>,
        body: impl Into<Arc<[Stmt]>>,
    ) -> Self {
        Self {
            params: params.into(),
            body: body.into(),
        }
    }
}

/// Validate a runtime value without recursively walking its Rust data
/// structure.  Runtime values can come from a backend, so checking only
/// parser-generated literals is not sufficient.  The root has depth zero;
/// nested arrays/maps increase the depth by one.
pub fn validate_value_depth(value: &Value, max_depth: usize) -> Result<(), Box<dyn Error>> {
    validate_value_limits(value, Some(max_depth), None).map(|_| ())
}

/// Total content bytes of a value tree.
///
/// Counts every string and byte sequence the tree holds, at any nesting
/// level: `Str`, `Bytes`, and `Opaque` content, `Map` keys, the paths and IDs
/// inside document, collection, and collection-group references, a query's
/// source and field names, and the user fields and tokens of an `AuthSession`.
/// Container overhead (`Vec` / `BTreeMap` bookkeeping and enum tags),
/// numbers, booleans, timestamps, and function bodies count zero.
pub fn value_bytes(value: &Value) -> usize {
    Measure::of(value).cost.bytes
}

/// Total number of nodes in a value tree.
///
/// Counts the same nodes as the `max_value_nodes` budget: the root counts as
/// one and every array element, map value, and query filter value adds its own
/// subtree. Each `order_by` entry of a query adds one more.
pub fn value_nodes(value: &Value) -> usize {
    Measure::of(value).cost.nodes
}

/// Validate both nesting and total node count of a runtime value and return the
/// observed maximum depth.
///
/// The root is depth 0 and counts as one node, so `max_depth = 0` accepts only
/// a value that has no children (a leaf, an empty array, or an empty map).
pub fn validate_value_limits(
    value: &Value,
    max_depth: Option<usize>,
    max_nodes: Option<usize>,
) -> Result<usize, Box<dyn Error>> {
    validate_value_limits_with_sizes(value, max_depth, max_nodes, None, None)
}

/// Validate nesting, total node count, and individual string/bytes sizes of a runtime
/// value.
///
/// This is the individual-size validator; use
/// [`validate_value_limits_with_bytes`] to also enforce the aggregate
/// value-byte budget.
pub fn validate_value_limits_with_sizes(
    value: &Value,
    max_depth: Option<usize>,
    max_nodes: Option<usize>,
    max_string_bytes: Option<usize>,
    max_bytes_size: Option<usize>,
) -> Result<usize, Box<dyn Error>> {
    validate_value_limits_with_bytes(
        value,
        max_depth,
        max_nodes,
        max_string_bytes,
        max_bytes_size,
        None,
    )
}

/// Validate nesting, total node count, individual string/bytes sizes, and the
/// aggregate content-byte budget of a runtime value.
///
/// `max_value_nodes` and `max_value_bytes` count what [`value_nodes`] and
/// [`value_bytes`] count, and `max_string_bytes` applies to every string
/// [`value_bytes`] counts except session tokens. The budgets are inclusive:
/// exactly the limit is valid.
pub fn validate_value_limits_with_bytes(
    value: &Value,
    max_depth: Option<usize>,
    max_nodes: Option<usize>,
    max_string_bytes: Option<usize>,
    max_bytes_size: Option<usize>,
    max_value_bytes: Option<usize>,
) -> Result<usize, Box<dyn Error>> {
    let measure = Measure::of(value);
    check_limit("value nesting", measure.depth, max_depth)?;
    check_limit("string size", measure.longest_string, max_string_bytes)?;
    check_limit("bytes size", measure.longest_bytes, max_bytes_size)?;
    check_limit("value byte", measure.cost.bytes, max_value_bytes)?;
    check_limit("value node", measure.cost.nodes, max_nodes)?;
    Ok(measure.depth)
}

impl Timestamp {
    pub fn now() -> Result<Self, Box<dyn Error>> {
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        Ok(Self { seconds })
    }

    /// Unix 秒を RFC3339 (UTC, `+00:00`) に整形する。範囲外はエラー。
    pub fn to_rfc3339(&self) -> Result<String, Box<dyn Error>> {
        let dt = time::OffsetDateTime::from_unix_timestamp(self.seconds)
            .ok()
            .filter(|dt| (1..=9999).contains(&dt.year()))
            .ok_or("timestamp out of range")?;
        Ok(format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
            dt.year(),
            u8::from(dt.month()),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
        ))
    }
}

/// Iterator over the direct children of a composite [`Value`].
///
/// A concrete enum keeps the hot budget walks allocation-free.
pub(crate) enum ValueChildren<'a> {
    Array(std::slice::Iter<'a, Value>),
    Map(std::collections::btree_map::Values<'a, String, Value>),
    Filters(std::slice::Iter<'a, QueryFilter>),
}

impl<'a> Iterator for ValueChildren<'a> {
    type Item = &'a Value;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Array(iter) => iter.next(),
            Self::Map(iter) => iter.next(),
            Self::Filters(iter) => iter.next().map(|filter| &filter.value),
        }
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Self::Str(text.into())
    }
}

impl From<String> for Value {
    fn from(text: String) -> Self {
        Self::Str(text.into())
    }
}

impl From<Vec<Value>> for Value {
    fn from(items: Vec<Value>) -> Self {
        Self::Array(items.into())
    }
}

impl From<BTreeMap<String, Value>> for Value {
    fn from(map: BTreeMap<String, Value>) -> Self {
        Self::Map(map.into())
    }
}

impl Value {
    pub fn truthy(&self) -> bool {
        !matches!(self, Value::Bool(false) | Value::Nil)
    }

    /// The direct children of a container and the place its measure is kept, or
    /// `None` for a value without children.
    ///
    /// This is the single source of truth for the variants that hold other
    /// values: every budget descends through it. What a node holds besides its
    /// children is counted by [`Measure::of_node`]. A function body is an AST
    /// the parser already bounded.
    pub(crate) fn container(&self) -> Option<(ValueChildren<'_>, &OnceLock<Measure>)> {
        match self {
            Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
                Some((ValueChildren::Array(items.iter()), items.measure()))
            }
            Value::Map(map) => Some((ValueChildren::Map(map.values()), map.measure())),
            Value::QueryRef(query) => Some((
                ValueChildren::Filters(query.filters.iter()),
                query.measure(),
            )),
            Value::Int(_)
            | Value::Str(_)
            | Value::Bytes(_)
            | Value::Bool(_)
            | Value::Nil
            | Value::Timestamp(_)
            | Value::ServerTimestamp
            | Value::DeleteField
            | Value::Increment(_)
            | Value::Opaque(_)
            | Value::AuthSession(_)
            | Value::RedactedToken(_)
            | Value::Module(_)
            | Value::DocRef(_)
            | Value::CollectionRef(_)
            | Value::CollectionGroupRef(_)
            | Value::Func(_) => None,
        }
    }

    /// クエリ `order_by` 用の全順序。同型は自然順(Int 数値順 / Str 辞書順 /
    /// Bool `false < true` / Timestamp 秒 / Bytes の辞書順 / DocRef はパスの
    /// 辞書順 / Map はソート済みエントリをキー→値の順で比較)、異型は Nil <
    /// Bool < Int < Timestamp < Str < Bytes < DocRef < Array < Map < その他の
    /// 型ランクで比べる。両バックエンドの決定性を同じコードで保証するために
    /// 使う(spec §7)。
    pub fn cmp_for_order(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Value::Int(x), Value::Int(y)) => x.cmp(y),
            (Value::Str(x), Value::Str(y)) => x.cmp(y),
            (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
            (Value::Timestamp(x), Value::Timestamp(y)) => x.seconds.cmp(&y.seconds),
            (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
            (Value::DocRef(x), Value::DocRef(y)) => x.path.cmp(&y.path),
            (Value::Array(x), Value::Array(y)) => x
                .iter()
                .zip(y.iter())
                .map(|(a, b)| a.cmp_for_order(b))
                .find(|o| o.is_ne())
                .unwrap_or_else(|| x.len().cmp(&y.len())),
            (Value::Map(x), Value::Map(y)) => x
                .iter()
                .zip(y.iter())
                .map(|((xk, xv), (yk, yv))| xk.cmp(yk).then_with(|| xv.cmp_for_order(yv)))
                .find(|o| o.is_ne())
                .unwrap_or_else(|| x.len().cmp(&y.len())),
            _ => type_rank(self).cmp(&type_rank(other)),
        }
    }

    /// クエリ `where` の大小比較。同じ順序関係を持つ型だけが比較可能。
    ///
    /// `order_by` の全順序とは別の契約である。Nil / Array / Map は
    /// `where` の大小比較では順序付けられず、異型も比較結果にならない。
    /// emulator の Firestore 型順序に依存しないための共通実装。
    pub fn cmp_for_where(&self, other: &Self) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
            (Value::Str(x), Value::Str(y)) => Some(x.cmp(y)),
            (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
            (Value::Timestamp(x), Value::Timestamp(y)) => Some(x.seconds.cmp(&y.seconds)),
            (Value::Bytes(x), Value::Bytes(y)) => Some(x.cmp(y)),
            _ => None,
        }
    }
}

fn type_rank(v: &Value) -> u8 {
    match v {
        Value::Nil => 0,
        Value::Bool(_) => 1,
        Value::Int(_) => 2,
        Value::Timestamp(_) => 3,
        Value::Str(_) => 4,
        Value::Bytes(_) => 5,
        Value::DocRef(_) => 6,
        Value::Array(_) => 7,
        Value::Map(_) => 8,
        _ => 9,
    }
}

impl CollectionRef {
    pub fn to_query(&self) -> QueryRef {
        QueryRef {
            source: QuerySource::Collection(self.path.clone()),
            filters: vec![],
            order_by: vec![],
            offset: None,
            limit: None,
        }
    }
}

impl CollectionGroupRef {
    pub fn to_query(&self) -> QueryRef {
        QueryRef {
            source: QuerySource::CollectionGroup(self.id.clone()),
            filters: vec![],
            order_by: vec![],
            offset: None,
            limit: None,
        }
    }
}

impl Value {
    /// Flare の型名を返す。`type_of(v)` および `v.type_of()` に使う。
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Int(_) => "Int",
            Self::Str(_) => "Str",
            Self::Bytes(_) => "Bytes",
            Self::Bool(_) => "Bool",
            Self::Nil => "Nil",
            Self::Array(_) => "Array",
            Self::Map(_) => "Map",
            Self::Timestamp(_) => "Timestamp",
            Self::ServerTimestamp => "ServerTimestamp",
            Self::ArrayUnion(_) => "ArrayUnion",
            Self::ArrayRemove(_) => "ArrayRemove",
            Self::DeleteField => "DeleteField",
            Self::Increment(_) => "Increment",
            Self::Opaque(_) => "Opaque",
            Self::AuthSession(_) => "AuthSession",
            Self::RedactedToken(_) => "RedactedToken",
            Self::Module(_) => "Module",
            Self::DocRef(_) => "DocRef",
            Self::CollectionRef(_) => "CollectionRef",
            Self::CollectionGroupRef(_) => "CollectionGroupRef",
            Self::QueryRef(_) => "QueryRef",
            Self::Func(_) => "Function",
        }
    }
}

/// Drop a `Value` iteratively using an explicit heap stack, avoiding native stack
/// overflow when dropping deeply nested structures.
pub fn drop_value_iteratively(value: Value) {
    let mut stack = vec![value];
    while let Some(val) = stack.pop() {
        // Content that something else still owns does not end here.
        match val {
            Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
                stack.extend(items.try_into_inner().into_iter().flatten());
            }
            Value::Map(map) => {
                stack.extend(
                    map.try_into_inner()
                        .into_iter()
                        .flat_map(BTreeMap::into_values),
                );
            }
            Value::QueryRef(query) => {
                let filters = query.try_into_inner().map(|query| query.filters);
                stack.extend(filters.into_iter().flatten().map(|filter| filter.value));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn deeply_nested_values_inspect_and_drop_without_stack_overflow() {
        // Construct deeply nested values (10,000 levels deep) which would
        // overflow the native thread stack if inspect() or drop were recursive.
        let mut deep_array = Value::Int(42);
        for _ in 0..10_000 {
            deep_array = Value::from(vec![deep_array]);
        }

        let brackets = |bracket: &str| bracket.repeat(10_000);
        assert_eq!(
            deep_array.inspect(),
            format!("{}42{}", brackets("["), brackets("]"))
        );
        drop_value_iteratively(deep_array);

        let mut deep_map = Value::Int(100);
        for i in 0..10_000 {
            let mut m = BTreeMap::new();
            m.insert(format!("k{i}"), deep_map);
            deep_map = Value::from(m);
        }

        assert!(deep_map
            .inspect()
            .ends_with(&format!("100{}", brackets("}"))));
        drop_value_iteratively(deep_map);

        let mut deep_in_query = Value::Int(1);
        for _ in 0..10_000 {
            deep_in_query = Value::from(vec![deep_in_query]);
        }
        let query_val = Value::QueryRef(Shared::from(QueryRef {
            source: QuerySource::Collection("users".parse().unwrap()),
            filters: vec![QueryFilter {
                field: "tags".parse().unwrap(),
                op: QueryOp::In,
                value: deep_in_query,
            }],
            order_by: vec![],
            offset: None,
            limit: None,
        }));
        assert_eq!(query_val.inspect(), "#<QueryRef>");
        drop_value_iteratively(query_val);
    }
}
