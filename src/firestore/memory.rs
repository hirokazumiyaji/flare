use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::sync::Arc;

use super::{Firestore, QueryCandidates, WriteOp};
use crate::domain::memory::{document_bytes, MemoryShare, SharedByteBudget};
use crate::domain::paths::DocumentPath;
use crate::domain::query::QueryMatch;
use crate::error::BudgetError;
use crate::limits::WallClock;
use crate::value::{QueryOp, QueryRef, Shared, Timestamp, Value};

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

type DocMap = BTreeMap<String, Value>;
type DocStore = HashMap<DocumentPath, StoredDocument>;

struct StoredDocument {
    fields: Shared<DocMap>,
    bytes: usize,
}

impl StoredDocument {
    fn value(&self) -> Value {
        Value::Map(self.fields.clone())
    }
}

/// Documents as they were before a write, `None` where there was none.
type Replaced = Vec<(DocumentPath, Option<StoredDocument>)>;

pub struct InMemoryFirestore {
    docs: DocStore,
    /// The documents that were replaced since the open transaction began, as
    /// it still has to see them.
    transaction: Option<HashMap<DocumentPath, Option<StoredDocument>>>,
    request_clock: RequestClock,
    /// The aggregate `document_bytes` of `docs`.
    memory: MemoryShare,
    wall_clock: Option<WallClock>,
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
            wall_clock: None,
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

    fn set_wall_clock(&mut self, clock: Option<WallClock>) {
        self.wall_clock = clock;
    }

    fn get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
        Ok(self.docs.get(path).map(StoredDocument::value))
    }

    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        let replaced = self.commit(writes)?;
        if let Some(snapshot) = &mut self.transaction {
            for (path, document) in replaced {
                snapshot.entry(path).or_insert(document);
            }
        }
        Ok(())
    }

    fn run_query(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        self.matches(query)
            .map(|row| row.map(|(path, doc)| (path.clone(), doc.clone())))
            .collect()
    }

    /// Only the documents of the page are copied.
    fn run_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<QueryCandidates, Box<dyn Error>> {
        if query.limit == Some(0) {
            return Ok(Vec::new());
        }
        let page = query.page_of(self.matches(query), max_results)?;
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
        query.count_in(self.matches(query), max_results)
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
        Ok(document.map(StoredDocument::value))
    }

    fn commit_transaction(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        // A failed commit must not consume the transaction: the runtime
        // needs to abort it and a direct caller may retry after correcting
        // the writes.
        if self.transaction.is_none() {
            return Err("not in transaction".into());
        }
        self.commit(writes)?;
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
        query: &'a QueryRef,
    ) -> impl Iterator<Item = QueryMatch<&'a DocumentPath, &'a DocMap>> {
        self.checked_matches(query, || {
            self.wall_clock.map_or(Ok(()), |clock| clock.check())
        })
    }

    fn checked_matches<'a>(
        &'a self,
        query: &'a QueryRef,
        mut check: impl FnMut() -> Result<(), BudgetError> + 'a,
    ) -> impl Iterator<Item = QueryMatch<&'a DocumentPath, &'a DocMap>> {
        let names = query
            .filters
            .iter()
            .filter(|filter| filter.field().is_document_id())
            .filter_map(|filter| match (filter.op(), filter.value()) {
                (QueryOp::Eq, path) => Some(std::slice::from_ref(path)),
                (QueryOp::In, Value::Array(paths)) if paths.len() < self.docs.len() => {
                    Some(paths.as_slice())
                }
                _ => None,
            })
            .min_by_key(|paths| paths.len());
        let (paths, scan) = match names {
            Some(paths) => (paths, Default::default()),
            None => (&[][..], self.docs.iter()),
        };
        let named = paths.iter().enumerate().filter_map(move |(index, value)| {
            // The list has at most 30 paths. Repeated paths must cost only one result.
            if paths[..index].contains(value) {
                return None;
            }
            let Value::Str(path) = value else {
                unreachable!("a document-name operand is a checked path");
            };
            let path = DocumentPath::try_from(path.clone())
                .expect("a document-name filter has a valid path");
            self.docs.get_key_value(&path)
        });
        let mut candidates = scan.chain(named);
        let mut visited = 0usize;
        std::iter::from_fn(move || loop {
            let (path, doc) = candidates.next()?;
            // A filter can reject the whole store without yielding a match.
            if visited.is_multiple_of(128) {
                if let Err(error) = check() {
                    return Some(Err(error.into()));
                }
            }
            visited += 1;
            if query.covers(path) && query.selects(path, &doc.fields) {
                return Some(Ok((path, &*doc.fields)));
            }
        })
    }

    /// Apply all of `writes` or none, and return the documents they replaced.
    ///
    /// A copy of all documents before every commit made a loop of writes take
    /// quadratic time (#400). So the documents change one by one, and an error
    /// puts back those that were replaced, also one of the memory limit (#416)
    /// or of the time.
    fn commit(&mut self, writes: Vec<WriteOp>) -> Result<Replaced, Box<dyn Error>> {
        // Ordinary writes must not depend on a clock that can fail, and all
        // `server_timestamp()` of a commit share one time.
        let mut time = None;
        let mut request_time = || match &time {
            Some(time) => Ok(Timestamp::clone(time)),
            None => (self.request_clock)().map(|now| time.insert(now).clone()),
        };
        let mut replaced = Vec::with_capacity(writes.len());
        let held = self.memory.held();
        let applied = writes.into_iter().try_for_each(|write| {
            if let Some(clock) = self.wall_clock {
                clock.check()?;
            }
            let old = self.docs.get(&write.path);
            let fields = write.apply(old.map(|doc| &*doc.fields), &mut request_time)?;
            let new = fields.map(|fields| StoredDocument {
                bytes: document_bytes(&write.path, &fields),
                fields: fields.into(),
            });
            let bytes = |doc: Option<&StoredDocument>| doc.map_or(0, |doc| doc.bytes);
            self.memory.resize(bytes(old), bytes(new.as_ref()))?;
            let old = put(&mut self.docs, &write.path, new);
            replaced.push((write.path, old));
            Ok(())
        });
        if let Err(error) = applied {
            for (path, old) in replaced.into_iter().rev() {
                put(&mut self.docs, &path, old);
            }
            self.memory.hold_unchecked(held);
            return Err(error);
        }
        Ok(replaced)
    }
}

