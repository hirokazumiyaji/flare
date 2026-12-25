//! Firestore backend abstraction.

#[cfg(feature = "emulator")]
mod emulator;
mod memory;
mod unavailable;

#[cfg(feature = "emulator")]
pub use emulator::{
    parse_timeout_ms, EmulatorAuth, EmulatorConfig, EmulatorConnectionError, FirestoreEmulator,
    DEFAULT_OPERATION_TIMEOUT, OPERATION_TIMEOUT_ENV,
};
pub use memory::{InMemoryFirestore, RequestClock};
pub use unavailable::UnavailableFirestore;

use std::collections::BTreeMap;
use std::error::Error;

use crate::domain::paths::DocumentPath;
pub use crate::domain::writes::WriteOp;
use crate::limits::{ValueLimits, WallClock};
use crate::value::{QueryRef, Value};

/// クエリ候補: フィルタに一致した (相対ドキュメントパス, フィールド) の列。
/// 順序・offset/limit と結果行への `__name__` 付与は未適用(runtime が行う)。
/// `run_query` は順序付けしない互換パスでもある。ただし `__name__` を対象と
/// する filter 自体は backend の共有 matcher が相対パスに対して評価する。
pub type QueryCandidates = Vec<(DocumentPath, BTreeMap<String, Value>)>;

pub trait Firestore {
    fn is_available(&self) -> bool {
        true
    }

