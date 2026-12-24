use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::rc::Rc;
use std::sync::Arc;

use super::{entity_bytes, prepare_query_filters, validate_write_op, Firestore, WriteOp};
use crate::domain::accounting::resized_total;
use crate::error::BackendByteLimitExceeded;
use crate::limits::SharedByteBudget;
use crate::value::{QueryRef, QuerySource, Timestamp, Value};

/// in-memory backend が `server_timestamp()` の request time を取得する時計。
///
/// 実運用では [`Timestamp::now`] を使い、テストでは commit ごとに異なる固定値を
/// 返すクロージャーを注入できる。
///
/// コミット処理はこのクロージャーを**高々 1 回**呼ぶ。request time は
/// `server_timestamp()` を含む sentinel を解決するときだけ必要になるため、
/// timestamp を含まない write や空の transaction commit では **0 回**である。
/// 呼び出し側が「1 commit = 1 回」のように回数で状態を返す closure を
/// 書かないこと: 同一 commit 内の複数 sentinel は 1 つの request time を
/// 共有し、commit ごとに値が同じでも次の commit でまた呼ばれる。
pub type RequestClock = Arc<dyn Fn() -> Result<Timestamp, Box<dyn Error>> + Send + Sync + 'static>;

struct RequestTime<'a> {
    clock: &'a RequestClock,
    value: Option<Timestamp>,
}

impl RequestTime<'_> {
    fn get(&mut self) -> Result<&Timestamp, Box<dyn Error>> {
        if self.value.is_none() {
            self.value = Some((self.clock)()?);
        }
        self.value
            .as_ref()
            .ok_or_else(|| "request time was not initialized".into())
    }
}

type DocMap = BTreeMap<String, Value>;
type DocStore = HashMap<String, Rc<DocMap>>;

pub struct InMemoryFirestore {
    docs: DocStore,
    in_tx: bool,
    request_clock: RequestClock,
    total_bytes: usize,
    max_total_bytes: Option<usize>,
    shared_budget: Option<SharedByteBudget>,
}

impl Default for InMemoryFirestore {
    fn default() -> Self {
        Self::with_clock(Timestamp::now)
    }
}

impl InMemoryFirestore {
    /// `server_timestamp()` を使う request time を注入して in-memory
    /// Firestore を作る。
    ///
    /// `clock` は 1 回の write / batch / transaction commit につき**高々 1 回**、
    /// そしてその commit が `server_timestamp()` を含むときだけ呼ばれる。
    /// timestamp を含まない write や空の commit では呼ばれないので、呼び出し
    /// 回数を前提にした状態を進めないこと(値は commit ごとに 1 つ共有される)。
    pub fn with_clock<F>(clock: F) -> Self
    where
        F: Fn() -> Result<Timestamp, Box<dyn Error>> + Send + Sync + 'static,
    {
        Self {
            docs: HashMap::new(),
            in_tx: false,
            request_clock: Arc::new(clock),
            total_bytes: 0,
            max_total_bytes: None,
            shared_budget: None,
        }
    }

    /// 常に同じ request time を返す、決定論的な clock を注入する。
    pub fn with_fixed_timestamp(seconds: i64) -> Self {
        Self::with_clock(move || Ok(Timestamp { seconds }))
    }
}

impl Firestore for InMemoryFirestore {
    fn set_max_total_bytes(&mut self, max_total_bytes: Option<usize>) {
        self.max_total_bytes = max_total_bytes;
    }

    fn set_shared_memory_budget(&mut self, budget: Option<SharedByteBudget>) {
        if let Some(current) = self.shared_budget.as_ref() {
            if budget.as_ref().is_some_and(|next| next.same(current)) {
                return;
            }
        }
        if let Some(previous) = self.shared_budget.take() {
            previous.release(self.total_bytes);
        }
        if let Some(next) = budget {
            next.attach_existing(self.total_bytes);
            self.shared_budget = Some(next);
        }
    }

