use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::rc::Rc;
use std::sync::Arc;

use super::plan::WritePlan;
use super::{Firestore, PreparedQuery, QueryCandidates, WriteOp};
use crate::domain::memory::{document_bytes, MemoryShare, SharedByteBudget};
use crate::domain::paths::DocumentPath;
use crate::value::{QueryRef, Timestamp, Value};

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
type DocStore = HashMap<DocumentPath, Rc<DocMap>>;
/// Documents as they were before a write, `None` where there was none.
type Replaced = Vec<(DocumentPath, Option<Rc<DocMap>>)>;

pub struct InMemoryFirestore {
    docs: DocStore,
    /// The documents that were replaced since the open transaction began, as
    /// it still has to see them.
    transaction: Option<HashMap<DocumentPath, Option<Rc<DocMap>>>>,
    request_clock: RequestClock,
    /// The aggregate `document_bytes` of `docs`.
    memory: MemoryShare,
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
            transaction: None,
            request_clock: Arc::new(clock),
            memory: MemoryShare::default(),
        }
    }

    /// 常に同じ request time を返す、決定論的な clock を注入する。
    pub fn with_fixed_timestamp(seconds: i64) -> Self {
        Self::with_clock(move || Ok(Timestamp { seconds }))
    }
}

impl Firestore for InMemoryFirestore {
    fn set_shared_memory_budget(&mut self, budget: SharedByteBudget) {
        self.memory.move_to(budget);
    }

    fn get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
        Ok(self
            .docs
            .get(path)
            .map(|doc| Value::from(doc.as_ref().clone())))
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
        let replaced =
            apply_writes_in_place(&mut self.docs, writes, &mut request_time, &mut self.memory)?;
        if let Some(snapshot) = &mut self.transaction {
            for (path, document) in replaced {
                snapshot.entry(path).or_insert(document);
            }
        }
        Ok(())
    }

    fn run_query(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        let prepared = PreparedQuery::new(query)?;
        let matches = self.matches(&prepared);
        Ok(matches
            .map(|(path, doc)| (path.clone(), doc.clone()))
            .collect())
    }

    /// Only the documents of the page are copied.
    fn run_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<QueryCandidates, Box<dyn Error>> {
        let prepared = PreparedQuery::new(query)?;
        if query.limit == Some(0) {
            return Ok(Vec::new());
        }
        let page = prepared.page(self.matches(&prepared), max_results)?;
        Ok(page
            .into_iter()
            .map(|(path, doc)| (path.clone(), doc.clone()))
            .collect())
    }

    fn count_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<i64, Box<dyn Error>> {
        let prepared = PreparedQuery::new(query)?;
        let matches = self.matches(&prepared);
        prepared.count(matches.map(|(_, doc)| doc), max_results)
    }

    fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        if self.transaction.is_some() {
            return Err("already in transaction".into());
        }
        self.transaction = Some(HashMap::new());
        Ok(())
    }

    fn transaction_get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
        let Some(replaced) = &self.transaction else {
            return Err("not in transaction".into());
        };
        let document = match replaced.get(path) {
            Some(before) => before.as_ref(),
            None => self.docs.get(path),
        };
        Ok(document.map(|doc| Value::from(doc.as_ref().clone())))
    }

    fn commit_transaction(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        // A failed commit must not consume the transaction: the runtime
        // needs to abort it and a direct caller may retry after correcting
        // the writes.
        if self.transaction.is_none() {
            return Err("not in transaction".into());
        }
        if writes.is_empty() {
            self.transaction = None;
            return Ok(());
        }
        // transaction も同じ commit request の clock を全 write で共有する。
        let mut request_time = RequestTime {
            clock: &self.request_clock,
            value: None,
        };
        apply_writes_in_place(&mut self.docs, writes, &mut request_time, &mut self.memory)?;
        self.transaction = None;
        Ok(())
    }

    fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        self.transaction = None;
        Ok(())
    }
}

impl InMemoryFirestore {
    fn matches<'a>(
        &'a self,
        query: &'a PreparedQuery,
    ) -> impl Iterator<Item = (&'a DocumentPath, &'a DocMap)> {
        self.docs
            .iter()
            .map(|(path, doc)| (path, doc.as_ref()))
            .filter(|(path, doc)| query.covers(path) && query.matches(path, doc))
    }
}