    fn get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>>;
    /// Apply writes atomically: either all writes persist or none do.
    /// All `ServerTimestamp` sentinels in this call use one request time.
    ///
    /// Ordinary `apply` is independent of an open transaction. A successful
    /// `apply` persists immediately and must survive a later
    /// [`commit_transaction`](Self::commit_transaction) or
    /// [`abort_transaction`](Self::abort_transaction) for that transaction.
    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>>;
    /// Returns filter-matching candidates as (relative path, document fields).
    /// Ordering, offset, and limit are NOT applied here. This method remains the
    /// unshaped compatibility path for Firestore implementations. Ordering,
    /// offset/limit, and insertion of the synthetic `__name__` field are
    /// applied by the runtime; a filter on `__name__` itself is evaluated
    /// against the relative path by the shared backend matcher (spec §7).
    fn run_query(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>>;

    /// Returns the documents that a script gets: [`run_query_bounded`]
    /// without a budget.
    ///
    /// [`run_query_bounded`]: Self::run_query_bounded
    fn run_query_page(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        self.run_query_bounded(query, usize::MAX)
    }

    /// Returns the documents that a script gets: the matches that have every
    /// field of `order_by`, in that order, from `offset` on and up to `limit`.
    ///
    /// More than `max_results` matches are the error `query result limit
    /// exceeded (max N)`, however few of them are in the page, because the
    /// budget limits what has to be read. `limit(0)` reads nothing and is
    /// always within it (spec §7 / §13).
    ///
    /// The default collects every match with [`run_query`](Self::run_query)
    /// before it counts them. A backend that can stop at the first match
    /// beyond the budget should override it to save that memory.
    fn run_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<QueryCandidates, Box<dyn Error>> {
        if query.limit == Some(0) {
            return Ok(Vec::new());
        }
        query.page_of(self.run_query(query)?, max_results)
    }

    /// Counts the documents of a query: [`count_query_bounded`] without a
    /// budget.
    ///
    /// [`count_query_bounded`]: Self::count_query_bounded
    fn count_query(&self, query: &QueryRef) -> Result<i64, Box<dyn Error>> {
        self.count_query_bounded(query, usize::MAX)
    }

    /// Counts the matches that have every field of `order_by`, whatever
    /// `offset` and `limit` are.
    ///
    /// The budget is the one of [`run_query_bounded`](Self::run_query_bounded):
    /// it limits all matches, not only those that are counted. So without
    /// `offset` and `limit`, both methods agree on the number of documents or
    /// both refuse the query (#560).
    ///
    /// As there, a backend should override the default if it can stop early.
    fn count_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<i64, Box<dyn Error>> {
        let matches = self.run_query(query)?;
        query.count_in(matches.iter().map(|(_, fields)| fields), max_results)
    }

    /// Configure a per-call timeout for backends that support one.
    ///
    /// The default is intentionally a no-op so existing third-party
    /// implementations remain source-compatible. Such an implementation
    /// cannot be forcibly interrupted by a synchronous trait call; it should
    /// override this hook when it has a cancellable I/O path. The built-in
    /// emulator overrides it and applies the deadline to every RPC.
    fn set_timeout(&mut self, _timeout: Option<std::time::Duration>) {}

    /// Tell this backend how much time the running script has. `None` means
    /// that there is no limit, or no script any more.
    ///
    /// Nothing can interrupt a commit from outside. A backend that applies the
    /// writes itself should check the clock before each of them, and undo the
    /// others if the time is over. The default does nothing: a server needs
    /// less time, and may have applied a commit that nobody waits for.
    fn set_wall_clock(&mut self, _clock: Option<WallClock>) {}

    /// Tell this backend how large the values of the runtime may be.
    ///
    /// A backend that decodes values recursively must refuse a document below
    /// `max_depth`, or the document could overflow the native stack. The other
    /// limits let it stop receiving a result that the runtime would refuse.
    /// The runtime checks every result anyway, so the default does nothing.
    fn set_value_limits(&mut self, _limits: ValueLimits) {}

    /// Count what this backend keeps in memory in `_budget` from now on.
    ///
    /// The runtime attaches one budget to both in-memory stores, so the
    /// documented ceiling covers them together. Remote backends answer to the
    /// server's quota instead and keep this no-op.
    fn set_shared_memory_budget(&mut self, _budget: crate::limits::SharedByteBudget) {}

    /// Whether this backend actually enforces the configured timeout.
    ///
    /// This is a capability query, not another limit. It lets embedders
    /// distinguish the built-in adapter from a legacy synchronous backend
    /// that must retain the compatibility no-op above.
    fn supports_backend_timeout(&self) -> bool {
        false
    }

    /// Open a transaction. [`transaction_get`](Self::transaction_get) reads
    /// the begin-time snapshot. Ordinary [`apply`](Self::apply) may still run
    /// while the transaction is open; accepted ordinary writes are not rolled
    /// back by commit or abort.
    fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>>;
    fn transaction_get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>>;
    /// Commit transaction writes atomically onto the current store. An empty
    /// write list closes the transaction without changing the store. A failed
    /// preparation or commit must leave the transaction available to
    /// `abort_transaction`; a successful commit closes it. All
    /// `ServerTimestamp` sentinels in this call use the one request time of
    /// this commit. Accepted ordinary [`apply`](Self::apply) writes from while
    /// the transaction was open must still be visible after a successful
    /// commit.
    fn commit_transaction(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>>;
    /// Rollback an open transaction. Idempotent: succeeds when no
    /// transaction is open. A failed rollback must leave the transaction
    /// available for a retry; a successful rollback closes it. Failures are
    /// returned so callers can decide; `Runtime` ignores them to preserve
    /// the original block or commit error. Accepted ordinary
    /// [`apply`](Self::apply) writes are not undone.
    fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>>;
}

/// A host may choose a backend at run time, or lend its own to a runtime.
macro_rules! forward {
    ($pointer:ty) => {
        impl<T: Firestore + ?Sized> Firestore for $pointer {
            fn is_available(&self) -> bool {
                (**self).is_available()
            }
            fn get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
                (**self).get(path)
            }
            fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
                (**self).apply(writes)
            }
            fn run_query(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
                (**self).run_query(query)
            }
            fn run_query_page(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
                (**self).run_query_page(query)
            }
            fn count_query(&self, query: &QueryRef) -> Result<i64, Box<dyn Error>> {
                (**self).count_query(query)
            }
            fn count_query_bounded(
                &self,
                query: &QueryRef,
                max_results: usize,
            ) -> Result<i64, Box<dyn Error>> {
                (**self).count_query_bounded(query, max_results)
            }
            fn run_query_bounded(
                &self,
                query: &QueryRef,
                max_results: usize,
            ) -> Result<QueryCandidates, Box<dyn Error>> {
                (**self).run_query_bounded(query, max_results)
            }
            fn set_timeout(&mut self, timeout: Option<std::time::Duration>) {
                (**self).set_timeout(timeout)
            }
            fn set_wall_clock(&mut self, clock: Option<WallClock>) {
                (**self).set_wall_clock(clock)
            }
            fn set_value_limits(&mut self, limits: ValueLimits) {
                (**self).set_value_limits(limits)
            }
            fn set_shared_memory_budget(&mut self, budget: crate::limits::SharedByteBudget) {
                (**self).set_shared_memory_budget(budget)
            }
            fn supports_backend_timeout(&self) -> bool {
                (**self).supports_backend_timeout()
            }
            fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>> {
                (**self).begin_transaction()
            }
            fn transaction_get(
                &self,
                path: &DocumentPath,
            ) -> Result<Option<Value>, Box<dyn Error>> {
                (**self).transaction_get(path)
            }
            fn commit_transaction(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
                (**self).commit_transaction(writes)
            }
            fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>> {
                (**self).abort_transaction()
            }
        }
    };
}