    fn get(&self, path: &str) -> Result<Option<Value>, Box<dyn Error>> {
        Ok(self
            .docs
            .get(path)
            .map(|doc| Value::Map(doc.as_ref().clone())))
    }

    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        // Sample REQUEST_TIME lazily: ordinary writes must not depend on a
        // fallible clock callback, and all sentinels in one commit share it.
        let mut request_time = RequestTime {
            clock: &self.request_clock,
            value: None,
        };
        // Mutate `self.docs` in place and keep a per-path undo log of the
        // prior `Rc<DocMap>` entries so a failed batch rolls back without
        // ever cloning the whole store. Shared payloads stay shared until a
        // write `make_mut`s that entry, as before.
        apply_writes_in_place(
            &mut self.docs,
            writes,
            &mut request_time,
            &mut self.total_bytes,
            self.max_total_bytes,
            self.shared_budget.as_ref(),
        )
    }

    fn run_query(&self, query: &QueryRef) -> Result<super::QueryCandidates, Box<dyn Error>> {
        let prepared = validate_query(query)?;
        Ok(self
            .candidates(&query.source)
            .filter(|(path, doc)| {
                super::matches_filters(
                    path,
                    doc,
                    &query.filters,
                    &prepared.field_paths,
                    &prepared.normalized_values,
                )
            })
            .map(|(path, doc)| (path.clone(), doc.clone()))
            .collect())
    }

    fn run_query_page(&self, query: &QueryRef) -> Result<super::QueryCandidates, Box<dyn Error>> {
        // Validate filter values, filter paths and order_by paths before the
        // `limit(0)` short-circuit so every query method rejects the same
        // malformed queries (#559).
        let prepared = validate_query(query)?;
        // `limit(0)` is an empty page on both backends: it returns before any
        // candidate is scanned and is therefore exempt from the query-result
        // budget (spec §7 / §13).
        if query.limit == Some(0) {
            return Ok(vec![]);
        }
        let rows = super::page_borrowed_candidates(
            self.candidates(&query.source).filter(|(path, doc)| {
                super::matches_filters(
                    path,
                    doc,
                    &query.filters,
                    &prepared.field_paths,
                    &prepared.normalized_values,
                )
            }),
            query,
            &prepared.order_by,
        );
        Ok(rows
            .into_iter()
            .map(|(path, doc)| (path.clone(), doc.clone()))
            .collect())
    }

    fn count_query(&self, query: &QueryRef) -> Result<i64, Box<dyn Error>> {
        let prepared = validate_query(query)?;
        Ok(self
            .candidates(&query.source)
            .filter(|(path, doc)| {
                super::matches_filters(
                    path,
                    doc,
                    &query.filters,
                    &prepared.field_paths,
                    &prepared.normalized_values,
                ) && super::candidate_has_order_fields(doc, &prepared.order_by)
            })
            .count() as i64)
    }

    /// Count with the query-result budget applied to the scan. The count is
    /// computed from borrowed candidates, so the first match beyond
    /// `max_results` is neither cloned nor retained.
    ///
    /// The budget is consumed by every filter-matching candidate, before the
    /// implicit existence filter of `order_by`; the returned count is the
    /// subset that also has every `order_by` field, so unpaged
    /// `get().len() == count()` holds whenever both finish within budget
    /// (spec §7 / §13, option A of #560).
    fn count_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<i64, Box<dyn Error>> {
        let prepared = validate_query(query)?;
        count_candidates_bounded(
            self.candidates(&query.source).filter(|(path, doc)| {
                super::matches_filters(
                    path,
                    doc,
                    &query.filters,
                    &prepared.field_paths,
                    &prepared.normalized_values,
                )
            }),
            &prepared.order_by,
            max_results,
        )
    }

    /// The budget bounds the **matching candidates** the backend walks, not the
    /// page the script receives: `limit` / `offset` shape the page afterwards,
    /// so a `limit(3)` query over 20 matches still succeeds while the scan
    /// stays bounded.  One store pass collects borrowed matches (and rejects as
    /// soon as the budget is exceeded) so payloads are cloned only for the
    /// page that survives ordering and offset/limit.
    fn run_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<super::QueryCandidates, Box<dyn Error>> {
        let prepared = validate_query(query)?;
        // Same short-circuit as `run_query_page` (and the emulator): a zero
        // limit is an empty page, not a scan that happens to return nothing.
        if query.limit == Some(0) {
            return Ok(vec![]);
        }
        let mut matched = Vec::new();
        for (path, doc) in self.candidates(&query.source).filter(|(path, doc)| {
            super::matches_filters(
                path,
                doc,
                &query.filters,
                &prepared.field_paths,
                &prepared.normalized_values,
            )
        }) {
            matched.push((path, doc));
            if matched.len() > max_results {
                return Err(super::query_result_limit_error(max_results));
            }
        }
        Ok(
            super::page_borrowed_candidates(matched.into_iter(), query, &prepared.order_by)
                .into_iter()
                .map(|(path, doc)| (path.clone(), doc.clone()))
                .collect(),
        )
    }

    fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        if self.in_tx {
            return Err("already in transaction".into());
        }
        self.in_tx = true;
        Ok(())
    }

    fn transaction_get(&self, path: &str) -> Result<Option<Value>, Box<dyn Error>> {
        if !self.in_tx {
            return Err("not in transaction".into());
        }
        // The runtime stages writes inside a `transaction {}` block instead
        // of applying them, so the live store is the pre-transaction view
        // that `transaction_get` must return.
        Ok(self
            .docs
            .get(path)
            .map(|doc| Value::Map(doc.as_ref().clone())))
    }

    fn commit_transaction(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        // A failed commit must not consume the transaction: the runtime
        // needs to abort it and a direct caller may retry after correcting
        // the writes.
        if !self.in_tx {
            return Err("not in transaction".into());
        }
        if writes.is_empty() {
            self.in_tx = false;
            return Ok(());
        }
        // transaction も同じ commit request の clock を全 write で共有する。
        let mut request_time = RequestTime {
            clock: &self.request_clock,
            value: None,
        };
        apply_writes_in_place(
            &mut self.docs,
            writes,
            &mut request_time,
            &mut self.total_bytes,
            self.max_total_bytes,
            self.shared_budget.as_ref(),
        )?;
        self.in_tx = false;
        Ok(())
    }

    fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        self.in_tx = false;
        Ok(())
    }
}

impl InMemoryFirestore {
    /// ソースに属するドキュメント候補を列挙する。フィルタはバックエンド
    /// 共通の matcher、順序・offset/limit・`__name__` は runtime が適用する。
    fn candidates<'a>(
        &'a self,
        source: &'a QuerySource,
    ) -> impl Iterator<Item = (&'a String, &'a DocMap)> + 'a {
        self.docs
            .iter()
            .filter(move |(path, _)| match source {
                QuerySource::Collection(collection) => is_direct_child(collection, path),
                QuerySource::CollectionGroup(id) => path_in_group(id, path),
            })
            .map(|(path, doc)| (path, doc.as_ref()))
    }
}