/// Apply a batch of writes to `docs` in place with a per-path undo log.
///
/// Snapshotting the whole `HashMap` before every write turned sequential
/// `set` loops into O(N^2) (#400); instead each write saves the previous
/// `Rc<DocMap>` entry for its path and, on the first failure, rollback
/// restores those entries in reverse order. Unrelated documents are never
/// touched, and failed batches leave the store unchanged. The log is returned.
///
/// `memory` follows every write, and a write it refuses is rolled back like
/// any other failure, so the store never exposes the rejected state (#416).
fn apply_writes_in_place(
    docs: &mut DocStore,
    writes: Vec<WriteOp>,
    request_time: &mut RequestTime<'_>,
    memory: &mut MemoryShare,
) -> Result<Replaced, Box<dyn Error>> {
    let plans: Vec<_> = writes
        .into_iter()
        .map(WritePlan::new)
        .collect::<Result<_, _>>()?;
    let mut undo = Vec::with_capacity(plans.len());
    let held_before = memory.held();
    let applied = plans.into_iter().try_for_each(|plan| {
        let bytes = |doc: Option<&DocMap>| doc.map_or(0, |doc| document_bytes(&plan.path, doc));
        let prev = docs.get(&plan.path).map(Rc::as_ref);
        let next = plan.apply(prev, &mut || request_time.get().cloned())?;
        memory.resize(bytes(prev), bytes(next.as_ref()))?;
        let prev = match next {
            Some(doc) => docs.insert(plan.path.clone(), Rc::new(doc)),
            None => docs.remove(&plan.path),
        };
        undo.push((plan.path, prev));
        Ok(())
    });
    if let Err(error) = applied {
        rollback_writes(docs, undo);
        memory.hold_unchecked(held_before);
        return Err(error);
    }
    Ok(undo)
}

