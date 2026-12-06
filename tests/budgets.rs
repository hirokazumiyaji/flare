//! Runtime budget tests (issue #82).
//!
//! Every hostile script here must produce a controlled `FlareError` with a
//! `Runtime` kind and a source position -- never a panic, a stack overflow, or
//! a hang.

use std::time::Duration;

use flare::firestore::{Firestore, QueryCandidates, WriteOp};
use flare::runtime::Runtime;
use flare::value::QueryRef;
use flare::{ErrorKind, FlareError, InMemoryFirestore, RuntimeLimits, Value};

fn runtime_with(limits: RuntimeLimits) -> Runtime<InMemoryFirestore> {
    Runtime::with_limits(InMemoryFirestore::default(), limits)
}

fn assert_budget_error(err: Box<dyn std::error::Error>, needle: &str) {
    assert_budget_error_kind(err, ErrorKind::Runtime, needle)
}

/// Every budget failure carries a position and a known kind. The kind is
/// `Runtime` for evaluation-time budgets and `Parse` for the nesting budget,
/// which the parser and the external-AST guard report with one shared message.
fn assert_budget_error_kind(err: Box<dyn std::error::Error>, kind: ErrorKind, needle: &str) {
    let text = format!("{err}");
    assert!(text.contains(needle), "expected {needle:?} in {text:?}");
    let ferr = err
        .downcast_ref::<FlareError>()
        .unwrap_or_else(|| panic!("budget failure should be a FlareError: {text:?}"));
    assert_eq!(ferr.kind, kind, "{text:?}");
    assert!(
        ferr.span.is_some(),
        "budget error should carry a position: {text:?}"
    );
}

#[test]
fn infinite_recursion_is_a_controlled_error() {
    let mut rt = runtime_with(RuntimeLimits::default().with_max_call_depth(32));
    let err = rt.run("fn f() { f() }\nf()").unwrap_err();
    assert_budget_error(err, "call depth limit exceeded");
    // The guard stopped exactly at the configured ceiling.
    assert_eq!(rt.usage().max_call_depth, 32);

    // The guard must be unwound even on the failure path, so the runtime stays
    // usable for a following script.
    let out = rt.run("1 + 1").unwrap();
    assert_eq!(out, Value::Int(2));
    // `usage` is per-run: the second run started from zero again.
    assert_eq!(rt.usage().steps, 1);
}

#[test]
fn default_limits_stop_runaway_recursion() {
    // No explicit configuration: the shipped default must be the guard.
    let mut rt = runtime_with(RuntimeLimits::default());
    let err = rt.run("fn f() { f() }\nf()").unwrap_err();
    assert_budget_error(err, "call depth limit exceeded");
    assert_eq!(
        rt.usage().max_call_depth,
        rt.limits().max_call_depth.unwrap()
    );
}

#[test]
fn runaway_loop_is_a_controlled_error() {
    let mut rt = runtime_with(RuntimeLimits::default().with_max_loop_iterations(64));
    let err = rt.run("while true { }").unwrap_err();
    assert_budget_error(err, "loop iteration limit exceeded");
    assert_eq!(rt.usage().loop_iterations, 64);
}

#[test]
fn runaway_each_iteration_is_a_controlled_error() {
    // A huge literal is fine; the *iteration* budget is what stops `each`.
    let items: Vec<String> = (0..500).map(|i| i.to_string()).collect();
    let src = format!("[{}].each {{ |x| x }}", items.join(","));
    let mut rt = runtime_with(RuntimeLimits::default().with_max_loop_iterations(10));
    let err = rt.run(&src).unwrap_err();
    assert_budget_error(err, "loop iteration limit exceeded");
}

#[test]
fn step_budget_bounds_statement_count() {
    let src = "a = 1\nb = 2\nc = 3\nd = 4\ne = 5";
    let mut rt = runtime_with(RuntimeLimits::default().with_max_steps(3));
    let err = rt.run(src).unwrap_err();
    assert_budget_error(err, "step limit exceeded");
    assert_eq!(rt.usage().steps, 3);
}

#[test]
fn wall_clock_budget_bounds_a_slow_script() {
    // Disable the count budgets so only the wall clock can stop the script.
    // `m` is never reassigned (variables are immutable), so the loop body is
    // legal and the wall clock is the only possible failure.
    let mut rt = runtime_with(
        RuntimeLimits::default()
            .with_max_loop_iterations(u64::MAX)
            .with_max_steps(u64::MAX)
            .with_max_wall_clock(Duration::from_nanos(1)),
    );
    let err = rt.run("m = 1\nwhile true { [1, 2, 3] }").unwrap_err();
    assert_budget_error(err, "wall-clock limit exceeded");
}