/// Prepared predicates for one `QueryRef`: parsed filter paths, normalized
/// filter values, and parsed `order_by` clauses.  All three are produced by
/// the shared validator so every query method shares one up-front pass and
/// rejects the same malformed inputs even when it short-circuits (for
/// example `limit(0)`; #559).
struct PreparedQuery {
    field_paths: Vec<super::QueryFieldPath>,
    normalized_values: Vec<Option<Value>>,
    order_by: Vec<(super::QueryFieldPath, super::Direction)>,
}

/// Validate a query's filter values, filter paths, and `order_by` paths.
fn validate_query(query: &QueryRef) -> Result<PreparedQuery, Box<dyn Error>> {
    super::validate_query_filters(&query.filters)?;
    let (field_paths, normalized_values) = prepare_query_filters(&query.filters)?;
    let order_by = super::parse_order_by(query)?;
    Ok(PreparedQuery {
        field_paths,
        normalized_values,
        order_by,
    })
}

/// Count matching candidates while enforcing the query-result budget.
///
/// The scan stops at the first filter-matching candidate beyond `max_results`;
/// candidates are only borrowed, so a counting query never clones a payload
/// and never walks the rest of the store after the excess is proven.
///
/// The budget is consumed by every filter-matching candidate (before the
/// `order_by` existence filter), and the returned count is the subset that
/// also has every `order_by` field — so unpaged `get().len() == count()`
/// holds whenever both finish within budget (#560, option A).
fn count_candidates_bounded<'a>(
    candidates: impl Iterator<Item = (&'a String, &'a DocMap)>,
    order_by: &[(super::QueryFieldPath, super::Direction)],
    max_results: usize,
) -> Result<i64, Box<dyn Error>> {
    let mut scanned = 0usize;
    let mut counted = 0usize;
    for (_, doc) in candidates {
        scanned += 1;
        if scanned > max_results {
            return Err(super::query_result_limit_error(max_results));
        }
        if super::candidate_has_order_fields(doc, order_by) {
            counted += 1;
        }
    }
    i64::try_from(counted).map_err(|_| "query count overflow".into())
}

fn is_direct_child(collection: &str, doc_path: &str) -> bool {
    let prefix = format!("{collection}/");
    doc_path.starts_with(&prefix) && !doc_path[prefix.len()..].contains('/')
}

fn path_in_group(id: &str, doc_path: &str) -> bool {
    doc_path.rsplit('/').nth(1) == Some(id)
}

/// Apply a batch of writes to `docs` in place with a per-path undo log.
///
/// Snapshotting the whole `HashMap` before every write turned sequential
/// `set` loops into O(N^2) (#400); instead each write saves the previous
/// `Rc<DocMap>` entry for its path and, on the first failure, rollback
/// restores those entries in reverse order. Unrelated documents are never
/// touched, and failed batches leave the store unchanged.
///
/// `total_bytes` tracks the aggregate `entity_bytes` of every stored
/// document and is reconciled per write; growth past `max_total` or the
/// shared ledger is refused and rolled back so the store never exposes the
/// rejected state (#416).
fn apply_writes_in_place(
    docs: &mut DocStore,
    writes: Vec<WriteOp>,
    request_time: &mut RequestTime<'_>,
    total_bytes: &mut usize,
    max_total: Option<usize>,
    shared_budget: Option<&SharedByteBudget>,
) -> Result<(), Box<dyn Error>> {
    let mut undo: Vec<(String, Option<Rc<DocMap>>)> = Vec::with_capacity(writes.len());
    let original_total = *total_bytes;
    for op in writes {
        let path = write_op_path(&op).to_string();
        let prev = docs.get(&path).cloned();
        let prev_bytes = prev.as_deref().map(entity_bytes).unwrap_or(0);
        undo.push((path.clone(), prev));
        let applied = apply_write_to_docs(docs, op, request_time).and_then(|()| {
            let new_bytes = docs.get(&path).map(|d| entity_bytes(d)).unwrap_or(0);
            let new_total = resized_total(*total_bytes, prev_bytes, new_bytes, max_total)
                .map_err(BackendByteLimitExceeded::from)?;
            if let Some(budget) = shared_budget {
                budget.try_resize(prev_bytes, new_bytes)?;
            }
            Ok(new_total)
        });
        match applied {
            Ok(new_total) => *total_bytes = new_total,
            Err(error) => {
                rollback_writes(docs, undo);
                if let Some(budget) = shared_budget {
                    budget.restore_contribution(*total_bytes, original_total);
                }
                *total_bytes = original_total;
                return Err(error);
            }
        }
    }
    Ok(())
}

fn rollback_writes(docs: &mut DocStore, undo: Vec<(String, Option<Rc<DocMap>>)>) {
    for (path, prev) in undo.into_iter().rev() {
        match prev {
            Some(doc) => {
                docs.insert(path, doc);
            }
            None => {
                docs.remove(&path);
            }
        }
    }
}

fn write_op_path(op: &WriteOp) -> &str {
    match op {
        WriteOp::Set { path, .. } | WriteOp::Update { path, .. } | WriteOp::Delete { path } => path,
    }
}