/// Store a document, or remove it, and return the one before.
fn put(
    docs: &mut DocStore,
    path: &DocumentPath,
    doc: Option<StoredDocument>,
) -> Option<StoredDocument> {
    match doc {
        Some(doc) => docs.insert(path.clone(), doc),
        None => docs.remove(path),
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
        let user = |name: &str, age, ord| {
            let data = BTreeMap::from([
                ("age".into(), Value::Int(age)),
                ("ord".into(), Value::Int(ord)),
                ("payload".into(), Value::from(name.repeat(64))),
            ]);
            WriteOp::set(doc(&format!("users/{name}")), data).unwrap()
        };
        fs.apply(vec![
            user("c", 30, 3),
            user("a", 20, 1),
            user("b", 25, 2),
            user("skip", 10, 0),
        ])
        .unwrap();
        fs
    }

    fn adult_query() -> QueryRef {
        QueryRef {
            source: QuerySource::Collection("users".parse().unwrap()),
            filters: vec![
                QueryFilter::new("age".parse().unwrap(), QueryOp::Ge, Value::Int(20)).unwrap(),
            ],
            order_by: vec![("ord".parse().unwrap(), Direction::Asc)],
            offset: Some(1),
            limit: Some(1),
        }
    }

    fn set(path: &str, name: &str, value: Value) -> WriteOp {
        WriteOp::set(doc(path), BTreeMap::from([(name.into(), value)])).unwrap()
    }

    fn set_doc(path: &str, n: i64) -> WriteOp {
        set(path, "n", Value::Int(n))
    }

    fn update_doc(path: &str, n: i64) -> WriteOp {
        let data = BTreeMap::from([("n".into(), Value::Int(n))]);
        WriteOp::update(doc(path), data).unwrap()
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
    fn expired_query_clock_interrupts_matching_and_rejected_documents() {
        use std::time::{Duration, Instant};

        let mut fs = seed_ordered_users();
        fs.set_wall_clock(Some(WallClock {
            started_at: Instant::now(),
            limit: Duration::ZERO,
        }));
        let mut unrelated = adult_query();
        unrelated.source = QuerySource::Collection("other".parse().unwrap());
        let mut rejected = adult_query();
        rejected.filters =
            vec![QueryFilter::new("age".parse().unwrap(), QueryOp::Eq, Value::Int(80)).unwrap()];
        let mut named = adult_query();
        named.filters = vec![QueryFilter::new(
            "__name__".parse().unwrap(),
            QueryOp::Eq,
            Value::from("users/a"),
        )
        .unwrap()];
        for query in [unrelated, rejected, adult_query(), named] {
            for err in [
                fs.run_query(&query).unwrap_err(),
                fs.run_query_bounded(&query, 0).unwrap_err(),
                fs.run_query_page(&query).unwrap_err(),
                fs.count_query(&query).unwrap_err(),
            ] {
                assert!(err.is::<BudgetError>(), "{err}");
                assert!(err.to_string().contains("wall-clock"), "{err}");
            }
        }
        let mut empty = adult_query();
        empty.limit = Some(0);
        assert!(fs.run_query_bounded(&empty, 0).unwrap().is_empty());
        fs.set_wall_clock(None);
        assert_eq!(fs.run_query(&adult_query()).unwrap().len(), 3);
        assert_eq!(fs.run_query_page(&adult_query()).unwrap().len(), 1);
        assert_eq!(fs.count_query(&adult_query()).unwrap(), 3);
    }

    #[test]
    fn query_clock_stops_a_scan_before_it_can_report_a_partial_result() {
        let mut fs = InMemoryFirestore::default();
        fs.apply(
            (0..300)
                .map(|n| set_doc(&format!("users/{n}"), n))
                .collect(),
        )
        .unwrap();
        let mut query = QueryRef {
            source: QuerySource::Collection("users".parse().unwrap()),
            filters: vec![],
            order_by: vec![],
            offset: None,
            limit: Some(1),
        };
        let expire_on_second_poll = || {
            let mut polls = 0;
            move || {
                polls += 1;
                match polls {
                    1 => Ok(()),
                    2 => Err(BudgetError::new("deadline")),
                    _ => panic!("polled after deadline"),
                }
            }
        };
        let mut seen = 0;
        let rows = fs
            .checked_matches(&query, expire_on_second_poll())
            .inspect(|row| {
                seen += usize::from(row.is_ok());
            });
        let error = query.page_of(rows, 128).unwrap_err();
        assert!(error.is::<BudgetError>());
        assert_eq!(seen, 128);

        query
            .filters
            .push(QueryFilter::new("n".parse().unwrap(), QueryOp::Eq, Value::Int(-1)).unwrap());
        let rejected = fs.checked_matches(&query, expire_on_second_poll());
        let error = query.count_in(rejected, 0).unwrap_err();
        assert!(error.is::<BudgetError>());
    }

    #[test]
    fn named_lists_visit_only_the_selected_paths_and_count_each_match_once() {
        use crate::domain::query::QueryResultLimitExceeded;

        let mut fs = InMemoryFirestore::default();
        fs.apply(
            (0..300)
                .map(|i| set_doc(&format!("archive/{i}"), i))
                .collect(),
        )
        .unwrap();
        fs.apply(vec![
            set_doc("users/a", 1),
            set_doc("users/b", 2),
            set_doc("teams/t/users/日", 3),
            set("users/c", "other", Value::Bool(true)),
        ])
        .unwrap();
        let names = |items: Vec<Value>| {
            QueryFilter::new("__name__".parse().unwrap(), QueryOp::In, Value::from(items)).unwrap()
        };
        let mut query = QueryRef {
            source: QuerySource::CollectionGroup("users".parse().unwrap()),
            filters: vec![names(vec![
                Value::from("users/b"),
                Value::from("users/missing"),
                Value::from("archive/1"),
                Value::from("users/a"),
                Value::from("teams/t/users/日"),
                Value::from("users/c"),
                Value::DocRef(crate::value::DocRef {
                    path: doc("users/b"),
                }),
            ])],
            order_by: vec![("n".parse().unwrap(), Direction::Desc)],
            offset: Some(1),
            limit: Some(1),
        };
        let mut polls = 0;
        let rows = fs.checked_matches(&query, || {
            polls += 1;
            Ok(())
        });
        assert_eq!(query.count_in(rows, 4).unwrap(), 3);
        assert_eq!(polls, 1);
        assert_eq!(fs.run_query(&query).unwrap().len(), 4);
        assert_eq!(
            fs.run_query_bounded(&query, 4).unwrap()[0].0,
            doc("users/b")
        );
        assert!(fs
            .run_query_bounded(&query, 3)
            .unwrap_err()
            .is::<QueryResultLimitExceeded>());
        assert!(fs
            .count_query_bounded(&query, 3)
            .unwrap_err()
            .is::<QueryResultLimitExceeded>());
        let expired = fs.checked_matches(&query, || Err(BudgetError::new("deadline")));
        assert!(query.count_in(expired, 4).unwrap_err().is::<BudgetError>());

        query.source = QuerySource::Collection("users".parse().unwrap());
        assert_eq!(fs.count_query(&query).unwrap(), 2);
        query.filters.push(names(vec![
            Value::from("users/b"),
            Value::from("users/other"),
        ]));
        assert_eq!(fs.count_query(&query).unwrap(), 1);
        query
            .filters
            .push(QueryFilter::new("n".parse().unwrap(), QueryOp::Eq, Value::Int(1)).unwrap());
        assert!(fs.run_query(&query).unwrap().is_empty());
        query.filters = vec![names(vec![])];
        assert_eq!(fs.count_query(&query).unwrap(), 0);
    }

    #[test]
    fn named_equality_matches_the_scan_for_candidates_pages_counts_and_budgets() {
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![
            set_doc("users/a", 1),
            set_doc("users/b", 2),
            set_doc("teams/t/users/a", 1),
            set_doc("other/a", 1),
            set_doc("users/日", 1),
        ])
        .unwrap();
        for source in [
            QuerySource::Collection("users".parse().unwrap()),
            QuerySource::Collection("teams/t/users".parse().unwrap()),
            QuerySource::CollectionGroup("users".parse().unwrap()),
        ] {
            for path in [
                "users/a",
                "users/b",
                "users/missing",
                "teams/t/users/a",
                "other/a",
                "users/日",
            ] {
                for operand in [
                    Value::from(path),
                    Value::DocRef(crate::value::DocRef { path: doc(path) }),
                ] {
                    let name = QueryFilter::new("__name__".parse().unwrap(), QueryOp::Eq, operand)
                        .unwrap();
                    for (field, op, value) in [
                        ("n", QueryOp::Eq, Value::Int(1)),
                        ("n", QueryOp::Eq, Value::Int(2)),
                        ("__name__", QueryOp::Eq, Value::from("users/b")),
                        ("__name__", QueryOp::Ne, Value::from(path)),
                    ] {
                        let other = QueryFilter::new(field.parse().unwrap(), op, value).unwrap();
                        for order in [None, Some("n"), Some("missing"), Some("__name__")] {
                            for (offset, limit) in [
                                (None, None),
                                (None, Some(0)),
                                (None, Some(1)),
                                (Some(1), Some(1)),
                            ] {
                                let query = QueryRef {
                                    source: source.clone(),
                                    filters: vec![other.clone(), name.clone()],
                                    order_by: order
                                        .into_iter()
                                        .map(|field| (field.parse().unwrap(), Direction::Desc))
                                        .collect(),
                                    offset,
                                    limit,
                                };
                                let scanned: QueryCandidates = fs
                                    .docs
                                    .iter()
                                    .filter(|(path, doc)| {
                                        query.covers(path) && query.selects(path, &doc.fields)
                                    })
                                    .map(|(path, doc)| (path.clone(), (*doc.fields).clone()))
                                    .collect();
                                assert_eq!(fs.run_query(&query).unwrap(), scanned);
                                for budget in [0, 1, usize::MAX] {
                                    let expected = if limit == Some(0) {
                                        Ok(vec![])
                                    } else {
                                        query.page_of(scanned.clone().into_iter().map(Ok), budget)
                                    };
                                    assert_eq!(
                                        fs.run_query_bounded(&query, budget)
                                            .map_err(|e| e.to_string()),
                                        expected.map_err(|e| e.to_string())
                                    );
                                    let expected = query.count_in(
                                        scanned.iter().map(|(path, fields)| Ok((path, fields))),
                                        budget,
                                    );
                                    assert_eq!(
                                        fs.count_query_bounded(&query, budget)
                                            .map_err(|e| e.to_string()),
                                        expected.map_err(|e| e.to_string())
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn named_equality_reads_current_documents_during_and_after_transactions() {
        let mut fs = InMemoryFirestore::default();
        let query = QueryRef {
            source: QuerySource::Collection("users".parse().unwrap()),
            filters: vec![QueryFilter::new(
                "__name__".parse().unwrap(),
                QueryOp::Eq,
                Value::from("users/a"),
            )
            .unwrap()],
            order_by: vec![],
            offset: None,
            limit: None,
        };
        fs.apply(vec![set_doc("users/a", 1)]).unwrap();
        fs.begin_transaction().unwrap();
        fs.apply(vec![update_doc("users/a", 2)]).unwrap();
        assert_eq!(fs.run_query_page(&query).unwrap()[0].1["n"], Value::Int(2));
        assert_eq!(
            fs.transaction_get(&doc("users/a")).unwrap(),
            Some(Value::from(BTreeMap::from([("n".into(), Value::Int(1))])))
        );
        fs.apply(vec![WriteOp::delete(doc("users/a"))]).unwrap();
        assert_eq!(fs.count_query(&query).unwrap(), 0);
        fs.commit_transaction(vec![set_doc("users/a", 3)]).unwrap();
        assert_eq!(fs.run_query_page(&query).unwrap()[0].1["n"], Value::Int(3));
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
                set_doc("users/existing", 99),
                set_doc("users/new", 100),
                update_doc("users/missing", 2),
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
            .commit_transaction(vec![update_doc("users/missing", 2)])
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
        let matches = fs.matches(&query).inspect(|_| polls += 1);
        let err = query.count_in(matches, 2).unwrap_err();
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
        fs.apply(vec![set_doc("users/a", 1)]).unwrap();

        let err = fs
            .apply(vec![
                update_doc("users/a", 99),
                update_doc("users/missing", 2),
            ])
            .unwrap_err();
        assert!(err.to_string().contains("document not found"));
        assert_eq!(get_n(&fs, "users/a"), Some(1));
    }

    #[test]
    fn apply_keeps_shared_payload_for_untouched_docs() {
        let mut fs = InMemoryFirestore::default();
        let payload = Value::from("x".repeat(8 * 1024));
        fs.apply(vec![
            set("users/a", "payload", payload.clone()),
            set("users/b", "payload", payload),
        ])
        .unwrap();

        let untouched = fs.docs[&doc("users/a")].fields.clone();
        let updated_before = fs.docs[&doc("users/b")].fields.clone();
        fs.apply(vec![update_doc("users/b", 1)]).unwrap();
        assert!(std::ptr::eq(&*fs.docs[&doc("users/a")].fields, &*untouched));
        assert!(!std::ptr::eq(
            &*fs.docs[&doc("users/b")].fields,
            &*updated_before
        ));
    }

    #[test]
    fn sequential_apply_does_not_clone_unrelated_entries() {
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![set_doc("witness/a", 0)]).unwrap();
        let path = doc("witness/a");
        let witness = fs.docs[&path].fields.clone();

        for i in 0..2_000 {
            fs.apply(vec![set_doc(&format!("items/{i}"), i)]).unwrap();
        }

        assert!(std::ptr::eq(&*fs.docs[&path].fields, &*witness));
        fs.docs.remove(&path);
        assert!(witness.try_into_inner().is_some());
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
            set("users/a", "t", Value::ServerTimestamp),
            set("users/b", "t", Value::ServerTimestamp),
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
            order_by: vec![("x".parse().unwrap(), Direction::Asc)],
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
            set("c/d", "ord", Value::Int(0)),
            set("c/e", "ord", Value::Int(1)),
            set("c/f", "ord", Value::Int(2)),
        ])
        .unwrap();
        let q = QueryRef {
            source: QuerySource::Collection("c".parse().unwrap()),
            filters: vec![],
            order_by: vec![("ord".parse().unwrap(), Direction::Asc)],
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
