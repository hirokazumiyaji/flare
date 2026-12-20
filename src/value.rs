use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ast::Stmt;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Str(String),
    /// UTF-8 ではないデータも失わず保持するバイナリ値。
    /// `bytes([0, 255])` で生成し、Storage の内容として往返する。
    Bytes(Vec<u8>),
    Bool(bool),
    Nil,
    Array(Vec<Value>),
    Map(BTreeMap<String, Value>),
    Timestamp(Timestamp),
    ServerTimestamp,
    ArrayUnion(Vec<Value>),
    ArrayRemove(Vec<Value>),
    DeleteField,
    Increment(i64),
    /// emulator が読んだ flare 外の型(double / geo_point)の表示専用値。
    /// スクリプトからは生成できず、書き戻しもできない。
    Opaque(String),
    /// A local Firebase Auth session.  This is intentionally a distinct value
    /// from a Map so token fields cannot be accidentally interpolated by the
    /// ordinary `inspect`/`to_s` paths.
    AuthSession(crate::auth::AuthSession),
    /// A token projected out of an AuthSession for script field access.  The
    /// raw token is never represented as a script Value.
    RedactedToken(&'static str),
    Module(BuiltinModule),
    DocRef(DocRef),
    CollectionRef(CollectionRef),
    CollectionGroupRef(CollectionGroupRef),
    QueryRef(QueryRef),
    Func(UserFunc),
}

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
    pub path: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CollectionRef {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CollectionGroupRef {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryRef {
    pub source: QuerySource,
    pub filters: Vec<QueryFilter>,
    pub order_by: Vec<(String, Direction)>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum QuerySource {
    Collection(String),
    CollectionGroup(String),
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
    pub field: String,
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

/// Reject a value that nests deeper than `max_depth` allows.
///
/// The limit is inclusive: a value at exactly `max_depth` is valid, which is
/// why the caller checks the depth of a child *when the child exists* rather
/// than predicting it from the parent.
fn check_value_depth_budget(depth: usize, max_depth: Option<usize>) -> Result<(), Box<dyn Error>> {
    match max_depth {
        Some(max) if depth > max => Err(crate::error::BudgetError::new(format!(
            "value nesting limit exceeded (max {max})"
        ))
        .into()),
        _ => Ok(()),
    }
}

/// Count one node against the node budget.
///
/// Counting happens on the way *in*: the traversal pushes children onto its
/// stack as it goes, so a backend-supplied value that is far wider than the
/// budget must not be able to allocate traversal memory proportional to the
/// whole value before the limit fires.
fn check_value_node_budget(
    nodes: &mut usize,
    max_nodes: Option<usize>,
) -> Result<(), Box<dyn Error>> {
    *nodes = nodes.saturating_add(1);
    match max_nodes {
        Some(max) if *nodes > max => Err(crate::error::BudgetError::new(format!(
            "value node limit exceeded (max {max})"
        ))
        .into()),
        _ => Ok(()),
    }
}

/// Content bytes contributed by one node.
///
/// A `Map` contributes the lengths of its keys here; its values are counted
/// when they are visited. Containers contribute no bytes of their own, so
/// this budget measures attacker-amplifiable payload rather than allocator
/// bookkeeping. It is separate from [`value_bytes`] so the hot leaf path can
/// avoid allocating a traversal stack.
fn value_self_bytes(value: &Value) -> usize {
    match value {
        Value::Str(s) => s.len(),
        Value::Bytes(b) => b.len(),
        Value::Map(map) => map.keys().map(String::len).sum(),
        _ => 0,
    }
}

/// Total content bytes of a value tree.
///
/// Counts the byte length of every `Str` and `Bytes` value plus every `Map`
/// key, at any nesting level. Container overhead (`Vec` / `BTreeMap`
/// bookkeeping and enum tags), `Int`s, `Bool`s, timestamps, document
/// references, and function bodies count zero. The walk is iterative and uses
/// only a small heap stack, so it is safe for values produced by a backend.
pub fn value_bytes(value: &Value) -> usize {
    if !value.is_composite() {
        return value_self_bytes(value);
    }
    let mut total = 0usize;
    let mut stack = vec![value];
    while let Some(value) = stack.pop() {
        total = total.saturating_add(value_self_bytes(value));
        // `children` is the single source of truth for the container
        // variants; `Map` keys were already counted above.
        if let Some(children) = value.children() {
            stack.extend(children);
        }
    }
    total
}

/// Total number of nodes in a value tree.
///
/// Counts the same nodes as the `max_value_nodes` budget: the root counts as
/// one and every child reached through [`Value::children`] adds one. Scalars
/// and other leaves are a single node. The walk is iterative and only keeps
/// composite values on its heap stack, so it is safe for wide arrays and
/// deeply nested values produced by a backend.
pub fn value_nodes(value: &Value) -> usize {
    let mut total = 0usize;
    let mut stack = vec![value];
    while let Some(value) = stack.pop() {
        total = total.saturating_add(1);
        // `children` is the single source of truth for the container
        // variants. Leaves need not be pushed: they contribute one node each
        // and have no children of their own.
        if let Some(children) = value.children() {
            for child in children {
                if child.is_composite() {
                    stack.push(child);
                } else {
                    total = total.saturating_add(1);
                }
            }
        }
    }
    total
}

/// Count `added` content bytes against the aggregate value-byte budget.
///
/// The budget is inclusive: a value at exactly `max_value_bytes` is valid.
fn check_value_byte_budget(
    bytes: &mut usize,
    added: usize,
    max_value_bytes: Option<usize>,
) -> Result<(), Box<dyn Error>> {
    let Some(max) = max_value_bytes else {
        return Ok(());
    };
    *bytes = bytes.saturating_add(added);
    if *bytes > max {
        return Err(crate::error::BudgetError::new(format!(
            "value byte limit exceeded (max {max})"
        ))
        .into());
    }
    Ok(())
}

/// Validate both nesting and total node count of a runtime value in a single
/// pass and return the observed maximum depth.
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

fn check_value_size_leaf(
    val: &Value,
    max_string_bytes: Option<usize>,
    max_bytes_size: Option<usize>,
) -> Result<(), Box<dyn Error>> {
    match val {
        Value::Str(s) => {
            if let Some(max) = max_string_bytes {
                if s.len() > max {
                    return Err(crate::error::BudgetError::new(format!(
                        "string size limit exceeded (max {max})"
                    ))
                    .into());
                }
            }
        }
        Value::Bytes(b) => {
            if let Some(max) = max_bytes_size {
                if b.len() > max {
                    return Err(crate::error::BudgetError::new(format!(
                        "bytes size limit exceeded (max {max})"
                    ))
                    .into());
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Validate a leaf value: it counts as the one root node and may carry a
/// size-limited `Str`/`Bytes` payload that must also fit the aggregate
/// byte budget.
pub(crate) fn check_leaf_value_limits(
    value: &Value,
    max_nodes: Option<usize>,
    max_string_bytes: Option<usize>,
    max_bytes_size: Option<usize>,
    max_value_bytes: Option<usize>,
) -> Result<(), Box<dyn Error>> {
    let mut nodes = 0usize;
    check_value_node_budget(&mut nodes, max_nodes)?;
    check_value_size_leaf(value, max_string_bytes, max_bytes_size)?;
    let mut bytes = 0usize;
    check_value_byte_budget(&mut bytes, value_self_bytes(value), max_value_bytes)
}

/// Validate nesting, total node count, and individual string/bytes sizes of a runtime
/// value in a single bounded pass.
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

/// Validate nesting, total node count, individual `Str`/`Bytes` sizes, and the
/// aggregate content-byte budget of a runtime value in a single bounded pass.
///
/// `max_value_bytes` counts the same bytes as [`value_bytes`]: every `Str` and
/// `Bytes` payload plus every `Map` key. Bytes are accumulated as nodes are
/// visited, so a value far over the budget is rejected before the walk
/// completes. The budget is inclusive: exactly `max_value_bytes` is valid.
pub fn validate_value_limits_with_bytes(
    value: &Value,
    max_depth: Option<usize>,
    max_nodes: Option<usize>,
    max_string_bytes: Option<usize>,
    max_bytes_size: Option<usize>,
    max_value_bytes: Option<usize>,
) -> Result<usize, Box<dyn Error>> {
    if !value.is_composite() {
        check_leaf_value_limits(
            value,
            max_nodes,
            max_string_bytes,
            max_bytes_size,
            max_value_bytes,
        )?;
        return Ok(0);
    }

    let mut stack = vec![(value, 0usize)];
    let mut nodes = 0usize;
    let mut observed_depth = 0usize;
    let mut bytes = 0usize;
    check_value_node_budget(&mut nodes, max_nodes)?;
    check_value_size_leaf(value, max_string_bytes, max_bytes_size)?;

    while let Some((value, depth)) = stack.pop() {
        check_value_depth_budget(depth, max_depth)?;
        observed_depth = observed_depth.max(depth);
        // Charge the node's own payload as it is visited. `Str`/`Bytes` count
        // their content and a `Map` counts its keys; children (including map
        // values) are charged when they are popped.
        check_value_byte_budget(&mut bytes, value_self_bytes(value), max_value_bytes)?;
        // Function bodies are ASTs and are checked by the parser. Other
        // scalar/reference values are leaves from the data-value point of
        // view, so they add no children to walk.
        let Some(children) = value.children() else {
            continue;
        };
        let child_depth = depth.saturating_add(1);
        for item in children {
            // Bound each real child as it is enqueued: an empty container at
            // the limit is valid, so the depth check must not run for children
            // that do not exist.
            check_value_depth_budget(child_depth, max_depth)?;
            check_value_node_budget(&mut nodes, max_nodes)?;
            check_value_size_leaf(item, max_string_bytes, max_bytes_size)?;
            stack.push((item, child_depth));
        }
    }
    Ok(observed_depth)
}

impl Timestamp {
    pub fn now() -> Result<Self, Box<dyn Error>> {
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        Ok(Self { seconds })
    }

    /// Unix 秒を RFC3339 (UTC, `+00:00`) に整形する。範囲外はエラー。
    pub fn to_rfc3339(&self) -> Result<String, Box<dyn Error>> {
        use chrono::{Datelike, TimeZone};
        chrono::Utc
            .timestamp_opt(self.seconds, 0)
            .single()
            .and_then(|dt| (0..=9999).contains(&dt.year()).then(|| dt.to_rfc3339()))
            .ok_or_else(|| "timestamp out of range".into())
    }
}

/// Iterator over the direct children of a composite [`Value`].
///
/// A concrete enum keeps the hot budget walks allocation-free.
pub(crate) enum ValueChildren<'a> {
    Array(std::slice::Iter<'a, Value>),
    Map(std::collections::btree_map::Values<'a, String, Value>),
}

impl<'a> Iterator for ValueChildren<'a> {
    type Item = &'a Value;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Array(iter) => iter.next(),
            Self::Map(iter) => iter.next(),
        }
    }
}

impl Value {
    pub fn truthy(&self) -> bool {
        !matches!(self, Value::Bool(false) | Value::Nil)
    }

    /// Direct children of a composite value, or `None` for a leaf.
    ///
    /// This is the single source of truth for the container variants: the
    /// budget validator and every budget walk descend through this iterator,
    /// so a new container variant only has to be added here.
    pub(crate) fn children(&self) -> Option<ValueChildren<'_>> {
        match self {
            Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
                Some(ValueChildren::Array(items.iter()))
            }
            Value::Map(map) => Some(ValueChildren::Map(map.values())),
            _ => None,
        }
    }

    /// Whether this value is a container whose children count against the
    /// value budgets.
    pub fn is_composite(&self) -> bool {
        self.children().is_some()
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

/// Default nesting depth ceiling for [`Value::inspect`].
///
/// Compound values deeper than this limit are truncated with `[...]` or `{...}`
/// to prevent unbounded memory growth and stack exhaustion during formatting.
pub const DEFAULT_MAX_INSPECT_DEPTH: usize = 64;

enum InspectAction<'a> {
    Value(&'a Value, usize),
    OwnedValue(Box<Value>, usize),
    Str(&'static str),
    String(String),
    EscapedStr(&'a str),
    OwnedEscapedStr(String),
}

fn format_leaf_value(val: &Value, out: &mut String, max_bytes: usize) -> Result<bool, usize> {
    use std::fmt::Write;
    match val {
        Value::Int(i) => {
            let _ = write!(out, "{i}");
            check_inspect_budget(out, max_bytes)?;
            Ok(true)
        }
        Value::Str(s) => {
            write_inspect_str(out, s, max_bytes)?;
            Ok(true)
        }
        Value::Bool(b) => {
            push_str_checked(out, if *b { "true" } else { "false" }, max_bytes)?;
            Ok(true)
        }
        Value::Nil => {
            push_str_checked(out, "nil", max_bytes)?;
            Ok(true)
        }
        Value::Timestamp(ts) => {
            let _ = write!(out, "Timestamp({})", ts.seconds);
            check_inspect_budget(out, max_bytes)?;
            Ok(true)
        }
        Value::Bytes(b) => {
            write_inspect_bytes(out, b, max_bytes)?;
            Ok(true)
        }
        Value::ServerTimestamp => {
            push_str_checked(out, "ServerTimestamp", max_bytes)?;
            Ok(true)
        }
        Value::DeleteField => {
            push_str_checked(out, "DeleteField", max_bytes)?;
            Ok(true)
        }
        Value::Increment(n) => {
            let _ = write!(out, "Increment({n})");
            check_inspect_budget(out, max_bytes)?;
            Ok(true)
        }
        Value::Opaque(s) => {
            push_str_checked(out, s, max_bytes)?;
            Ok(true)
        }
        Value::RedactedToken(name) => {
            let _ = write!(out, "<redacted:{name}>");
            check_inspect_budget(out, max_bytes)?;
            Ok(true)
        }
        Value::Module(module) => {
            push_str_checked(out, module.name(), max_bytes)?;
            Ok(true)
        }
        Value::DocRef(d) => {
            push_str_checked(out, "#<DocRef path=", max_bytes)?;
            write_inspect_str(out, &d.path, max_bytes)?;
            push_str_checked(out, ">", max_bytes)?;
            Ok(true)
        }
        Value::CollectionRef(c) => {
            push_str_checked(out, "#<CollectionRef path=", max_bytes)?;
            write_inspect_str(out, &c.path, max_bytes)?;
            push_str_checked(out, ">", max_bytes)?;
            Ok(true)
        }
        Value::CollectionGroupRef(cg) => {
            push_str_checked(out, "#<CollectionGroupRef id=", max_bytes)?;
            write_inspect_str(out, &cg.id, max_bytes)?;
            push_str_checked(out, ">", max_bytes)?;
            Ok(true)
        }
        Value::QueryRef(_) => {
            push_str_checked(out, "#<QueryRef>", max_bytes)?;
            Ok(true)
        }
        Value::Func(_) => {
            push_str_checked(out, "<func>", max_bytes)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[inline]
fn check_inspect_budget(out: &str, max_bytes: usize) -> Result<(), usize> {
    if out.len() > max_bytes {
        Err(max_bytes)
    } else {
        Ok(())
    }
}

#[inline]
fn push_str_checked(out: &mut String, piece: &str, max_bytes: usize) -> Result<(), usize> {
    out.push_str(piece);
    check_inspect_budget(out, max_bytes)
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

    /// Ruby の `inspect` 風の開発者向け表現。`fl` の最終結果・複合値の
    /// `to_s` に使う。Str はダブルクォート付き、それ以外は素直な文字列表現。
    ///
    /// 再帰呼び出しではなく明示的なヒープスタックで走査するため、
    /// ネイティブスタックを消費せず、実行時設定された深いネスト値も切り捨てずに
    /// 安全にフォーマットできます。深さ制限を設けて省略表示したい場合は
    /// [`Value::inspect_with_depth`] を使用してください。
    pub fn inspect(&self) -> String {
        self.inspect_with_depth(usize::MAX)
    }

    /// `inspect` with a configurable nesting depth limit.
    ///
    /// Compound values (Array, Map, ArrayUnion, ArrayRemove) that reach `max_depth`
    /// truncate their contents to `[...]` or `{...}`. The traversal is iterative
    /// on the heap to prevent stack overflow even on deeply nested values.
    pub fn inspect_with_depth(&self, max_depth: usize) -> String {
        self.inspect_bounded(max_depth, usize::MAX)
            .expect("inspect with usize::MAX budget cannot overflow")
    }

    /// `inspect` that stops as soon as the output exceeds `max_bytes`.
    ///
    /// Callers in the CLI/REPL result display and in `to_s` / `inspect` /
    /// `"#{}"` / `raise` / `Array#join` use this to turn a
    /// `string size limit exceeded` into a budget error before the full
    /// inflated representation is materialized.
    pub fn inspect_bounded(&self, max_depth: usize, max_bytes: usize) -> Result<String, usize> {
        let mut out = String::new();
        let mut stack = vec![InspectAction::Value(self, 0)];
        inspect_loop(&mut out, &mut stack, max_depth, max_bytes)?;
        Ok(out)
    }
}

fn inspect_loop(
    out: &mut String,
    stack: &mut Vec<InspectAction<'_>>,
    max_depth: usize,
    max_bytes: usize,
) -> Result<(), usize> {
    while let Some(action) = stack.pop() {
        match action {
            InspectAction::Str(s) => push_str_checked(out, s, max_bytes)?,
            InspectAction::String(s) => push_str_checked(out, &s, max_bytes)?,
            InspectAction::EscapedStr(s) => write_inspect_str(out, s, max_bytes)?,
            InspectAction::OwnedEscapedStr(s) => write_inspect_str(out, &s, max_bytes)?,
            InspectAction::Value(val, depth) => {
                if format_leaf_value(val, out, max_bytes)? {
                    continue;
                }
                match val {
                    Value::Array(items) => {
                        if items.is_empty() {
                            push_str_checked(out, "[]", max_bytes)?;
                        } else if depth >= max_depth {
                            push_str_checked(out, "[...]", max_bytes)?;
                        } else {
                            push_str_checked(out, "[", max_bytes)?;
                            stack.push(InspectAction::Str("]"));
                            for (i, item) in items.iter().enumerate().rev() {
                                if i + 1 < items.len() {
                                    stack.push(InspectAction::Str(", "));
                                }
                                stack.push(InspectAction::Value(item, depth + 1));
                            }
                        }
                    }
                    Value::Map(m) => {
                        if m.is_empty() {
                            push_str_checked(out, "{}", max_bytes)?;
                        } else if depth >= max_depth {
                            push_str_checked(out, "{...}", max_bytes)?;
                        } else {
                            push_str_checked(out, "{", max_bytes)?;
                            stack.push(InspectAction::Str("}"));
                            for (i, (k, v)) in m.iter().enumerate().rev() {
                                if i + 1 < m.len() {
                                    stack.push(InspectAction::Str(", "));
                                }
                                stack.push(InspectAction::Value(v, depth + 1));
                                stack.push(InspectAction::Str(" => "));
                                stack.push(InspectAction::EscapedStr(k));
                            }
                        }
                    }
                    Value::ArrayUnion(items) => {
                        if items.is_empty() {
                            push_str_checked(out, "ArrayUnion([])", max_bytes)?;
                        } else if depth >= max_depth {
                            push_str_checked(out, "ArrayUnion([...])", max_bytes)?;
                        } else {
                            push_str_checked(out, "ArrayUnion([", max_bytes)?;
                            stack.push(InspectAction::Str("])"));
                            for (i, item) in items.iter().enumerate().rev() {
                                if i + 1 < items.len() {
                                    stack.push(InspectAction::Str(", "));
                                }
                                stack.push(InspectAction::Value(item, depth + 1));
                            }
                        }
                    }
                    Value::ArrayRemove(items) => {
                        if items.is_empty() {
                            push_str_checked(out, "ArrayRemove([])", max_bytes)?;
                        } else if depth >= max_depth {
                            push_str_checked(out, "ArrayRemove([...])", max_bytes)?;
                        } else {
                            push_str_checked(out, "ArrayRemove([", max_bytes)?;
                            stack.push(InspectAction::Str("])"));
                            for (i, item) in items.iter().enumerate().rev() {
                                if i + 1 < items.len() {
                                    stack.push(InspectAction::Str(", "));
                                }
                                stack.push(InspectAction::Value(item, depth + 1));
                            }
                        }
                    }
                    Value::AuthSession(session) => {
                        push_str_checked(out, "AuthSession(user=", max_bytes)?;
                        stack.push(InspectAction::String(format!(
                            ", id_token=<redacted>, refresh_token=<redacted>, expires_at={})",
                            session.expires_at
                        )));
                        stack.push(InspectAction::OwnedValue(
                            Box::new(session.user.to_value()),
                            depth + 1,
                        ));
                    }
                    _ => unreachable!(),
                }
            }
            InspectAction::OwnedValue(val, depth) => {
                if format_leaf_value(&val, out, max_bytes)? {
                    continue;
                }
                match *val {
                    Value::Array(items) => {
                        if items.is_empty() {
                            push_str_checked(out, "[]", max_bytes)?;
                        } else if depth >= max_depth {
                            push_str_checked(out, "[...]", max_bytes)?;
                        } else {
                            push_str_checked(out, "[", max_bytes)?;
                            stack.push(InspectAction::Str("]"));
                            let len = items.len();
                            for (i, item) in items.into_iter().enumerate().rev() {
                                if i + 1 < len {
                                    stack.push(InspectAction::Str(", "));
                                }
                                stack.push(InspectAction::OwnedValue(Box::new(item), depth + 1));
                            }
                        }
                    }
                    Value::Map(m) => {
                        if m.is_empty() {
                            push_str_checked(out, "{}", max_bytes)?;
                        } else if depth >= max_depth {
                            push_str_checked(out, "{...}", max_bytes)?;
                        } else {
                            push_str_checked(out, "{", max_bytes)?;
                            stack.push(InspectAction::Str("}"));
                            let len = m.len();
                            for (i, (k, v)) in m.into_iter().enumerate().rev() {
                                if i + 1 < len {
                                    stack.push(InspectAction::Str(", "));
                                }
                                stack.push(InspectAction::OwnedValue(Box::new(v), depth + 1));
                                stack.push(InspectAction::Str(" => "));
                                stack.push(InspectAction::OwnedEscapedStr(k));
                            }
                        }
                    }
                    Value::ArrayUnion(items) => {
                        if items.is_empty() {
                            push_str_checked(out, "ArrayUnion([])", max_bytes)?;
                        } else if depth >= max_depth {
                            push_str_checked(out, "ArrayUnion([...])", max_bytes)?;
                        } else {
                            push_str_checked(out, "ArrayUnion([", max_bytes)?;
                            stack.push(InspectAction::Str("])"));
                            let len = items.len();
                            for (i, item) in items.into_iter().enumerate().rev() {
                                if i + 1 < len {
                                    stack.push(InspectAction::Str(", "));
                                }
                                stack.push(InspectAction::OwnedValue(Box::new(item), depth + 1));
                            }
                        }
                    }
                    Value::ArrayRemove(items) => {
                        if items.is_empty() {
                            push_str_checked(out, "ArrayRemove([])", max_bytes)?;
                        } else if depth >= max_depth {
                            push_str_checked(out, "ArrayRemove([...])", max_bytes)?;
                        } else {
                            push_str_checked(out, "ArrayRemove([", max_bytes)?;
                            stack.push(InspectAction::Str("])"));
                            let len = items.len();
                            for (i, item) in items.into_iter().enumerate().rev() {
                                if i + 1 < len {
                                    stack.push(InspectAction::Str(", "));
                                }
                                stack.push(InspectAction::OwnedValue(Box::new(item), depth + 1));
                            }
                        }
                    }
                    Value::AuthSession(session) => {
                        push_str_checked(out, "AuthSession(user=", max_bytes)?;
                        stack.push(InspectAction::String(format!(
                            ", id_token=<redacted>, refresh_token=<redacted>, expires_at={})",
                            session.expires_at
                        )));
                        stack.push(InspectAction::OwnedValue(
                            Box::new(session.user.to_value()),
                            depth + 1,
                        ));
                    }
                    _ => unreachable!(),
                }
            }
        }
    }
    Ok(())
}

/// Drop a `Value` iteratively using an explicit heap stack, avoiding native stack
/// overflow when dropping deeply nested structures.
pub fn drop_value_iteratively(value: Value) {
    let mut stack = vec![value];
    while let Some(val) = stack.pop() {
        match val {
            Value::Array(mut items) => {
                while let Some(child) = items.pop() {
                    stack.push(child);
                }
            }
            Value::Map(mut m) => {
                while let Some((_, child)) = m.pop_first() {
                    stack.push(child);
                }
            }
            Value::ArrayUnion(mut items) | Value::ArrayRemove(mut items) => {
                while let Some(child) = items.pop() {
                    stack.push(child);
                }
            }
            Value::QueryRef(mut q) => {
                for filter in std::mem::take(&mut q.filters) {
                    stack.push(filter.value);
                }
            }
            _ => {}
        }
    }
}

const BYTES_INSPECT_LIMIT: usize = 32;

fn write_inspect_bytes(out: &mut String, bytes: &[u8], max_bytes: usize) -> Result<(), usize> {
    use std::fmt::Write;
    let shown = bytes.len().min(BYTES_INSPECT_LIMIT);
    out.push_str("Bytes(");
    check_inspect_budget(out, max_bytes)?;
    for byte in &bytes[..shown] {
        let _ = write!(out, "{byte:02x}");
        check_inspect_budget(out, max_bytes)?;
    }
    let omitted = bytes.len() - shown;
    if omitted > 0 {
        let _ = write!(out, ", {omitted} more bytes");
        check_inspect_budget(out, max_bytes)?;
    }
    out.push(')');
    check_inspect_budget(out, max_bytes)
}

fn write_inspect_str(out: &mut String, s: &str, max_bytes: usize) -> Result<(), usize> {
    use std::fmt::Write;
    out.push('"');
    check_inspect_budget(out, max_bytes)?;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '#' if chars.peek() == Some(&'{') => out.push_str("\\#"),
            other if other.is_control() => {
                let _ = write!(out, "\\u{{{:04x}}}", other as u32);
            }
            other => out.push(other),
        }
        check_inspect_budget(out, max_bytes)?;
    }
    out.push('"');
    check_inspect_budget(out, max_bytes)
}

impl fmt::Display for Value {
    /// Ruby の `to_s` 風: Str は素で出し、それ以外は `inspect` と同じ。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Str(s) => write!(f, "{s}"),
            other => write!(f, "{}", other.inspect()),
        }
    }
}

impl Value {
    /// `Display`-style conversion that stops once the output exceeds
    /// `max_bytes`. Used by `to_s` / `"#{}"` / `raise` / `Array#join` so an
    /// oversized value never allocates its full inflated representation.
    pub fn display_bounded(&self, max_bytes: usize) -> Result<String, usize> {
        match self {
            Value::Str(s) if s.len() > max_bytes => Err(max_bytes),
            Value::Str(s) => Ok(s.clone()),
            other => other.inspect_bounded(usize::MAX, max_bytes),
        }
    }

    /// Append `display_bounded` output to `out`, propagating the budget.
    pub fn write_display_bounded(&self, out: &mut String, max_bytes: usize) -> Result<(), usize> {
        match self {
            Value::Str(s) => {
                if out.len().saturating_add(s.len()) > max_bytes {
                    return Err(max_bytes);
                }
                out.push_str(s);
                Ok(())
            }
            other => {
                let remaining = max_bytes.saturating_sub(out.len());
                let s = other
                    .inspect_bounded(usize::MAX, remaining)
                    .map_err(|_| max_bytes)?;
                if out.len().saturating_add(s.len()) > max_bytes {
                    return Err(max_bytes);
                }
                out.push_str(&s);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn inspect_truncates_at_max_depth() {
        let nested_array =
            Value::Array(vec![Value::Array(vec![Value::Array(vec![Value::Int(1)])])]);
        assert_eq!(nested_array.inspect_with_depth(2), "[[[...]]]");
        assert_eq!(nested_array.inspect_with_depth(1), "[[...]]");
        assert_eq!(nested_array.inspect_with_depth(0), "[...]");
        assert_eq!(nested_array.inspect_with_depth(3), "[[[1]]]");

        let mut inner_map = BTreeMap::new();
        inner_map.insert("b".to_string(), Value::Int(2));
        let mut outer_map = BTreeMap::new();
        outer_map.insert("a".to_string(), Value::Map(inner_map));
        let map_val = Value::Map(outer_map);
        assert_eq!(map_val.inspect_with_depth(1), "{\"a\" => {...}}");
        assert_eq!(map_val.inspect_with_depth(2), "{\"a\" => {\"b\" => 2}}");

        let union_val = Value::ArrayUnion(vec![Value::Array(vec![Value::Int(1)])]);
        assert_eq!(union_val.inspect_with_depth(1), "ArrayUnion([[...]])");

        let remove_val = Value::ArrayRemove(vec![Value::Array(vec![Value::Int(1)])]);
        assert_eq!(remove_val.inspect_with_depth(1), "ArrayRemove([[...]])");
    }

    #[test]
    fn inspect_empty_containers_are_not_truncated() {
        let empty_arr = Value::Array(vec![Value::Array(vec![])]);
        assert_eq!(empty_arr.inspect_with_depth(1), "[[]]");

        let mut outer_map = BTreeMap::new();
        outer_map.insert("a".to_string(), Value::Map(BTreeMap::new()));
        let empty_map = Value::Map(outer_map);
        assert_eq!(empty_map.inspect_with_depth(1), "{\"a\" => {}}");
    }

    #[test]
    fn inspect_does_not_truncate_accepted_values_beyond_default_depth() {
        // A value 70 levels deep (allowed when runtime limit is configured higher or unlimited)
        // should not be truncated by inspect(), keeping full-output behavior.
        let mut val = Value::Int(1);
        for _ in 0..70 {
            val = Value::Array(vec![val]);
        }
        let inspected = val.inspect();
        assert!(!inspected.contains("[...]"));
        assert!(inspected.contains("1"));
        assert_eq!(inspected.len(), 141); // 70 * '[' + '1' + 70 * ']'

        // But inspect_with_depth can still truncate when explicitly requested.
        let truncated = val.inspect_with_depth(DEFAULT_MAX_INSPECT_DEPTH);
        assert!(truncated.contains("[...]"));
    }

    #[test]
    fn deeply_nested_values_inspect_and_drop_without_stack_overflow() {
        // Construct deeply nested values (10,000 levels deep) which would
        // overflow the native thread stack if inspect() or drop were recursive.
        let mut deep_array = Value::Int(42);
        for _ in 0..10_000 {
            deep_array = Value::Array(vec![deep_array]);
        }

        let inspected = deep_array.inspect();
        assert!(inspected.starts_with("[[[[[[["));
        assert!(inspected.ends_with("]]]]]]]"));
        assert!(inspected.contains("42"));
        assert!(!inspected.contains("[...]"));

        let truncated = deep_array.inspect_with_depth(DEFAULT_MAX_INSPECT_DEPTH);
        assert!(truncated.contains("[...]"));

        drop_value_iteratively(deep_array);

        let mut deep_map = Value::Int(100);
        for i in 0..10_000 {
            let mut m = BTreeMap::new();
            m.insert(format!("k{i}"), deep_map);
            deep_map = Value::Map(m);
        }

        let map_inspected = deep_map.inspect();
        assert!(map_inspected.contains("100"));
        assert!(!map_inspected.contains("{...}"));

        let truncated_map = deep_map.inspect_with_depth(DEFAULT_MAX_INSPECT_DEPTH);
        assert!(truncated_map.contains("{...}"));

        drop_value_iteratively(deep_map);

        let mut deep_in_query = Value::Int(1);
        for _ in 0..10_000 {
            deep_in_query = Value::Array(vec![deep_in_query]);
        }
        let query_val = Value::QueryRef(QueryRef {
            source: QuerySource::Collection("users".into()),
            filters: vec![QueryFilter {
                field: "tags".into(),
                op: QueryOp::In,
                value: deep_in_query,
            }],
            order_by: vec![],
            offset: None,
            limit: None,
        });
        assert_eq!(query_val.inspect(), "#<QueryRef>");
        drop_value_iteratively(query_val);
    }
}