fn apply_write_to_docs(
    docs: &mut DocStore,
    op: WriteOp,
    request_time: &mut RequestTime<'_>,
) -> Result<(), Box<dyn Error>> {
    validate_write_op(&op)?;
    match op {
        WriteOp::Set {
            path,
            mut data,
            merge,
        } => {
            if merge {
                // Firebase SDK 互換の merge: 入れ子の Map を葉のフィールドパスへ
                // 展開してから update と同じ経路に流す(#405)。
                let mut data = super::expand_merge_set_leaves(data)?;
                let current = Rc::make_mut(docs.entry(path).or_default());
                apply_update_map(current, &mut data, request_time)?;
                // merge 後の entity 全体を検査する。payload 単体が小さくても
                // 既存 document と合わせて 1 MiB を超える write は emulator の
                // server が拒否するため、in-memory も同じ境界で失敗させる。
                super::validate_firestore_entity_size(current)?;
                // payload の検証を迂回した既存 document が混ざっていても、
                // 確定した document の Map 深さを再検査する (defense in depth)。
                super::validate_firestore_document_depth(current)?;
            } else {
                resolve_sentinel_map(&mut data, None, request_time)?;
                docs.insert(path, Rc::new(data));
            }
            Ok(())
        }
        WriteOp::Update { path, mut data } => {
            let current = docs
                .get_mut(&path)
                .ok_or_else(|| format!("document not found: {path}"))?;
            apply_update_map(Rc::make_mut(current), &mut data, request_time)?;
            super::validate_firestore_entity_size(current)?;
            super::validate_firestore_document_depth(current)?;
            Ok(())
        }
        WriteOp::Delete { path } => {
            docs.remove(&path);
            Ok(())
        }
    }
}

fn apply_update_map(
    current: &mut DocMap,
    updates: &mut BTreeMap<String, Value>,
    request_time: &mut RequestTime<'_>,
) -> Result<(), Box<dyn Error>> {
    let super::WriteValues {
        plain,
        transforms,
        deletes,
    } = super::plan_update_writes(updates)?;

    // Firestore の挙動に合わせ、1) 削除 2) 通常フィールド更新 3) フィールド変換(increment等)
    // の順序で適用する。
    for k in &deletes {
        let segments: Vec<&str> = k.split('.').collect();
        super::remove_at_field_path(current, &segments)?;
    }
    for (k, v) in plain {
        let segments: Vec<&str> = k.split('.').collect();
        super::insert_at_field_path(current, &segments, v)?;
    }
    for (k, v) in transforms {
        let segments: Vec<&str> = k.split('.').collect();
        let base = lookup_field_path(Some(current), &segments);
        let resolved = match v {
            Value::ArrayUnion(values) => {
                let mut arr = match base {
                    Some(Value::Array(a)) => a.clone(),
                    _ => vec![],
                };
                for item in values {
                    if !arr.contains(&item) {
                        arr.push(item);
                    }
                }
                Value::Array(arr)
            }
            Value::ArrayRemove(values) => {
                let arr = match base {
                    Some(Value::Array(a)) => a.clone(),
                    _ => vec![],
                };
                Value::Array(arr.into_iter().filter(|v| !values.contains(v)).collect())
            }
            Value::ServerTimestamp => Value::Timestamp(request_time.get()?.clone()),
            Value::Increment(n) => match base {
                Some(Value::Int(cur)) => Value::Int(cur.checked_add(n).unwrap_or_else(|| {
                    if n.is_negative() {
                        i64::MIN
                    } else {
                        i64::MAX
                    }
                })),
                _ => Value::Int(n),
            },
            Value::DeleteField => unreachable!(),
            other => other,
        };
        super::insert_at_field_path(current, &segments, resolved)?;
    }
    Ok(())
}

fn resolve_sentinel_map(
    map: &mut DocMap,
    current: Option<&DocMap>,
    request_time: &mut RequestTime<'_>,
) -> Result<(), Box<dyn Error>> {
    for (k, v) in map.clone() {
        super::reject_nested_sentinels(&v, false)?;
        let segments: Vec<&str> = k.split('.').collect();
        let base = || lookup_field_path(current, &segments);
        let resolved = match v {
            Value::ArrayUnion(values) => {
                let mut arr = match base() {
                    Some(Value::Array(a)) => a.clone(),
                    _ => vec![],
                };
                for item in values {
                    if !arr.contains(&item) {
                        arr.push(item);
                    }
                }
                Value::Array(arr)
            }
            Value::ArrayRemove(values) => {
                let arr = match base() {
                    Some(Value::Array(a)) => a.clone(),
                    _ => vec![],
                };
                Value::Array(arr.into_iter().filter(|v| !values.contains(v)).collect())
            }
            Value::ServerTimestamp => Value::Timestamp(request_time.get()?.clone()),
            Value::Increment(n) => match base() {
                Some(Value::Int(cur)) => Value::Int(cur.checked_add(n).unwrap_or_else(|| {
                    if n.is_negative() {
                        i64::MIN
                    } else {
                        i64::MAX
                    }
                })),
                _ => Value::Int(n),
            },
            // 置換 set(merge なし)でフィールド削除は意味を持たない。
            // Firestore と同様にエラーにし、emulator と挙動を揃える。
            Value::DeleteField => {
                return Err("delete_field() cannot be used with set() without merge".into());
            }
            other => other,
        };
        map.insert(k, resolved);
    }
    Ok(())
}