fn rollback_writes(docs: &mut DocStore, undo: Replaced) {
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

#[cfg(test)]
mod properties;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{Direction, QueryFilter, QueryOp, QuerySource};

    fn doc(path: &str) -> DocumentPath {
        path.parse().unwrap()
    }

    fn seed_ordered_users() -> InMemoryFirestore {
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![
            WriteOp::Set {
                path: doc("users/c"),
                data: BTreeMap::from([
                    ("age".into(), Value::Int(30)),
                    ("ord".into(), Value::Int(3)),
                    ("payload".into(), Value::from("c".repeat(64))),
                ]),
                merge: false,
            },
            WriteOp::Set {
                path: doc("users/a"),
                data: BTreeMap::from([
                    ("age".into(), Value::Int(20)),
                    ("ord".into(), Value::Int(1)),
                    ("payload".into(), Value::from("a".repeat(64))),
                ]),
                merge: false,
            },
            WriteOp::Set {
                path: doc("users/b"),
                data: BTreeMap::from([
                    ("age".into(), Value::Int(25)),
                    ("ord".into(), Value::Int(2)),
                    ("payload".into(), Value::from("b".repeat(64))),
                ]),
                merge: false,
            },
            WriteOp::Set {
                path: doc("users/skip"),
                data: BTreeMap::from([
                    ("age".into(), Value::Int(10)),
                    ("ord".into(), Value::Int(0)),
                    ("payload".into(), Value::from("s".repeat(64))),
                ]),
                merge: false,
            },
        ])
        .unwrap();
        fs
    }

    fn adult_query() -> QueryRef {
        QueryRef {
            source: QuerySource::Collection("users".parse().unwrap()),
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
            path: doc(path),
            data: BTreeMap::from([("n".into(), Value::Int(n))]),
            merge: false,
        }
    }

    fn get_n(fs: &InMemoryFirestore, path: &str) -> Option<i64> {
        match fs.get(&doc(path)).unwrap() {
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
                    path: doc("users/existing"),
                    data: BTreeMap::from([("n".into(), Value::Int(99))]),
                    merge: false,
                },
                WriteOp::Set {
                    path: doc("users/new"),
                    data: BTreeMap::from([("n".into(), Value::Int(100))]),
                    merge: false,
                },
                WriteOp::Update {
                    path: doc("users/missing"),
                    data: BTreeMap::from([("n".into(), Value::Int(2))]),
                },
            ])
            .unwrap_err();
        assert!(err.to_string().contains("document not found"));
        assert_eq!(get_n(&fs, "users/existing"), Some(1));
        assert!(fs.get(&doc("users/new")).unwrap().is_none());

        fs.abort_transaction().unwrap();
    }

    #[test]
    fn a_transaction_reads_the_documents_from_its_beginning() {
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![set_doc("c/kept", 1), set_doc("c/changed", 1)])
            .unwrap();
        fs.begin_transaction().unwrap();
        fs.apply(vec![set_doc("c/changed", 2), set_doc("c/new", 2)])
            .unwrap();
        fs.apply(vec![set_doc("c/changed", 3)]).unwrap();

        let before = |n| Some(Value::from(BTreeMap::from([("n".into(), Value::Int(n))])));
        for (path, expected) in [
            ("c/kept", before(1)),
            ("c/changed", before(1)),
            ("c/new", None),
        ] {
            assert_eq!(fs.transaction_get(&doc(path)).unwrap(), expected, "{path}");
        }

        fs.commit_transaction(Vec::new()).unwrap();
        fs.begin_transaction().unwrap();
        assert_eq!(fs.transaction_get(&doc("c/changed")).unwrap(), before(3));
    }

    #[test]
    fn failed_commit_keeps_transaction_until_abort() {
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![set_doc("users/existing", 1)]).unwrap();
        fs.begin_transaction().unwrap();

        let err = fs
            .commit_transaction(vec![WriteOp::Update {
                path: doc("users/missing"),
                data: BTreeMap::from([("n".into(), Value::Int(2))]),
            }])
            .unwrap_err();
        assert!(err.to_string().contains("document not found"));
        // The failed commit did not consume the snapshot, so cleanup can
        // still be performed and a new transaction can be started afterward.
        assert!(fs
            .transaction_get(&doc("users/existing"))
            .unwrap()
            .is_some());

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
        assert_eq!(page[0].0, doc("users/b"));
        assert_eq!(page[0].1.get("ord"), Some(&Value::Int(2)));
        assert_eq!(page[0].1.get("payload"), Some(&Value::from("b".repeat(64))));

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
        let query = QueryRef {
            source: QuerySource::Collection("users".parse().unwrap()),
            filters: vec![],
            order_by: vec![],
            offset: None,
            limit: None,
        };
        let prepared = PreparedQuery::new(&query).unwrap();
        let matches = fs.matches(&prepared).inspect(|_| polls += 1);
        let err = prepared.count(matches.map(|(_, doc)| doc), 2).unwrap_err();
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
            path: doc("users/a"),
            data: BTreeMap::from([("n".into(), Value::Int(1))]),
            merge: false,
        }])
        .unwrap();

        let err = fs
            .apply(vec![
                WriteOp::Update {
                    path: doc("users/a"),
                    data: BTreeMap::from([("n".into(), Value::Int(99))]),
                },
                WriteOp::Update {
                    path: doc("users/missing"),
                    data: BTreeMap::from([("n".into(), Value::Int(2))]),
                },
            ])
            .unwrap_err();
        assert!(err.to_string().contains("document not found"));
        assert_eq!(
            fs.get(&doc("users/a")).unwrap(),
            Some(Value::from(BTreeMap::from([("n".into(), Value::Int(1))])))
        );
    }

    #[test]
    fn apply_keeps_shared_payload_for_untouched_docs() {
        let mut fs = InMemoryFirestore::default();
        let payload = "x".repeat(8 * 1024);
        fs.apply(vec![
            WriteOp::Set {
                path: doc("users/a"),
                data: BTreeMap::from([("payload".into(), Value::from(payload.clone()))]),
                merge: false,
            },
            WriteOp::Set {
                path: doc("users/b"),
                data: BTreeMap::from([("payload".into(), Value::from(payload))]),
                merge: false,
            },
        ])
        .unwrap();

        let untouched = Rc::as_ptr(fs.docs.get(&doc("users/a")).unwrap());
        let updated_before = Rc::as_ptr(fs.docs.get(&doc("users/b")).unwrap());
        fs.apply(vec![WriteOp::Update {
            path: doc("users/b"),
            data: BTreeMap::from([("n".into(), Value::Int(1))]),
        }])
        .unwrap();
        assert_eq!(
            Rc::as_ptr(fs.docs.get(&doc("users/a")).unwrap()),
            untouched,
            "untouched document payload must stay shared across apply"
        );
        assert_ne!(
            Rc::as_ptr(fs.docs.get(&doc("users/b")).unwrap()),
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
            path: doc("witness/a"),
            data: BTreeMap::from([("n".into(), Value::Int(0))]),
            merge: false,
        }])
        .unwrap();
        let witness_ptr = Rc::as_ptr(fs.docs.get(&doc("witness/a")).unwrap());
        let witness_handle = Rc::clone(fs.docs.get(&doc("witness/a")).unwrap());

        for i in 0..2_000 {
            fs.apply(vec![WriteOp::Set {
                path: doc(&format!("items/{i}")),
                data: BTreeMap::from([("n".into(), Value::Int(i))]),
                merge: false,
            }])
            .unwrap();
        }

        assert_eq!(
            Rc::as_ptr(fs.docs.get(&doc("witness/a")).unwrap()),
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
                path: doc("users/a"),
                data: BTreeMap::from([("t".into(), Value::ServerTimestamp)]),
                merge: false,
            },
            WriteOp::Set {
                path: doc("users/b"),
                data: BTreeMap::from([("t".into(), Value::ServerTimestamp)]),
                merge: false,
            },
        ])
        .unwrap();

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let expected = Value::Timestamp(Timestamp { seconds: 42 });
        assert_eq!(
            fs.get(&doc("users/a")).unwrap(),
            Some(Value::from(BTreeMap::from([(
                "t".into(),
                expected.clone()
            )])))
        );
        assert_eq!(
            fs.get(&doc("users/b")).unwrap(),
            Some(Value::from(BTreeMap::from([("t".into(), expected)])))
        );
    }

    fn nested_map(levels: usize) -> Value {
        let mut value = Value::Int(1);
        for _ in 0..levels {
            value = Value::from(BTreeMap::from([("a".to_string(), value)]));
        }
        value
    }

    #[test]
    fn update_rechecks_the_merged_document_depth() {
        use crate::firestore::limits::MAX_MAP_NESTING_LEVELS;

        let mut fs = InMemoryFirestore::default();
        // payload 検証を迂回して store に入った深すぎる document を模す。
        // (通常の write では payload 検証が先に拒否する。)
        let mut store = |path: &str, depth| {
            let fields = BTreeMap::from([("p".to_string(), nested_map(depth))]);
            fs.memory.resize(0, document_bytes(path, &fields)).unwrap();
            fs.docs.insert(doc(path), Rc::new(fields));
        };
        store("users/deep", MAX_MAP_NESTING_LEVELS + 1);
        store("users/ok", MAX_MAP_NESTING_LEVELS);
        let err = fs
            .apply(vec![WriteOp::Update {
                path: doc("users/deep"),
                data: BTreeMap::from([("x".to_string(), Value::Int(1))]),
            }])
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Property p contains an invalid nested entity."
        );
        // 失敗した write は document を変更しない。
        let Value::Map(fields) = fs.get(&doc("users/deep")).unwrap().unwrap() else {
            panic!("document must be a map");
        };
        assert!(!fields.contains_key("x"), "{fields:?}");

        // 上限ちょうどの document は更新できる。
        fs.apply(vec![WriteOp::Update {
            path: doc("users/ok"),
            data: BTreeMap::from([("x".to_string(), Value::Int(1))]),
        }])
        .unwrap();
    }

    fn bad_filter_path_query() -> QueryRef {
        QueryRef {
            source: QuerySource::Collection("c".parse().unwrap()),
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
            source: QuerySource::Collection("c".parse().unwrap()),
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
            source: QuerySource::Collection("c".parse().unwrap()),
            filters: vec![],
            order_by: vec![("x".into(), Direction::Asc)],
            offset: None,
            limit: None,
        };
        (fs, q)
    }

    #[test]
    fn bounded_count_and_bounded_get_agree_on_the_order_by_existence_filter() {
        // #560: `max_query_results` counts every filter-matching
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
                path: doc("c/d"),
                data: BTreeMap::from([("n".into(), Value::Int(4)), ("ord".into(), Value::Int(0))]),
                merge: false,
            },
            WriteOp::Set {
                path: doc("c/e"),
                data: BTreeMap::from([("n".into(), Value::Int(5)), ("ord".into(), Value::Int(1))]),
                merge: false,
            },
            WriteOp::Set {
                path: doc("c/f"),
                data: BTreeMap::from([("n".into(), Value::Int(6)), ("ord".into(), Value::Int(2))]),
                merge: false,
            },
        ])
        .unwrap();
        let q = QueryRef {
            source: QuerySource::Collection("c".parse().unwrap()),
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