forward!(Box<T>);
forward!(&mut T);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::query::QueryResultLimitExceeded;
    use crate::value::{Direction, QuerySource};

    struct FallbackFirestore;

    impl Firestore for FallbackFirestore {
        fn get(&self, _path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
            Ok(None)
        }

        fn apply(&mut self, _writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
            Ok(())
        }

        fn run_query(&self, _query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
            Ok(vec![
                (
                    "users/b".parse().unwrap(),
                    BTreeMap::from([("ord".to_string(), Value::Int(1))]),
                ),
                (
                    "users/c".parse().unwrap(),
                    BTreeMap::from([("ord".to_string(), Value::Int(2))]),
                ),
                (
                    "users/a".parse().unwrap(),
                    BTreeMap::from([("ord".to_string(), Value::Int(1))]),
                ),
            ])
        }

        fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>> {
            Ok(())
        }

        fn transaction_get(&self, _path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
            Ok(None)
        }

        fn commit_transaction(&mut self, _writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
            Ok(())
        }

        fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
    }

    fn shaped_page_query() -> QueryRef {
        QueryRef {
            source: QuerySource::Collection("users".parse().unwrap()),
            filters: vec![],
            order_by: vec![("ord".parse().unwrap(), Direction::Asc)],
            offset: Some(1),
            limit: Some(1),
        }
    }

    #[test]
    fn default_page_and_count_methods_preserve_unshaped_query_semantics() {
        let firestore = FallbackFirestore;
        let query = shaped_page_query();
        let page = firestore.run_query_page(&query).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].0.as_str(), "users/b");
        assert_eq!(firestore.count_query(&query).unwrap(), 3);
    }

    #[test]
    fn default_bounded_query_applies_order_offset_and_limit() {
        let firestore = FallbackFirestore;
        let query = shaped_page_query();
        let page = firestore.run_query_bounded(&query, 10).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].0.as_str(), "users/b");
    }

    #[test]
    fn default_bounded_query_rejects_oversized_candidate_sets() {
        let firestore = FallbackFirestore;
        let query = shaped_page_query();
        let err = firestore.run_query_bounded(&query, 2).unwrap_err();
        let limit = err
            .downcast_ref::<QueryResultLimitExceeded>()
            .expect("budget marker");
        assert_eq!(limit.max_results, 2);
    }

    #[test]
    fn default_bounded_count_enforces_the_budget_on_the_counted_candidates() {
        let firestore = FallbackFirestore;
        let query = shaped_page_query();
        // `count` ignores the query's own limit, so all three candidates count.
        assert_eq!(firestore.count_query_bounded(&query, 3).unwrap(), 3);
        let err = firestore.count_query_bounded(&query, 2).unwrap_err();
        let limit = err
            .downcast_ref::<QueryResultLimitExceeded>()
            .expect("budget marker");
        assert_eq!(limit.max_results, 2);
    }

    struct FallbackWithoutOrderField;

    impl Firestore for FallbackWithoutOrderField {
        fn get(&self, _path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
            Ok(None)
        }
        fn apply(&mut self, _writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
        fn run_query(&self, _query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
            // Three filter-matching candidates, none of which carries the
            // `ord` field.  The default `count_query_bounded` must agree with
            // the built-in backends: the budget covers filter matches (3),
            // but the returned count is the subset that also has `ord` (0).
            Ok((0..3)
                .map(|i| {
                    (
                        format!("users/{i}").parse().unwrap(),
                        BTreeMap::from([("n".to_string(), Value::Int(i))]),
                    )
                })
                .collect())
        }
        fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
        fn transaction_get(&self, _path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
            Ok(None)
        }
        fn commit_transaction(&mut self, _writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
        fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
    }

    #[test]
    fn default_counts_bill_and_filter_like_the_built_in_backends() {
        // #560: a custom backend that relies on the trait defaults
        // must bill the budget on filter matches (before the `order_by`
        // existence filter) and return the post-order count, matching both
        // built-in backends.  Here three documents match the (empty) filters
        // but none has the ordered field, so `count()` returns 0, the budget
        // is charged on 3, and budget < 3 fails just like `get()` does.
        let firestore = FallbackWithoutOrderField;
        let query = shaped_page_query();
        assert_eq!(firestore.count_query(&query).unwrap(), 0);
        assert_eq!(firestore.count_query_bounded(&query, 3).unwrap(), 0);
        let err = firestore.count_query_bounded(&query, 2).unwrap_err();
        let limit = err
            .downcast_ref::<QueryResultLimitExceeded>()
            .expect("budget marker");
        assert_eq!(limit.max_results, 2);
        // `get()` must fail at the same budget: the contract is symmetric.
        let err = firestore.run_query_bounded(&query, 2).unwrap_err();
        assert!(err.downcast_ref::<QueryResultLimitExceeded>().is_some());
    }
}