#[test]
fn normal_recursion_and_loops_still_work() {
    // Default limits must not break the existing language contract.
    let mut rt = runtime_with(RuntimeLimits::default());
    let out = rt
        .run("fn fact(n) { if n <= 1 { 1 } else { n * fact(n - 1) } }\nfact(10)")
        .unwrap();
    assert_eq!(out, Value::Int(3_628_800));

    let out = rt.run("[1, 2, 3, 4].map { |n| n * 2 }").unwrap();
    assert_eq!(
        out,
        Value::Array(vec![
            Value::Int(2),
            Value::Int(4),
            Value::Int(6),
            Value::Int(8)
        ])
    );
    assert!(rt.usage().loop_iterations >= 4);
}

#[test]
fn usage_is_observable_after_a_successful_run() {
    let mut rt = runtime_with(RuntimeLimits::default());
    rt.run("x = [1, 2, 3]\nx.each { |n| n }").unwrap();
    let usage = rt.usage();
    // 2 top-level statements + one `n` statement per `each` iteration.
    assert_eq!(usage.steps, 5);
    assert_eq!(usage.loop_iterations, 3);
    assert_eq!(usage.max_call_depth, 1);
    assert!(usage.max_value_depth >= 1);
    // finish_execution records wall time; usage() must not zero it afterward.
    assert!(
        !usage.elapsed.is_zero(),
        "post-run elapsed should keep the measured duration, got {:?}",
        usage.elapsed
    );
}

#[test]
fn usage_elapsed_survives_error_and_clears_on_reset() {
    let mut rt = runtime_with(RuntimeLimits::default().with_max_steps(1));
    let err = rt.run("a = 1\nb = 2").unwrap_err();
    assert_budget_error(err, "step limit exceeded");
    let after_error = rt.usage();
    assert!(
        !after_error.elapsed.is_zero(),
        "error-path elapsed should keep the measured duration, got {:?}",
        after_error.elapsed
    );

    rt.reset_usage();
    assert_eq!(
        rt.usage().elapsed,
        Duration::ZERO,
        "explicit reset must return elapsed to zero"
    );
}

#[test]
fn deep_value_nesting_is_a_controlled_error() {
    // Build a value deeper than the configured limit without a huge source.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_value_depth(4));
    let err = rt.run("[[[[[[[1]]]]]]]").unwrap_err();
    assert_budget_error(err, "value nesting limit exceeded");
}

#[test]
fn deep_parser_nesting_is_a_controlled_error() {
    let mut rt = runtime_with(RuntimeLimits::default().with_max_parser_depth(8));
    let src = format!("{}1{}", "(".repeat(64), ")".repeat(64));
    let err = rt.run(&src).unwrap_err();
    let text = format!("{err}");
    assert!(
        text.contains("parser nesting limit exceeded") || text.contains("token limit exceeded"),
        "{text:?}"
    );
    let ferr = err.downcast_ref::<FlareError>().expect("typed error");
    assert_eq!(ferr.kind, ErrorKind::Parse, "{text:?}");
}

#[test]
fn deep_unary_nesting_does_not_overflow_the_stack() {
    let src = format!("{}1", "!".repeat(5_000));
    let err = flare::run_script(&src).unwrap_err();
    let text = format!("{err}");
    assert!(text.contains("parser nesting limit exceeded"), "{text:?}");
}

#[test]
fn deep_else_if_chain_does_not_overflow_the_stack() {
    let mut src = String::from("x = 1\n");
    src.push_str("if x == 0 { 0 } else ");
    for _ in 0..5_000 {
        src.push_str("if x == 0 { 0 } else ");
    }
    src.push_str("{ 1 }");
    let err = flare::run_script(&src).unwrap_err();
    let text = format!("{err}");
    assert!(text.contains("parser nesting limit exceeded"), "{text:?}");
}