/// フィールドパスでネストした値を参照する(中間が Map でなければ見つからない)。
fn lookup_field_path<'a>(map: Option<&'a DocMap>, segments: &[&str]) -> Option<&'a Value> {
    let mut cur = map?;
    for (i, seg) in segments.iter().enumerate() {
        let v = cur.get(*seg)?;
        if i == segments.len() - 1 {
            return Some(v);
        }
        match v {
            Value::Map(m) => cur = m,
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{Direction, QueryFilter, QueryOp};

    fn seed_ordered_users() -> InMemoryFirestore {
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![
            WriteOp::Set {
                path: "users/c".into(),
                data: BTreeMap::from([
                    ("age".into(), Value::Int(30)),
                    ("ord".into(), Value::Int(3)),
                    ("payload".into(), Value::Str("c".repeat(64))),
                ]),
                merge: false,
            },
            WriteOp::Set {
                path: "users/a".into(),
                data: BTreeMap::from([
                    ("age".into(), Value::Int(20)),
                    ("ord".into(), Value::Int(1)),
                    ("payload".into(), Value::Str("a".repeat(64))),
                ]),
                merge: false,
            },
            WriteOp::Set {
                path: "users/b".into(),
                data: BTreeMap::from([
                    ("age".into(), Value::Int(25)),
                    ("ord".into(), Value::Int(2)),
                    ("payload".into(), Value::Str("b".repeat(64))),
                ]),
                merge: false,
            },
            WriteOp::Set {
                path: "users/skip".into(),
                data: BTreeMap::from([
                    ("age".into(), Value::Int(10)),
                    ("ord".into(), Value::Int(0)),
                    ("payload".into(), Value::Str("s".repeat(64))),
                ]),
                merge: false,
            },
        ])
        .unwrap();
        fs
    }

    fn adult_query() -> QueryRef {
        QueryRef {
            source: QuerySource::Collection("users".to_string()),
            filters: vec![QueryFilter {
                field: "age".to_string(),
                op: QueryOp::Ge,
                value: Value::Int(20),
            }],
            order_by: vec![("ord".to_string(), Direction::Asc)],
            offset: Some(1),
            limit: Some(1),
        }
    }

    fn set_doc(path: &str, n: i64) -> WriteOp {
        WriteOp::Set {
            path: path.into(),
            data: BTreeMap::from([("n".into(), Value::Int(n))]),
            merge: false,
        }
    }

    fn get_n(fs: &InMemoryFirestore, path: &str) -> Option<i64> {
        match fs.get(path).unwrap() {
            Some(Value::Map(m)) => match m.get("n") {
                Some(Value::Int(n)) => Some(*n),
                _ => None,
            },
            _ => None,
        }
    }

    #[test]
    fn failed_commit_rolls_back_writes_applied_earlier_in_the_batch() {
        // In-place commit with an undo log must restore every path a
        // successful earlier write in the same batch touched (#400).
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![set_doc("users/existing", 1)]).unwrap();
        fs.begin_transaction().unwrap();

        let err = fs
            .commit_transaction(vec![
                WriteOp::Set {
                    path: "users/existing".into(),
                    data: BTreeMap::from([("n".into(), Value::Int(99))]),
                    merge: false,
                },
                WriteOp::Set {
                    path: "users/new".into(),
                    data: BTreeMap::from([("n".into(), Value::Int(100))]),
                    merge: false,
                },
                WriteOp::Update {
                    path: "users/missing".into(),
                    data: BTreeMap::from([("n".into(), Value::Int(2))]),
                },
            ])
            .unwrap_err();
        assert!(err.to_string().contains("document not found"));
        assert_eq!(get_n(&fs, "users/existing"), Some(1));
        assert!(fs.get("users/new").unwrap().is_none());

        fs.abort_transaction().unwrap();
    }

    #[test]
    fn failed_commit_keeps_transaction_until_abort() {
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![set_doc("users/existing", 1)]).unwrap();
        fs.begin_transaction().unwrap();

        let err = fs
            .commit_transaction(vec![WriteOp::Update {
                path: "users/missing".into(),
                data: BTreeMap::from([("n".into(), Value::Int(2))]),
            }])
            .unwrap_err();
        assert!(err.to_string().contains("document not found"));
        // The failed commit did not consume the snapshot, so cleanup can
        // still be performed and a new transaction can be started afterward.
        assert!(fs.transaction_get("users/existing").unwrap().is_some());

        fs.abort_transaction().unwrap();
        fs.begin_transaction().unwrap();
        fs.abort_transaction().unwrap();
    }

    #[test]
    fn empty_commit_preserves_interleaved_ordinary_writes() {
        let mut fs = InMemoryFirestore::default();
        fs.begin_transaction().unwrap();
        fs.apply(vec![set_doc("users/alice", 1)]).unwrap();
        assert_eq!(get_n(&fs, "users/alice"), Some(1));

        fs.commit_transaction(vec![]).unwrap();
        assert_eq!(get_n(&fs, "users/alice"), Some(1));
    }

    #[test]
    fn non_empty_commit_preserves_interleaved_ordinary_writes() {
        let mut fs = InMemoryFirestore::default();
        fs.begin_transaction().unwrap();
        fs.apply(vec![set_doc("users/alice", 1)]).unwrap();

        fs.commit_transaction(vec![set_doc("users/bob", 2)])
            .unwrap();
        assert_eq!(get_n(&fs, "users/alice"), Some(1));
        assert_eq!(get_n(&fs, "users/bob"), Some(2));
    }

    #[test]
    fn abort_preserves_interleaved_ordinary_writes() {
        let mut fs = InMemoryFirestore::default();
        fs.begin_transaction().unwrap();
        fs.apply(vec![set_doc("users/alice", 1)]).unwrap();

        fs.abort_transaction().unwrap();
        assert_eq!(get_n(&fs, "users/alice"), Some(1));
    }

    #[test]
    fn filtered_query_count_order_and_page_content_agree() {
        let fs = seed_ordered_users();
        let query = adult_query();

        assert_eq!(fs.count_query(&query).unwrap(), 3);

        let unshaped = fs.run_query(&query).unwrap();
        assert_eq!(unshaped.len(), 3);
        let mut paths: Vec<_> = unshaped.iter().map(|(path, _)| path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["users/a", "users/b", "users/c"]);

        // order by ord asc, offset 1, limit 1 → middle adult (users/b).
        let page = fs.run_query_page(&query).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].0, "users/b");
        assert_eq!(page[0].1.get("ord"), Some(&Value::Int(2)));
        assert_eq!(page[0].1.get("payload"), Some(&Value::Str("b".repeat(64))));

        let bounded = fs.run_query_bounded(&query, 3).unwrap();
        assert_eq!(bounded, page);

        let err = fs.run_query_bounded(&query, 2).unwrap_err();
        assert!(
            err.to_string()
                .contains("query result limit exceeded (max 2)"),
            "{err}"
        );
    }

    #[test]
    fn bounded_count_stops_at_the_first_match_over_budget() {
        let fs = seed_ordered_users();
        let query = adult_query();

        // Three documents match `age >= 20`; the budget is inclusive, so the
        // count itself stays unchanged within budget and fails just above it.
        assert_eq!(fs.count_query_bounded(&query, 3).unwrap(), 3);
        let err = fs.count_query_bounded(&query, 2).unwrap_err();
        assert!(
            err.to_string()
                .contains("query result limit exceeded (max 2)"),
            "{err}"
        );
    }

    #[test]
    fn bounded_count_polls_candidates_only_until_the_budget_is_exceeded() {
        // The 100 documents prove the scan stops after `max + 1` candidates:
        // 3 polls, not 100. This is the in-memory half of the count-fallback
        // parity requirement; the emulator cannot be polled this way from a
        // unit test, so its integration test checks the same stop through an
        // undecodable document placed after the first over-budget match.
        let mut fs = InMemoryFirestore::default();
        let writes: Vec<_> = (0..100i64)
            .map(|i| set_doc(&format!("users/{i:03}"), i))
            .collect();
        fs.apply(writes).unwrap();

        let mut polls = 0usize;
        let source = QuerySource::Collection("users".to_string());
        let candidates = fs.candidates(&source).inspect(|_| polls += 1);
        let err = count_candidates_bounded(candidates, &[], 2).unwrap_err();
        assert!(
            err.to_string()
                .contains("query result limit exceeded (max 2)"),
            "{err}"
        );
        assert_eq!(
            polls, 3,
            "bounded count must stop after max + 1 candidates, not scan all 100"
        );
    }

    #[test]
    fn failed_batch_apply_leaves_prior_docs_unchanged() {
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![WriteOp::Set {
            path: "users/a".into(),
            data: BTreeMap::from([("n".into(), Value::Int(1))]),
            merge: false,
        }])
        .unwrap();

        let err = fs
            .apply(vec![
                WriteOp::Update {
                    path: "users/a".into(),
                    data: BTreeMap::from([("n".into(), Value::Int(99))]),
                },
                WriteOp::Update {
                    path: "users/missing".into(),
                    data: BTreeMap::from([("n".into(), Value::Int(2))]),
                },
            ])
            .unwrap_err();
        assert!(err.to_string().contains("document not found"));
        assert_eq!(
            fs.get("users/a").unwrap(),
            Some(Value::Map(BTreeMap::from([("n".into(), Value::Int(1))])))
        );
    }

    #[test]
    fn apply_keeps_shared_payload_for_untouched_docs() {
        let mut fs = InMemoryFirestore::default();
        let payload = "x".repeat(8 * 1024);
        fs.apply(vec![
            WriteOp::Set {
                path: "users/a".into(),
                data: BTreeMap::from([("payload".into(), Value::Str(payload.clone()))]),
                merge: false,
            },
            WriteOp::Set {
                path: "users/b".into(),
                data: BTreeMap::from([("payload".into(), Value::Str(payload))]),
                merge: false,
            },
        ])
        .unwrap();

        let untouched = Rc::as_ptr(fs.docs.get("users/a").unwrap());
        let updated_before = Rc::as_ptr(fs.docs.get("users/b").unwrap());
        fs.apply(vec![WriteOp::Update {
            path: "users/b".into(),
            data: BTreeMap::from([("n".into(), Value::Int(1))]),
        }])
        .unwrap();
        assert_eq!(
            Rc::as_ptr(fs.docs.get("users/a").unwrap()),
            untouched,
            "untouched document payload must stay shared across apply"
        );
        assert_ne!(
            Rc::as_ptr(fs.docs.get("users/b").unwrap()),
            updated_before,
            "updated document must take a private payload"
        );
    }

    #[test]
    fn sequential_apply_does_not_clone_unrelated_entries() {
        // #400: one write must no longer trigger an O(store size) clone of
        // every entry. Seed an unrelated document and verify its `Rc` is
        // still shared with an outside clone after many sequential writes
        // to disjoint paths (pre-fix, each `apply` cloned the whole map and
        // bumped every `Rc`'s strong_count mid-call, but we also cannot
        // observe that; the surviving invariant is that the stored `Rc`
        // never gets replaced by a new allocation, so `Rc::as_ptr` stays
        // stable).
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![WriteOp::Set {
            path: "witness/a".into(),
            data: BTreeMap::from([("n".into(), Value::Int(0))]),
            merge: false,
        }])
        .unwrap();
        let witness_ptr = Rc::as_ptr(fs.docs.get("witness/a").unwrap());
        let witness_handle = Rc::clone(fs.docs.get("witness/a").unwrap());

        for i in 0..2_000 {
            fs.apply(vec![WriteOp::Set {
                path: format!("items/{i}"),
                data: BTreeMap::from([("n".into(), Value::Int(i))]),
                merge: false,
            }])
            .unwrap();
        }

        assert_eq!(
            Rc::as_ptr(fs.docs.get("witness/a").unwrap()),
            witness_ptr,
            "unrelated document must not be rewritten during disjoint writes"
        );
        // The strong count counts the stored `Rc` plus the outside handle.
        // A full-store clone would have transiently bumped it on every
        // apply (indirectly by reallocating entries); the in-place path
        // never clones the witness entry, so there are exactly two owners.
        assert_eq!(
            Rc::strong_count(&witness_handle),
            2,
            "unrelated document must not be cloned by sequential writes"
        );
    }

    #[test]
    fn apply_shares_one_request_time_across_sentinels() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let clock_calls = Arc::clone(&calls);
        let mut fs = InMemoryFirestore::with_clock(move || {
            clock_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Timestamp { seconds: 42 })
        });

        fs.apply(vec![
            WriteOp::Set {
                path: "users/a".into(),
                data: BTreeMap::from([("t".into(), Value::ServerTimestamp)]),
                merge: false,
            },
            WriteOp::Set {
                path: "users/b".into(),
                data: BTreeMap::from([("t".into(), Value::ServerTimestamp)]),
                merge: false,
            },
        ])
        .unwrap();

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let expected = Value::Timestamp(Timestamp { seconds: 42 });
        assert_eq!(
            fs.get("users/a").unwrap(),
            Some(Value::Map(BTreeMap::from([("t".into(), expected.clone())])))
        );
        assert_eq!(
            fs.get("users/b").unwrap(),
            Some(Value::Map(BTreeMap::from([("t".into(), expected)])))
        );
    }

    fn nested_map(levels: usize) -> Value {
        let mut value = Value::Int(1);
        for _ in 0..levels {
            value = Value::Map(BTreeMap::from([("a".to_string(), value)]));
        }
        value
    }

    #[test]
    fn update_rechecks_the_merged_document_depth() {
        use crate::firestore::limits::MAX_MAP_NESTING_LEVELS;

        let mut fs = InMemoryFirestore::default();
        // payload 検証を迂回して store に入った深すぎる document を模す。
        // (通常の write では payload 検証が先に拒否する。)
        fs.docs.insert(
            "users/deep".to_string(),
            Rc::new(BTreeMap::from([(
                "p".to_string(),
                nested_map(MAX_MAP_NESTING_LEVELS + 1),
            )])),
        );
        let err = fs
            .apply(vec![WriteOp::Update {
                path: "users/deep".to_string(),
                data: BTreeMap::from([("x".to_string(), Value::Int(1))]),
            }])
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Property p contains an invalid nested entity."
        );
        // 失敗した write は document を変更しない。
        let Value::Map(fields) = fs.get("users/deep").unwrap().unwrap() else {
            panic!("document must be a map");
        };
        assert!(!fields.contains_key("x"), "{fields:?}");

        // 上限ちょうどの document は更新できる。
        fs.docs.insert(
            "users/ok".to_string(),
            Rc::new(BTreeMap::from([(
                "p".to_string(),
                nested_map(MAX_MAP_NESTING_LEVELS),
            )])),
        );
        fs.apply(vec![WriteOp::Update {
            path: "users/ok".to_string(),
            data: BTreeMap::from([("x".to_string(), Value::Int(1))]),
        }])
        .unwrap();
    }

    fn bad_filter_path_query() -> QueryRef {
        QueryRef {
            source: QuerySource::Collection("c".into()),
            filters: vec![QueryFilter {
                field: "bad`path".into(),
                op: QueryOp::Eq,
                value: Value::Int(1),
            }],
            order_by: vec![],
            offset: None,
            limit: Some(0),
        }
    }

    fn bad_order_by_path_query() -> QueryRef {
        QueryRef {
            source: QuerySource::Collection("c".into()),
            filters: vec![],
            order_by: vec![("bad`path".into(), Direction::Asc)],
            offset: None,
            limit: Some(0),
        }
    }

    #[test]
    fn limit_zero_validates_filter_paths_on_every_query_method() {
        // #559: `limit(0)` short-circuits scanning, but the backend must still
        // reject a malformed filter field path like `run_query` /
        // `count_query` already did.  Parity with the emulator (checked in
        // tests/firestore_emulator.rs) keeps the contract identical.
        let fs = InMemoryFirestore::default();
        let q = bad_filter_path_query();
        assert!(fs
            .run_query(&q)
            .unwrap_err()
            .to_string()
            .contains("invalid field path"));
        assert!(fs
            .run_query_page(&q)
            .unwrap_err()
            .to_string()
            .contains("invalid field path"));
        assert!(fs
            .run_query_bounded(&q, 10)
            .unwrap_err()
            .to_string()
            .contains("invalid field path"));
        assert!(fs
            .count_query(&q)
            .unwrap_err()
            .to_string()
            .contains("invalid field path"));
        assert!(fs
            .count_query_bounded(&q, 10)
            .unwrap_err()
            .to_string()
            .contains("invalid field path"));
    }

    #[test]
    fn limit_zero_validates_order_by_paths_on_every_query_method() {
        // #559: an `order_by` path with the same malformed shape must also be
        // rejected before `limit(0)` short-circuits.  The in-memory and
        // emulator backends used to let these through; now they both run the
        // path parse up front.
        let fs = InMemoryFirestore::default();
        let q = bad_order_by_path_query();
        assert!(fs
            .run_query(&q)
            .unwrap_err()
            .to_string()
            .contains("invalid field path"));
        assert!(fs
            .run_query_page(&q)
            .unwrap_err()
            .to_string()
            .contains("invalid field path"));
        assert!(fs
            .run_query_bounded(&q, 10)
            .unwrap_err()
            .to_string()
            .contains("invalid field path"));
        assert!(fs
            .count_query(&q)
            .unwrap_err()
            .to_string()
            .contains("invalid field path"));
        assert!(fs
            .count_query_bounded(&q, 10)
            .unwrap_err()
            .to_string()
            .contains("invalid field path"));
    }

    #[test]
    fn limit_zero_with_valid_query_still_returns_empty_within_zero_budget() {
        // #559 regression: with legal paths, `limit(0)` on `run_query_page` /
        // `run_query_bounded` must keep returning an empty page without
        // scanning candidates, even when `max_query_results = 0`.
        let fs = seed_ordered_users();
        let mut q = adult_query();
        q.limit = Some(0);
        assert!(fs.run_query_page(&q).unwrap().is_empty());
        assert!(fs.run_query_bounded(&q, 0).unwrap().is_empty());
    }

    fn seed_order_missing_field() -> (InMemoryFirestore, QueryRef) {
        // Five documents all lack the `x` field, so the `order_by("x")`
        // implicit existence filter drops every row.  The reproducer in #560
        // relies on exactly this shape.
        let mut fs = InMemoryFirestore::default();
        fs.apply((0..5i64).map(|i| set_doc(&format!("c/{i}"), i)).collect())
            .unwrap();
        let q = QueryRef {
            source: QuerySource::Collection("c".into()),
            filters: vec![],
            order_by: vec![("x".into(), Direction::Asc)],
            offset: None,
            limit: None,
        };
        (fs, q)
    }

    #[test]
    fn bounded_count_and_bounded_get_agree_on_the_order_by_existence_filter() {
        // #560 option A: `max_query_results` counts every filter-matching
        // candidate before the `order_by` existence filter.  `count()` and
        // `get()` therefore pass or fail together at the same budget, and
        // both return 0 / `[]` once the budget is large enough to cover the
        // filter matches.
        let (fs, q) = seed_order_missing_field();
        for budget in [0_usize, 4] {
            let get_err = fs.run_query_bounded(&q, budget).unwrap_err();
            assert!(
                get_err
                    .to_string()
                    .contains(&format!("query result limit exceeded (max {budget})")),
                "get budget={budget}: {get_err}",
            );
            let count_err = fs.count_query_bounded(&q, budget).unwrap_err();
            assert!(
                count_err
                    .to_string()
                    .contains(&format!("query result limit exceeded (max {budget})")),
                "count budget={budget}: {count_err}",
            );
        }
        for budget in [5_usize, 6] {
            let rows = fs.run_query_bounded(&q, budget).unwrap();
            assert!(rows.is_empty(), "get budget={budget}: {rows:?}");
            let count = fs.count_query_bounded(&q, budget).unwrap();
            assert_eq!(count, 0, "count budget={budget}");
        }
    }

    #[test]
    fn bounded_count_counts_order_by_matches_but_bills_every_filter_match() {
        // Mixed shape: three of six documents carry the `ord` field.  The
        // count must return 3 (the order-filter matches) while the budget
        // must still be charged for all six filter matches.
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![
            set_doc("c/a", 1),
            set_doc("c/b", 2),
            set_doc("c/c", 3),
            WriteOp::Set {
                path: "c/d".into(),
                data: BTreeMap::from([("n".into(), Value::Int(4)), ("ord".into(), Value::Int(0))]),
                merge: false,
            },
            WriteOp::Set {
                path: "c/e".into(),
                data: BTreeMap::from([("n".into(), Value::Int(5)), ("ord".into(), Value::Int(1))]),
                merge: false,
            },
            WriteOp::Set {
                path: "c/f".into(),
                data: BTreeMap::from([("n".into(), Value::Int(6)), ("ord".into(), Value::Int(2))]),
                merge: false,
            },
        ])
        .unwrap();
        let q = QueryRef {
            source: QuerySource::Collection("c".into()),
            filters: vec![],
            order_by: vec![("ord".into(), Direction::Asc)],
            offset: None,
            limit: None,
        };

        // Budget 5 (N-1 filter matches) must still reject, even though only
        // three documents carry the order field.
        let err = fs.count_query_bounded(&q, 5).unwrap_err();
        assert!(
            err.to_string()
                .contains("query result limit exceeded (max 5)"),
            "{err}"
        );

        assert_eq!(fs.count_query_bounded(&q, 6).unwrap(), 3);
        assert_eq!(fs.count_query(&q).unwrap(), 3);
    }
}
