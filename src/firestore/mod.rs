//! Firestore backend abstraction.

#[cfg(feature = "emulator")]
mod emulator;
mod memory;
mod unavailable;

#[cfg(feature = "emulator")]
pub use emulator::{
    parse_timeout_ms, EmulatorAuth, EmulatorConfig, EmulatorConnectionError, FirestoreEmulator,
    FirestoreEmulatorOptions, DEFAULT_OPERATION_TIMEOUT, OPERATION_TIMEOUT_ENV,
};
pub use memory::{InMemoryFirestore, RequestClock};
pub use unavailable::UnavailableFirestore;

use std::collections::BTreeMap;
use std::error::Error;

use crate::domain::paths::DocumentPath;
pub use crate::domain::writes::WriteOp;
use crate::limits::ValueLimits;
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
    use crate::domain::firestore_limits::{
        MAX_ENTITY_BYTES, MAX_MAP_NESTING_LEVELS, MAX_TIMESTAMP_SECONDS, MAX_VALUE_BYTES,
        MIN_TIMESTAMP_SECONDS,
    };
    use crate::domain::query::QueryResultLimitExceeded;
    use crate::value::{Direction, QuerySource, Timestamp};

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

    /// What `set` says to a document with this value in the field `v`.
    fn check(value: Value) -> Result<(), String> {
        let data = BTreeMap::from([("v".to_string(), value)]);
        let write = WriteOp::set("c/d".parse().unwrap(), data);
        write.map(drop).map_err(|error| error.to_string())
    }

    fn map<const N: usize>(fields: [(&str, Value); N]) -> Value {
        BTreeMap::from(fields.map(|(name, value)| (name.to_string(), value))).into()
    }

    fn nested_map(levels: usize) -> Value {
        (0..levels).fold(Value::Int(1), |value, _| map([("a", value)]))
    }

    #[test]
    fn a_field_holds_only_what_firestore_stores() {
        let one = || Value::Int(1);
        let list = |value| Value::from(vec![value]);
        let union = |value| Value::ArrayUnion(vec![value].into());
        let remove = |value| Value::ArrayRemove(vec![value].into());
        let text = |bytes| Value::from("x".repeat(bytes));
        let time = |seconds| Value::Timestamp(Timestamp { seconds });
        let reference = "users/1".parse().unwrap();
        let reference = Value::DocRef(crate::value::DocRef { path: reference });
        let bytes = |length| Value::Bytes(vec![0; length].into());
        let max = MAX_VALUE_BYTES;

        for value in [
            Value::Nil,
            Value::Bool(true),
            reference.clone(),
            union(reference),
            union(bytes(2)),
            text(max),
            bytes(max),
            time(0),
            time(MIN_TIMESTAMP_SECONDS),
            time(MAX_TIMESTAMP_SECONDS),
            // A Map between two arrays: they are not nested.
            list(map([("a", list(one()))])),
            union(map([("a", list(one()))])),
            map([("a", list(map([("b", list(one()))])))]),
            map([("__id123__", one())]),
            nested_map(MAX_MAP_NESTING_LEVELS),
            // An array is not a level.
            list(nested_map(MAX_MAP_NESTING_LEVELS)),
        ] {
            assert_eq!(check(value), Ok(()));
        }

        let double = || Value::Opaque("Double(1.5)".to_string());
        let too_long = |field: &str| {
            format!("The value of property {field:?} is longer than {MAX_VALUE_BYTES} bytes.")
        };
        let no_time = |field: &str| format!("Timestamp seconds exceeds limit for field {field:?}.");
        let unsupported = || format!("unsupported value in write: {}", double().inspect());
        let nested_array = || "Nested arrays are not allowed".to_string();
        let nested_transform = || "field transforms cannot be nested".to_string();
        let too_deep = || "Property v contains an invalid nested entity.".to_string();
        let reserved = |name: &str| format!("field name {name} is reserved");
        let no_name = || "The property.name is the empty string.".to_string();
        for (value, error) in [
            (list(list(one())), nested_array()),
            (union(list(one())), nested_array()),
            (double(), unsupported()),
            (map([("a", double())]), unsupported()),
            (remove(double()), unsupported()),
            (list(Value::ServerTimestamp), nested_transform()),
            (list(union(one())), nested_transform()),
            (remove(Value::DeleteField), nested_transform()),
            (map([("a", Value::Increment(1))]), nested_transform()),
            (map([("", one())]), no_name()),
            (map([("__name__", one())]), reserved("__name__")),
            (list(map([("__a__", one())])), reserved("__a__")),
            (nested_map(MAX_MAP_NESTING_LEVELS + 1), too_deep()),
            (text(max + 1), too_long("v")),
            (bytes(max + 1), too_long("v")),
            // The length is in bytes, not in characters.
            (Value::from("界".repeat(max / 3 + 1)), too_long("v")),
            (union(text(max + 1)), too_long("v[]")),
            (list(map([("a", text(max + 1))])), too_long("v[].a")),
            // The path to the value has nothing of the one before it.
            (
                map([("a", list(one())), ("b", time(i64::MAX))]),
                no_time("v.b"),
            ),
            (time(MIN_TIMESTAMP_SECONDS - 1), no_time("v")),
            (time(MAX_TIMESTAMP_SECONDS + 1), no_time("v")),
            (time(i64::MIN), no_time("v")),
        ] {
            assert_eq!(check(value), Err(error));
        }
    }

    #[test]
    fn a_document_has_a_maximum_size() {
        // The names count as well, and an array has the sum of its items.
        let with = |bytes: usize| {
            let first = Value::from("x".repeat(600_000));
            let second = Value::from("y".repeat(bytes - 600_000 - "vab".len()));
            check(map([("a", first), ("b", vec![second].into())]))
        };
        assert_eq!(with(MAX_ENTITY_BYTES), Ok(()));
        let error = format!("maximum entity size is {MAX_ENTITY_BYTES} bytes");
        assert_eq!(with(MAX_ENTITY_BYTES + 1), Err(error));
    }

    #[test]
    fn dotted_update_and_merge_keys_account_for_target_depth() {
        let path = || "users/u".parse().unwrap();
        let data = |levels| BTreeMap::from([("p.q".to_string(), nested_map(levels))]);
        let max = MAX_MAP_NESTING_LEVELS;

        // `update` の "p.q" の値は展開されず document の 2 段目に置かれる。
        // 19 段の値なら最深部はちょうど 20 段目で許可される。
        assert!(WriteOp::update(path(), data(max - 1)).is_ok());
        let error = WriteOp::update(path(), data(max)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Property p contains an invalid nested entity."
        );

        // merge set は入れ子の Map をリーフの field path へ展開する (#405)。
        // dotted key `p.q` + 18 段 = 20 セグメントが境界になる。
        assert!(WriteOp::merge(path(), data(max - 2)).is_ok());
        let error = WriteOp::merge(path(), data(max - 1)).unwrap_err();
        let too_long = "field path must have at most";
        assert!(error.to_string().contains(too_long), "{error}");

        // replacement set の "p.q" はリテラルのフィールド名なので、値の Map は
        // document 直下の 1 段目から数える。20 段でも許可される。
        assert!(WriteOp::set(path(), data(max)).is_ok());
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