#[test]
fn query_result_materialization_is_bounded() {
    let setup: String = (0..50)
        .map(|i| format!("set(\"users/q{i}\", {{n: {i}}})"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut rt = runtime_with(RuntimeLimits::default().with_max_query_results(10));
    let err = rt
        .run(&format!("{setup}\ncol(\"users\").get()"))
        .unwrap_err();
    assert_budget_error(err, "query result limit exceeded");
    assert_eq!(rt.usage().max_query_results, 10);
}

#[test]
fn query_limit_still_wins_when_under_the_materialization_budget() {
    let setup: String = (0..20)
        .map(|i| format!("set(\"users/l{i}\", {{n: {i}}})"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut rt = runtime_with(RuntimeLimits::default().with_max_query_results(100));
    let out = rt
        .run(&format!("{setup}\ncol(\"users\").limit(3).get().len()"))
        .unwrap();
    assert_eq!(out, Value::Int(3));
    // `usage` counts the rows the script received, not the candidates scanned.
    assert_eq!(rt.usage().query_results, 3);
}

#[test]
fn unlimited_budgets_are_an_explicit_opt_in() {
    // `unlimited()` removes every guard.  Recursion still consumes the native
    // Rust stack, so the depth here stays well inside a 2 MiB test-thread
    // stack (see `default_call_depth_is_safe_on_a_small_stack`); raising the
    // limit past that is exactly the risk the opt-in accepts.
    let mut rt = runtime_with(RuntimeLimits::unlimited());
    let out = rt
        .run("fn f(n) { if n <= 0 { 0 } else { f(n - 1) } }\nf(12)")
        .unwrap();
    assert_eq!(out, Value::Int(0));
    assert!(rt.limits().max_call_depth.is_none());
    assert!(rt.limits().max_wall_clock.is_none());
    assert_eq!(rt.usage().max_call_depth, 13);
}

#[test]
fn default_call_depth_is_safe_on_a_small_stack() {
    // Regression guard for the shipped default: recursion must stop as a
    // controlled error, not a native stack overflow, on a 2 MiB thread.
    let handle = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let mut rt = runtime_with(RuntimeLimits::default());
            let err = rt.run("fn f() { f() }\nf()").unwrap_err();
            format!("{err}")
        })
        .expect("spawn");
    let text = handle.join().expect("budget error, not a crash");
    assert!(text.contains("call depth limit exceeded"), "{text:?}");
}

#[test]
fn limits_can_be_reconfigured_on_a_live_runtime() {
    let mut rt = runtime_with(RuntimeLimits::default());
    rt.set_limits(RuntimeLimits::default().with_max_call_depth(4));
    assert_eq!(rt.limits().max_call_depth, Some(4));
    let err = rt.run("fn f() { f() }\nf()").unwrap_err();
    assert_budget_error(err, "call depth limit exceeded");
}

#[test]
fn budget_failure_rolls_back_a_batch() {
    let mut rt = runtime_with(RuntimeLimits::default().with_max_steps(3));
    let err = rt
        .run("batch { set(\"users/rb\", {x: 1})\nset(\"users/rb2\", {x: 2})\nset(\"users/rb3\", {x: 3}) }")
        .unwrap_err();
    assert_budget_error(err, "step limit exceeded");
    // Nothing from the failed batch may persist.
    let out = rt.run("get(\"users/rb\")").unwrap();
    assert_eq!(out, Value::Nil);
}

#[test]
fn budget_failure_aborts_a_transaction() {
    let mut rt = runtime_with(RuntimeLimits::default().with_max_steps(3));
    let err = rt
        .run("transaction { set(\"users/tx_b\", {x: 1})\nset(\"users/tx_b2\", {x: 2})\nset(\"users/tx_b3\", {x: 3}) }")
        .unwrap_err();
    assert_budget_error(err, "step limit exceeded");
    let out = rt.run("get(\"users/tx_b\")").unwrap();
    assert_eq!(out, Value::Nil);
}

#[test]
fn embedding_entry_points_accept_limits() {
    let limits = RuntimeLimits::default().with_max_call_depth(3);
    let err = flare::run_script_with_limits("fn f() { f() }\nf()", limits).unwrap_err();
    assert!(
        format!("{err}").contains("call depth limit exceeded"),
        "{err}"
    );

    let limits = RuntimeLimits::default().with_max_steps(1);
    let err = flare::run_script_with_firestore_and_limits(
        "a = 1\nb = 2",
        InMemoryFirestore::default(),
        limits,
    )
    .unwrap_err();
    assert!(format!("{err}").contains("step limit exceeded"), "{err}");
}

#[test]
fn value_depth_limit_is_inclusive_of_the_deepest_existing_level() {
    use flare::validate_value_limits;
    let leaf = Value::Int(1);
    let one_deep = Value::Array(vec![leaf.clone()]);
    let two_deep = Value::Array(vec![one_deep.clone()]);

    // The root is depth 0, so `[1]` puts a leaf at depth 1 and is valid at a
    // limit of 1. Only a child that actually exists may push the depth over.
    assert_eq!(validate_value_limits(&one_deep, Some(1), None).unwrap(), 1);
    assert!(validate_value_limits(&two_deep, Some(1), None)
        .unwrap_err()
        .to_string()
        .contains("value nesting limit exceeded"));
    // An empty container has no children, so it is valid even at a limit of
    // zero.
    assert_eq!(
        validate_value_limits(&Value::Array(vec![]), Some(0), None).unwrap(),
        0
    );
    assert_eq!(validate_value_limits(&leaf, Some(0), None).unwrap(), 0);
}

#[test]
fn value_node_limit_is_enforced_while_enqueuing_children() {
    use flare::validate_value_limits;
    // A backend-supplied value far wider than the budget must be rejected
    // without the traversal first enqueueing every child.
    let wide = Value::Array((0..10_000).map(Value::Int).collect());
    let err = validate_value_limits(&wide, None, Some(64)).unwrap_err();
    assert!(
        format!("{err}").contains("value node limit exceeded (max 64)"),
        "{err}"
    );
    let wide_map = Value::Map(
        (0..10_000)
            .map(|index| (format!("k{index}"), Value::Int(index)))
            .collect(),
    );
    assert!(validate_value_limits(&wide_map, None, Some(64)).is_err());
    // The root counts as one node, so a zero budget rejects even a leaf.
    assert!(validate_value_limits(&Value::Int(1), None, Some(0)).is_err());
}

#[test]
fn scalar_results_count_against_the_value_node_limit() {
    // The validator treats every root as one node, so a script that only
    // produces a scalar must still be rejected at a zero node budget.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_value_nodes(0));
    assert_budget_error(rt.run("1").unwrap_err(), "value node limit exceeded");
    // A composite value is rejected for the same reason.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_value_nodes(0));
    assert_budget_error(rt.run("[1]").unwrap_err(), "value node limit exceeded");
}

#[test]
fn external_asts_are_depth_checked_before_evaluation() {
    use flare::ast::{Expr, ExprKind, Stmt, UnOp};
    use flare::Span;

    // An embedder can hand the public API an AST it built itself, so the
    // parser-depth budget has to hold for ASTs that never went through the
    // parser. A unary chain far past the default depth of 128 would otherwise
    // recurse through `eval_expr` until the thread stack is gone.
    let mut expr = Expr::new(ExprKind::Int(1), Span::new(1, 1));
    for _ in 0..5_000 {
        expr = Expr::new(
            ExprKind::Unary {
                op: UnOp::Neg,
                expr: Box::new(expr),
            },
            Span::new(1, 1),
        );
    }
    let stmt = Stmt::Expr(expr);
    let mut rt = runtime_with(RuntimeLimits::default());
    let err = rt.eval_program(std::slice::from_ref(&stmt)).unwrap_err();
    // The external-AST guard reuses the parser's own message and kind, so an
    // embedder sees the same error whether the AST came from `parse` or from
    // its own code.
    assert_budget_error_kind(err, ErrorKind::Parse, "parser nesting limit exceeded");
    // Leaking the statement keeps the recursive `Box` drop of a 5,000-deep AST
    // out of the test: that is a property of nested boxes in Rust, not of the
    // guard under test, and it would fail for the wrong reason.
    std::mem::forget(stmt);
}

/// A backend whose `apply` sleeps past the wall-clock budget and then
/// succeeds, so a post-write deadline check would report a persistent write as
/// a timeout.
struct SlowSuccessfulWrite {
    stored: std::collections::BTreeMap<String, Value>,
}

impl SlowSuccessfulWrite {
    fn new() -> Self {
        Self {
            stored: std::collections::BTreeMap::new(),
        }
    }
}

impl Firestore for SlowSuccessfulWrite {
    fn get(&self, path: &str) -> Result<Option<Value>, Box<dyn std::error::Error>> {
        Ok(self.stored.get(path).cloned())
    }

    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn std::error::Error>> {
        std::thread::sleep(Duration::from_millis(30));
        for op in writes {
            match op {
                WriteOp::Set { path, data, .. } => {
                    self.stored.insert(path, Value::Map(data));
                }
                WriteOp::Update { path, data, .. } => {
                    self.stored.insert(path, Value::Map(data));
                }
                WriteOp::Delete { path } => {
                    self.stored.remove(&path);
                }
            }
        }
        Ok(())
    }

    fn run_query(&self, _query: &QueryRef) -> Result<QueryCandidates, Box<dyn std::error::Error>> {
        Ok(vec![])
    }

    fn begin_transaction(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        Err("transactions are not used by this test".into())
    }

    fn transaction_get(&self, _path: &str) -> Result<Option<Value>, Box<dyn std::error::Error>> {
        Err("transactions are not used by this test".into())
    }

    fn commit_transaction(
        &mut self,
        _writes: Vec<WriteOp>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        Err("transactions are not used by this test".into())
    }

    fn abort_transaction(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        Ok(())
    }
}

#[test]
fn a_successful_write_is_never_reported_as_a_timeout() {
    // The backend does not support a deadline, so the wall-clock budget can
    // only be checked before the call. Reporting a timeout after a write that
    // already persisted would make a retry apply `increment()` twice, so the
    // result of a completed write is returned as-is.
    let limits = RuntimeLimits::default().with_max_wall_clock(Duration::from_millis(10));
    let mut rt = Runtime::with_limits(SlowSuccessfulWrite::new(), limits);
    // The write sleeps 30ms, so the budget is long expired by the time the
    // backend returns success. The run must still report success; the write is
    // already persistent, and a timeout here would invite a retry that applies
    // `increment()` twice.
    rt.run("set(\"users/slow\", {visits: increment(1)})")
        .unwrap();
}

#[test]
fn a_transaction_that_outruns_its_budget_is_aborted_before_commit() {
    // The block finishes, but the final pre-commit check crosses the budget.
    // The open transaction has to be aborted, or the next transaction on the
    // same runtime fails with "already in transaction".
    struct SlowBegin {
        inner: InMemoryFirestore,
    }

    impl Firestore for SlowBegin {
        fn get(&self, path: &str) -> Result<Option<Value>, Box<dyn std::error::Error>> {
            self.inner.get(path)
        }
        fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn std::error::Error>> {
            self.inner.apply(writes)
        }
        fn run_query(
            &self,
            query: &QueryRef,
        ) -> Result<QueryCandidates, Box<dyn std::error::Error>> {
            self.inner.run_query(query)
        }
        fn run_query_page(
            &self,
            query: &QueryRef,
        ) -> Result<QueryCandidates, Box<dyn std::error::Error>> {
            self.inner.run_query_page(query)
        }
        fn count_query(&self, query: &QueryRef) -> Result<i64, Box<dyn std::error::Error>> {
            self.inner.count_query(query)
        }
        fn begin_transaction(&mut self) -> Result<(), Box<dyn std::error::Error>> {
            self.inner.begin_transaction()?;
            // A slow `begin_transaction` is the documented reason the
            // post-begin check has to abort rather than just return.
            std::thread::sleep(Duration::from_millis(20));
            Ok(())
        }
        fn transaction_get(&self, path: &str) -> Result<Option<Value>, Box<dyn std::error::Error>> {
            self.inner.transaction_get(path)
        }
        fn commit_transaction(
            &mut self,
            writes: Vec<WriteOp>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            self.inner.commit_transaction(writes)
        }
        fn abort_transaction(&mut self) -> Result<(), Box<dyn std::error::Error>> {
            self.inner.abort_transaction()
        }
    }

    let limits = RuntimeLimits::default().with_max_wall_clock(Duration::from_millis(5));
    let mut rt = Runtime::with_limits(
        SlowBegin {
            inner: InMemoryFirestore::default(),
        },
        limits,
    );
    assert_budget_error(
        rt.run("transaction { set(\"users/tx_slow\", {x: 1}) }")
            .unwrap_err(),
        "wall-clock limit exceeded",
    );
    // Same runtime, budget restored: a left-behind transaction would make the
    // next one fail with "already in transaction", and the write from the
    // aborted transaction must not have persisted.
    rt.set_limits(RuntimeLimits::default());
    rt.run("transaction { set(\"users/tx_ok\", {x: 1}) }")
        .unwrap();
    assert_eq!(
        rt.run("get(\"users/tx_slow\")").unwrap(),
        Value::Nil,
        "the aborted transaction must not persist"
    );
}

#[test]
fn string_size_budget_enforces_limit_on_concat_and_interpolation() {
    let limits = RuntimeLimits::default().with_max_string_bytes(10);
    let mut rt = runtime_with(limits);

    // Concat exceeding limit
    let err = rt.run("\"hello \" + \"world!\"").unwrap_err();
    assert_budget_error(err, "string size limit exceeded");

    // Concat within limit
    let out = rt.run("\"hello\" + \"!\"").unwrap();
    assert_eq!(out, Value::Str("hello!".to_string()));

    // Interpolation exceeding limit
    let err = rt.run("x = \"world\"\n\"hello #{x}!\"").unwrap_err();
    assert_budget_error(err, "string size limit exceeded");

    // Container holding large string
    let err = rt.run("[\"a\" + \"b\" + \"c\" + \"d\" + \"e\" + \"f\" + \"g\" + \"h\" + \"i\" + \"j\" + \"k\"]").unwrap_err();
    assert_budget_error(err, "string size limit exceeded");

    // to_s / inspect exceeding limit
    let err = rt.run("[1, 2, 3, 4, 5, 6].to_s()").unwrap_err();
    assert_budget_error(err, "string size limit exceeded");
    let err = rt.run("inspect([1, 2, 3, 4, 5, 6])").unwrap_err();
    assert_budget_error(err, "string size limit exceeded");
}

#[test]
fn bytes_size_budget_enforces_limit_on_bytes_and_storage() {
    let limits = RuntimeLimits::default().with_max_bytes_size(5);
    let mut rt = runtime_with(limits);

    // bytes(...) exceeding limit
    let err = rt.run("bytes([1, 2, 3, 4, 5, 6])").unwrap_err();
    assert_budget_error(err, "bytes size limit exceeded");

    // bytes(...) within limit
    let out = rt.run("bytes([1, 2, 3, 4, 5])").unwrap();
    assert_eq!(out, Value::Bytes(vec![1, 2, 3, 4, 5]));

    // storage_download exceeding limit
    let mut storage_rt = Runtime::new_unlimited(InMemoryFirestore::default());
    storage_rt
        .run("storage_upload(\"test.bin\", bytes([1, 2, 3, 4, 5, 6]))")
        .unwrap();

    storage_rt.set_limits(RuntimeLimits::default().with_max_bytes_size(4));
    let err = storage_rt
        .run("storage_download(\"test.bin\")")
        .unwrap_err();
    assert_budget_error(err, "bytes size limit exceeded");
}

#[test]
fn validate_value_limits_with_sizes_checks_bounds() {
    use flare::validate_value_limits_with_sizes;

    let leaf_str = Value::Str("hello world".to_string());
    assert!(validate_value_limits_with_sizes(&leaf_str, None, None, Some(5), None).is_err());
    assert!(validate_value_limits_with_sizes(&leaf_str, None, None, Some(20), None).is_ok());

    let leaf_bytes = Value::Bytes(vec![0; 10]);
    assert!(validate_value_limits_with_sizes(&leaf_bytes, None, None, None, Some(5)).is_err());
    assert!(validate_value_limits_with_sizes(&leaf_bytes, None, None, None, Some(20)).is_ok());

    let nested = Value::Array(vec![Value::Str("toolarge".to_string())]);
    assert!(validate_value_limits_with_sizes(&nested, None, None, Some(4), None).is_err());
}

#[test]
fn array_concatenation_respects_value_node_budget() {
    let limits = RuntimeLimits::default().with_max_value_nodes(4);
    let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let err = rt.run("[1, 2] + [3, 4]").unwrap_err();
    assert_budget_error(err, "value node limit exceeded");
}

#[test]
fn nested_array_concatenation_respects_value_node_budget() {
    let limits = RuntimeLimits::default().with_max_value_nodes(6);
    let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let err = rt.run("[[1, 2]] + [[3, 4]]").unwrap_err();
    assert_budget_error(err, "value node limit exceeded");
}

#[test]
fn array_concatenation_respects_value_depth_budget() {
    let limits = RuntimeLimits::default().with_max_value_depth(1);
    let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let err = rt.run("[[1]] + []").unwrap_err();
    assert_budget_error(err, "value nesting limit exceeded");
}

#[test]
fn extended_array_methods_charge_loop_iterations() {
    let items: Vec<String> = (0..50).rev().map(|i| i.to_string()).collect();
    let src = format!("[{}].sort()", items.join(","));
    let mut rt = runtime_with(RuntimeLimits::default().with_max_loop_iterations(5));
    let err = rt.run(&src).unwrap_err();
    assert_budget_error(err, "loop iteration limit exceeded");

    let src = format!("[{}].sort_by {{ |x| x }}", items.join(","));
    let mut rt = runtime_with(RuntimeLimits::default().with_max_loop_iterations(5));
    let err = rt.run(&src).unwrap_err();
    assert_budget_error(err, "loop iteration limit exceeded");

    let src = format!("[{}].uniq()", items.join(","));
    let mut rt = runtime_with(RuntimeLimits::default().with_max_loop_iterations(5));
    let err = rt.run(&src).unwrap_err();
    assert_budget_error(err, "loop iteration limit exceeded");

    let src = format!("[{}].flatten()", items.join(","));
    let mut rt = runtime_with(RuntimeLimits::default().with_max_loop_iterations(5));
    let err = rt.run(&src).unwrap_err();
    assert_budget_error(err, "loop iteration limit exceeded");
}

#[test]
fn default_value_byte_budget_is_finite_and_covers_one_max_payload() {
    let limits = RuntimeLimits::default();
    assert_eq!(limits.max_value_bytes, Some(flare::DEFAULT_MAX_VALUE_BYTES));
    // The aggregate ceiling must not make the per-value byte-size budget
    // unreachable for a single legitimate payload.
    const {
        assert!(flare::DEFAULT_MAX_VALUE_BYTES >= flare::DEFAULT_MAX_BYTES_SIZE);
        assert!(flare::DEFAULT_MAX_VALUE_BYTES > flare::DEFAULT_MAX_STRING_BYTES);
    }
    assert!(RuntimeLimits::unlimited().max_value_bytes.is_none());
}

#[test]
fn value_bytes_counts_strings_bytes_and_map_keys() {
    let mut map = std::collections::BTreeMap::new();
    map.insert("key".to_string(), Value::Str("value".to_string()));
    let value = Value::Array(vec![
        Value::Str("abc".to_string()),
        Value::Bytes(vec![0; 4]),
        Value::Map(map),
        Value::Int(1),
        Value::Bool(true),
    ]);
    // "abc" (3) + Bytes(4) + map key "key" (3) + map value "value" (5).
    assert_eq!(flare::value_bytes(&value), 15);
    assert_eq!(flare::value_bytes(&Value::Int(1)), 0);
    assert_eq!(
        flare::value_bytes(&Value::ArrayUnion(vec![Value::Bytes(vec![1, 2])])),
        2
    );
}

#[test]
fn validate_value_limits_with_bytes_enforces_the_aggregate_budget() {
    use flare::validate_value_limits_with_bytes;

    let nested = Value::Array(vec![Value::Str("toolarge".to_string())]);
    assert!(validate_value_limits_with_bytes(&nested, None, None, None, None, Some(8)).is_ok());
    assert!(validate_value_limits_with_bytes(&nested, None, None, None, None, Some(7)).is_err());

    let map = Value::Map(std::collections::BTreeMap::from([(
        "key".to_string(),
        Value::Int(1),
    )]));
    assert!(validate_value_limits_with_bytes(&map, None, None, None, None, Some(3)).is_ok());
    assert!(validate_value_limits_with_bytes(&map, None, None, None, None, Some(2)).is_err());
}

#[test]
fn aggregate_byte_budget_stops_array_amplification_before_gigabytes() {
    // Mirror of issue #319's `array(b, b, ...)` / `[b, b, ...]` reproduction
    // with small numbers: `b` is 128 KiB (17 doublings), so a 1,000,000 byte
    // aggregate budget rejects the 500-element amplification after eight
    // clones instead of materializing the hundreds of MiB the unbudgeted form
    // would need. The same shape with an 8 MiB string is what allocated 4 GB.
    let args = vec!["b"; 500].join(",");
    let preamble = "b = range(1, 18).reduce(\"a\") { |acc, i| acc + acc }";
    for src in [
        format!("{preamble}\narray({args})"),
        format!("{preamble}\n[{args}]"),
    ] {
        let limits = RuntimeLimits::default().with_max_value_bytes(1_000_000);
        let mut rt = runtime_with(limits);
        let err = rt.run(&src).unwrap_err();
        assert_budget_error(err, "value byte limit exceeded (max 1000000)");
    }
}

#[test]
fn aggregate_byte_budget_is_charged_incrementally_for_map_literals() {
    let entries = (0..500)
        .map(|index| format!("k{index}: b"))
        .collect::<Vec<_>>()
        .join(",");
    let src = format!("b = range(1, 18).reduce(\"a\") {{ |acc, i| acc + acc }}\n{{{entries}}}");
    let limits = RuntimeLimits::default().with_max_value_bytes(1_000_000);
    let mut rt = runtime_with(limits);
    let err = rt.run(&src).unwrap_err();
    assert_budget_error(err, "value byte limit exceeded (max 1000000)");
}

#[test]
fn map_keys_count_toward_the_value_byte_budget() {
    // Two 4-byte keys already exceed a 7-byte aggregate budget even though
    // both values are Ints and no string size limit is involved.
    let limits = RuntimeLimits::default().with_max_value_bytes(7);
    let mut rt = runtime_with(limits);
    let err = rt.run("{\"abcd\": 1, \"efgh\": 2}").unwrap_err();
    assert_budget_error(err, "value byte limit exceeded (max 7)");

    // A tree at exactly the budget is valid.
    let out = rt.run("{\"abcd\": 1}").unwrap();
    assert_eq!(
        out,
        Value::Map(std::collections::BTreeMap::from([(
            "abcd".to_string(),
            Value::Int(1)
        )]))
    );
}

#[test]
fn normal_arrays_and_maps_still_fit_the_value_byte_budget() {
    let limits = RuntimeLimits::default().with_max_value_bytes(1_000_000);
    let mut rt = runtime_with(limits);
    let src = "b = range(1, 8).reduce(\"a\") { |acc, i| acc + acc }\n\
               [b, b, {name: \"flare\", tags: [\"a\", b]}]";
    let out = rt.run(src).unwrap();
    let b = Value::Str("a".repeat(128));
    let mut map = std::collections::BTreeMap::new();
    map.insert("name".to_string(), Value::Str("flare".to_string()));
    map.insert(
        "tags".to_string(),
        Value::Array(vec![Value::Str("a".to_string()), b.clone()]),
    );
    assert_eq!(out, Value::Array(vec![b.clone(), b, Value::Map(map)]));
}

#[test]
fn try_rescue_cannot_catch_the_aggregate_value_byte_budget() {
    let args = ["b"; 8].join(",");
    let src = format!(
        "b = range(1, 18).reduce(\"a\") {{ |acc, i| acc + acc }}\n\
         try {{ array({args}) }} rescue {{ \"rescued\" }}"
    );
    let limits = RuntimeLimits::default().with_max_value_bytes(1_000_000);
    let mut rt = runtime_with(limits);
    let err = rt.run(&src).unwrap_err();
    assert_budget_error(err, "value byte limit exceeded (max 1000000)");
}

#[test]
fn array_map_cannot_accumulate_past_the_value_byte_budget() {
    // `range` contributes no string bytes, but every block result is a clone
    // of `b`. Charging the result array as it is built stops the clone storm
    // at the budget instead of after the whole array exists.
    let src =
        "b = range(1, 18).reduce(\"a\") { |acc, i| acc + acc }\nrange(1, 100).map { |x| b }.len()";
    let limits = RuntimeLimits::default().with_max_value_bytes(1_000_000);
    let mut rt = runtime_with(limits);
    let err = rt.run(src).unwrap_err();
    assert_budget_error(err, "value byte limit exceeded (max 1000000)");
}

#[test]
fn array_sort_by_keys_cannot_accumulate_past_the_value_byte_budget() {
    // The keys are discarded after sorting, but a block that returns a clone
    // of `b` makes the runtime hold one clone per element while it builds the
    // keyed list.
    let src =
        "b = range(1, 18).reduce(\"a\") { |acc, i| acc + acc }\nrange(1, 100).sort_by { |x| b }.len()";
    let limits = RuntimeLimits::default().with_max_value_bytes(1_000_000);
    let mut rt = runtime_with(limits);
    let err = rt.run(src).unwrap_err();
    assert_budget_error(err, "value byte limit exceeded (max 1000000)");
}
