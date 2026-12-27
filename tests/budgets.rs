//! Runtime budget tests (issue #82).
//!
//! Every hostile script here must produce a controlled `FlareError` with a
//! `Runtime` kind and a source position -- never a panic, a stack overflow, or
//! a hang.

use std::collections::BTreeMap;
use std::time::Duration;

use flare::firestore::{Firestore, QueryCandidates, WriteOp};
use flare::runtime::Runtime;
use flare::value::{QueryRef, Timestamp};
use flare::{DocumentPath, ErrorKind, FlareError, InMemoryFirestore, RuntimeLimits, Value};

fn runtime_with(limits: RuntimeLimits) -> Runtime<InMemoryFirestore> {
    Runtime::with_limits(InMemoryFirestore::default(), limits)
}

#[test]
fn io_args_rechecks_cached_values_after_limits_change() {
    let mut rt = runtime_with(RuntimeLimits::default());
    rt.set_args(vec!["日本語".into()]);
    assert_eq!(rt.run("IO.args().len()").unwrap(), Value::Int(1));
    for (limits, error) in [
        (
            RuntimeLimits::default().with_max_string_bytes(8),
            "string size",
        ),
        (
            RuntimeLimits::default().with_max_value_bytes(8),
            "value byte",
        ),
        (
            RuntimeLimits::default().with_max_value_nodes(1),
            "value node",
        ),
        (
            RuntimeLimits::default().with_max_value_depth(0),
            "value nesting",
        ),
    ] {
        rt.set_limits(limits);
        assert_budget_error(
            rt.run("try { IO.args() } rescue { nil }").unwrap_err(),
            error,
        );
    }
    rt.set_limits(RuntimeLimits::default());
    assert_eq!(rt.run("IO.args()[0]").unwrap(), Value::from("日本語"));
}

fn assert_budget_error(err: Box<dyn std::error::Error>, needle: &str) {
    assert_budget_error_kind(err, ErrorKind::Budget, needle)
}

/// Every budget failure carries a position and a known kind. The kind is
/// `Budget` for evaluation-time budgets and `Parse` for the nesting budget,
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

/// Run a regression case on a thread with the 2 MiB stack the default budgets
/// are sized for (libtest and embedded hosts use small stacks).  A stack
/// overflow aborts the whole test process, so a guard regression fails the run
/// loudly instead of being swallowed; assertion panics propagate via `join`.
fn on_two_mib_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(f)
        .expect("spawn 2 MiB thread")
        .join()
        .expect("2 MiB thread panicked");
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
fn a_run_applies_the_limits_of_the_lexer() {
    let limits = RuntimeLimits::default();
    for (limits, source, error) in [
        (
            limits.with_max_source_bytes(2),
            "1+1",
            "source exceeds maximum size of 2 bytes",
        ),
        (
            limits.with_max_tokens(2),
            "1 + 1",
            "token limit exceeded (max 2)",
        ),
        (
            limits.with_max_interpolation_depth(1),
            r##""#{"#{"x"}"}""##,
            "interpolation nesting limit exceeded (max 1)",
        ),
    ] {
        let err = runtime_with(limits).run(source).unwrap_err();
        assert!(err.to_string().contains(error), "{err}");
    }
    let mut rt = runtime_with(limits.with_max_interpolation_depth(1));
    let side_by_side = rt.run(r##""#{1}#{2}#{3}""##).unwrap();
    assert_eq!(side_by_side, Value::from("123"));
}

#[test]
fn the_wall_clock_alone_stops_an_endless_loop() {
    let limits = RuntimeLimits::unlimited().with_max_wall_clock(Duration::from_millis(20));
    for source in ["while true { }", "9223372036854775807.times { }"] {
        let err = runtime_with(limits).run(source).unwrap_err();
        assert_budget_error(err, "wall-clock limit exceeded");
    }
}

#[test]
fn wall_clock_budget_is_checked_inside_blocks_and_no_arg_methods() {
    // Issue #411: before the fix, the wall-clock budget was only consulted
    // every 1024 steps / loop iterations, so an expensive no-arg method call
    // inside a block could run for seconds past a short budget. The check must
    // trigger within a small constant factor of the budget.
    let budget = Duration::from_millis(50);
    let mut rt = runtime_with(RuntimeLimits::default().with_max_wall_clock(budget));
    let src = r#"
g = range(0, 20000).map { |i| {id: i, name: "user"} }
range(0, 300).each { |_| g.inspect() }
"#;
    let err = rt.run(src).unwrap_err();
    assert_budget_error(err, "wall-clock limit exceeded");
    let elapsed = rt.usage().elapsed;
    assert!(
        elapsed < budget * 8,
        "elapsed {elapsed:?} exceeded 8x budget {budget:?}"
    );
}

#[test]
fn inspect_stops_when_the_output_exceeds_the_string_budget() {
    // Issue #412: `inspect` used to materialise the entire inflated
    // representation before measuring it, so a value within the value-byte
    // budget could blow up to gigabytes once control characters were escaped
    // as `\u{XXXX}`.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_string_bytes(1024));
    let src = r#"u = JSON.parse("\"\\u0001\"")
a = u + u + u + u + u + u + u + u + u + u + u + u + u + u + u + u
b = a + a + a + a + a + a + a + a + a + a + a + a + a + a + a + a
c = b + b + b + b + b + b + b + b
inspect(c)"#;
    assert_budget_error(rt.run(src).unwrap_err(), "string size limit exceeded");
}

#[test]
fn to_s_stops_when_the_output_exceeds_the_string_budget() {
    let mut rt = runtime_with(RuntimeLimits::default().with_max_string_bytes(1024));
    let src = r#"u = JSON.parse("\"\\u0001\"")
a = u + u + u + u + u + u + u + u + u + u + u + u + u + u + u + u
b = a + a + a + a + a + a + a + a + a + a + a + a + a + a + a + a
c = b + b + b + b + b + b + b + b
to_s([c])"#;
    assert_budget_error(rt.run(src).unwrap_err(), "string size limit exceeded");
}

#[test]
fn interpolation_stops_when_the_output_exceeds_the_string_budget() {
    let mut rt = runtime_with(RuntimeLimits::default().with_max_string_bytes(1024));
    let src = r##"u = JSON.parse("\"\\u0001\"")
a = u + u + u + u + u + u + u + u + u + u + u + u + u + u + u + u
b = a + a + a + a + a + a + a + a + a + a + a + a + a + a + a + a
c = b + b + b + b + b + b + b + b
"#{[c]}""##;
    assert_budget_error(rt.run(src).unwrap_err(), "string size limit exceeded");
}

#[test]
fn raise_of_an_oversized_value_is_a_non_rescuable_budget_error() {
    // `raise` used to stringify its argument without any ceiling, so a value
    // that fit the value-byte budget could emit a half-gigabyte error. The
    // budget error bypasses try / rescue so the runtime can still halt.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_string_bytes(1024));
    let src = r#"u = JSON.parse("\"\\u0001\"")
a = u + u + u + u + u + u + u + u + u + u + u + u + u + u + u + u
b = a + a + a + a + a + a + a + a + a + a + a + a + a + a + a + a
c = b + b + b + b + b + b + b + b
try { raise([c]) } rescue |e| { e }"#;
    assert_budget_error(rt.run(src).unwrap_err(), "string size limit exceeded");
}

#[test]
fn indexing_a_large_array_in_a_loop_scales_linearly() {
    // Issue #410: `xs[i]` inside a loop used to deep-clone the whole `xs`
    // on every read and re-walk the clone, making the loop quadratic. The
    // 10,000-row scan is the documented query-result ceiling and must now
    // finish under the default limits.
    let mut rt = runtime_with(RuntimeLimits::default());
    let out = rt
        .run("x = range(10000)\nrange(10000).map { |i| x[i] }.len()")
        .unwrap();
    assert_eq!(out, Value::Int(10_000));

    // Doubling the input must not blow up super-linearly. Compare total
    // evaluator steps for N and 2N instead of wall-clock to keep the test
    // deterministic.
    let mut rt = runtime_with(RuntimeLimits::default());
    rt.run("x = range(500)\nrange(500).each { |i| x[i] }")
        .unwrap();
    let steps_n = rt.usage().steps;
    let mut rt = runtime_with(RuntimeLimits::default());
    rt.run("x = range(1000)\nrange(1000).each { |i| x[i] }")
        .unwrap();
    let steps_2n = rt.usage().steps;
    assert!(
        steps_2n < steps_n * 3,
        "steps grew super-linearly: N={steps_n}, 2N={steps_2n}"
    );
}

#[test]
fn field_access_on_a_variable_clones_only_the_field() {
    // Companion to #410: `xs[i].id` inside a loop must not deep-clone the
    // whole array of maps before reading one field. The 2000-row map scan
    // used to take 4 seconds; with the Var-borrow fast path it finishes
    // under the default budgets.
    let mut rt = runtime_with(RuntimeLimits::default());
    let out = rt
        .run(
            "xs = range(0, 2000).map { |i| {id: i, name: \"user\"} }\n\
             range(0, 2000).map { |i| xs[i].id }.len()",
        )
        .unwrap();
    assert_eq!(out, Value::Int(2000));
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
        Value::from(vec![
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
fn default_parser_depth_keeps_95_nested_parentheses_safe_on_a_2_mib_stack() {
    // Regression for #318: with the old default of 128, 95 nested
    // parentheses (a legal input) exhausted a 2 MiB stack before the parser
    // could report its limit. Reaching the guard, not success, is the expected
    // outcome now; either way the process must survive with a positioned
    // parse error.
    on_two_mib_stack(|| {
        let src = format!("{}1{}", "(".repeat(95), ")".repeat(95));
        let err = flare::run_script(&src).unwrap_err();
        let ferr = err.downcast_ref::<FlareError>().expect("typed error");
        assert_eq!(ferr.kind, ErrorKind::Parse, "{ferr:?}");
        assert!(ferr.span.is_some(), "expected a positioned error: {ferr:?}");
        assert!(
            ferr.message.contains("parser nesting limit exceeded"),
            "{ferr:?}"
        );
    });
}

#[test]
fn default_parser_depth_boundary_holds_on_a_2_mib_stack() {
    // Whatever the shipped default is, it must be accepted on a 2 MiB stack
    // and one level beyond it must be a normal error. This keeps the measured
    // default and the implementation coherent.
    on_two_mib_stack(|| {
        let max = RuntimeLimits::default()
            .max_parser_depth
            .expect("the default parser depth is finite");
        let accepted = format!("{}1{}", "(".repeat(max), ")".repeat(max));
        assert_eq!(
            flare::run_script(&accepted).unwrap(),
            Value::Int(1),
            "{max} nested parentheses should be accepted"
        );
        let rejected = format!("{}1{}", "(".repeat(max + 1), ")".repeat(max + 1));
        let err = flare::run_script(&rejected).unwrap_err();
        assert!(
            format!("{err}").contains("parser nesting limit exceeded"),
            "{err}"
        );
    });
}

#[test]
fn rejected_deep_postfix_chain_does_not_abort_on_a_2_mib_stack() {
    // Regression for #318: the chain used to be parsed into a ~50,000-deep
    // AST, rejected by the post-parse depth walk, and then dropped
    // recursively while unwinding, which aborted a 2 MiB stack. The parser
    // must reject it while parsing, at the offending token rather than EOF.
    on_two_mib_stack(|| {
        let src = format!("x = 1\nx{}", ".a".repeat(49_900));
        let err = flare::run_script(&src).unwrap_err();
        let ferr = err.downcast_ref::<FlareError>().expect("typed error");
        assert_eq!(ferr.kind, ErrorKind::Parse, "{ferr:?}");
        let span = ferr.span.expect("positioned error");
        assert_eq!(span.line, 2, "error should point at the chain: {ferr:?}");
        assert!(
            ferr.message.contains("parser nesting limit exceeded"),
            "{ferr:?}"
        );
    });
}

#[test]
fn rejected_deep_binary_chain_does_not_abort_on_a_2_mib_stack() {
    // The same failure mode exists for every iterative left-associative loop;
    // cover the binary-operator one as well.
    on_two_mib_stack(|| {
        let src = format!("x = 1{}", "+1".repeat(30_000));
        let err = flare::run_script(&src).unwrap_err();
        let ferr = err.downcast_ref::<FlareError>().expect("typed error");
        assert_eq!(ferr.kind, ErrorKind::Parse, "{ferr:?}");
        assert!(ferr.span.is_some(), "expected a positioned error: {ferr:?}");
        assert!(
            ferr.message.contains("parser nesting limit exceeded"),
            "{ferr:?}"
        );
    });
}

#[test]
fn raised_parser_depth_stays_safe_on_a_2_mib_stack() {
    // Issue #417: raising the parser-depth budget alone used to abort the
    // process with a stack overflow before the budget could fire. The
    // parser's depth-entry helper now runs the same native-stack red-zone
    // check as the evaluator, so a 400-deep array literal with a 10_000
    // budget on a 2 MiB thread stops with a positioned error instead.
    on_two_mib_stack(|| {
        let src = format!("{}1{}", "[".repeat(400), "]".repeat(400));
        let mut rt = runtime_with(RuntimeLimits::default().with_max_parser_depth(10_000));
        let err = rt.run(&src).unwrap_err();
        let ferr = err.downcast_ref::<FlareError>().expect("typed error");
        assert_eq!(ferr.kind, ErrorKind::Parse, "{ferr:?}");
        assert!(ferr.span.is_some(), "positioned error: {ferr:?}");
        assert!(
            ferr.message.contains("native stack limit exceeded"),
            "{ferr:?}"
        );
    });
}

#[test]
fn chain_nesting_is_released_between_sibling_expressions() {
    // Each array item holds a chain of 20 links, well under the default of 32.
    // If a completed chain did not return its nesting charges, the later
    // siblings would inherit them and be rejected incorrectly.
    for link in [" + 1", " * 1", " && 1", " || 1", ".a", "[0]", "()"] {
        let item = format!("x{}", link.repeat(20));
        let items = vec![item; 4].join(", ");
        flare::run_script(&format!("fn unused(x) {{ [{items}] }}")).expect(link);
    }
}

#[test]
fn deep_unary_nesting_does_not_overflow_the_stack() {
    let src = format!("{}1", "!".repeat(5_000));
    let err = flare::run_script(&src).unwrap_err();
    let text = format!("{err}");
    assert!(text.contains("parser nesting limit exceeded"), "{text:?}");
}

#[test]
fn flat_chain_depth_errors_point_at_the_offending_expression() {
    // The iterative postfix/binary loops charge the depth budget while
    // parsing (issue #318), so flat chains are rejected before the post-parse
    // walk. The reported position must point into the chain, never at EOF.
    let mut rt1 = runtime_with(RuntimeLimits::default().with_max_parser_depth(4));
    let err = rt1.run("1 + 1 + 1 + 1 + 1 + 1").unwrap_err();
    let ferr = err.downcast_ref::<FlareError>().expect("typed error");
    assert_eq!(ferr.kind, ErrorKind::Parse, "{ferr}");
    assert_eq!(ferr.message, "parser nesting limit exceeded (max 4)");
    assert_ne!(
        ferr.span,
        Some(flare::Span::new(1, 22)),
        "must not point at EOF"
    );
    assert_eq!(ferr.span, Some(flare::Span::new(1, 19)), "{ferr}");

    let mut rt2 = runtime_with(RuntimeLimits::default().with_max_parser_depth(4));
    let err = rt2.run("m.a.a.a.a.a").unwrap_err();
    let ferr = err.downcast_ref::<FlareError>().expect("typed error");
    assert_eq!(ferr.kind, ErrorKind::Parse, "{ferr}");
    assert_eq!(ferr.message, "parser nesting limit exceeded (max 4)");
    assert_eq!(ferr.span, Some(flare::Span::new(1, 10)), "{ferr}");
}

#[test]
fn nested_def_depth_errors_point_at_the_offending_statement() {
    // Nested brace blocks are charged during parsing (issue #316), so this
    // input now trips the parse-time guard before the post-parse statement
    // walk. Either path must report a positioned error, never EOF.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_parser_depth(3));
    let source = "def a() {\ndef b() {\ndef c() { 1 }\n}\n}\n1";
    let err = rt.run(source).unwrap_err();
    let ferr = err.downcast_ref::<FlareError>().expect("typed error");
    assert_eq!(ferr.kind, ErrorKind::Parse, "{ferr}");
    assert_eq!(ferr.message, "parser nesting limit exceeded (max 3)");
    assert_eq!(ferr.span, Some(flare::Span::new(2, 7)), "{ferr}");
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
fn an_else_if_chain_that_can_be_parsed_does_not_overflow_the_stack_later() {
    // A level costs the parser less here than in any other construct, so what
    // comes after the parser has to do with even less.
    let run = || {
        let limits = RuntimeLimits::default()
            .with_max_parser_depth(100_000)
            .with_max_tokens(1_000_000);
        for levels in (1_000..20_000).step_by(100) {
            let source = "if false { 1 } else ".repeat(levels) + "{ 1 }";
            let err = runtime_with(limits).run(&source).unwrap_err();
            if err.to_string().contains("native stack limit exceeded") {
                break;
            }
            assert_budget_error(err, "evaluation nesting limit exceeded");
        }
    };
    let thread = std::thread::Builder::new().stack_size(8 << 20).spawn(run);
    thread.unwrap().join().unwrap();
}

#[test]
fn deep_if_chain_does_not_overflow_the_stack() {
    // Issue #316: a ~1.4 KB `if if if ...` chain overflowed the native stack
    // because the condition expression did not enter the parser-depth guard.
    // The budget is tightened here because libtest threads have a smaller
    // stack than the CLI's main thread; the default-depth path is covered by
    // `tests/cli.rs`.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_parser_depth(8));
    let src = format!("{}true {}", "if ".repeat(350), "{1} ".repeat(350));
    let err = rt.run(&src).unwrap_err();
    assert_budget_error_kind(err, ErrorKind::Parse, "parser nesting limit exceeded");
}

#[test]
fn deep_while_chain_does_not_overflow_the_stack() {
    let mut rt = runtime_with(RuntimeLimits::default().with_max_parser_depth(8));
    let src = format!("{}true {}", "while ".repeat(350), "{1} ".repeat(350));
    let err = rt.run(&src).unwrap_err();
    assert_budget_error_kind(err, ErrorKind::Parse, "parser nesting limit exceeded");
}

#[test]
fn deep_bare_call_chain_does_not_overflow_the_stack() {
    // Issue #316: paren-less arguments (`f f f ... 1`) recursed through
    // `parse_args` without any depth accounting.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_parser_depth(8));
    let src = format!("{}1", "f ".repeat(400));
    let err = rt.run(&src).unwrap_err();
    assert_budget_error_kind(err, ErrorKind::Parse, "parser nesting limit exceeded");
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
fn query_first_materializes_only_one_row() {
    let mut rt = runtime_with(RuntimeLimits::default());
    let out = rt
        .run(
            r#"set("orders/a", {n: 1})
set("orders/b", {n: 2})
col("orders").limit(2).first().n"#,
        )
        .unwrap();
    assert_eq!(out, Value::Int(1));
    assert_eq!(rt.usage().query_results, 1);
}

#[test]
fn query_first_counts_later_candidates_without_an_order_field() {
    let mut rt = runtime_with(RuntimeLimits::default().with_max_query_results(1));
    let err = rt
        .run(
            r#"set("orders/a", {rank: 1})
set("orders/b", {n: 2})
col("orders").order_by("rank").first()"#,
        )
        .unwrap_err();
    assert_budget_error(err, "query result limit exceeded");
    assert_eq!(rt.usage().query_results, 0);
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
fn expression_nesting_inside_a_call_is_a_controlled_error_on_a_small_stack() {
    // Issue #317: a call body that nests four array literals used to overflow
    // the native stack before the call-depth budget fired. On a 2 MiB thread
    // (std/tokio worker default) the evaluation-nesting budget must stop it
    // with an ordinary positioned error instead of aborting the process.
    let handle = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let mut rt = runtime_with(RuntimeLimits::default());
            let src = "fn f(n) { if n <= 0 { 0 } else { [[[[f(n - 1)]]]] } }\nf(40)";
            let err = rt.run(src).unwrap_err();
            (format!("{err}"), rt.usage().max_eval_depth)
        })
        .expect("spawn");
    let (text, max_eval_depth) = handle.join().expect("budget error, not a crash");
    assert!(
        text.contains("evaluation nesting limit exceeded"),
        "{text:?}"
    );
    assert!(
        text.starts_with("1:"),
        "error must carry a position: {text:?}"
    );
    assert_eq!(
        max_eval_depth,
        RuntimeLimits::default().max_eval_depth.unwrap(),
        "the guard should stop exactly at the configured ceiling"
    );
}

/// Recurse on a 2 MiB thread with depth budgets that stack cannot hold, so
/// only the direct remaining-stack check can stop the script. It does as long
/// as there is one of the two budgets.
fn assert_native_stack_check_stops(src: &str) {
    let src = src.to_string();
    on_two_mib_stack(move || {
        let both = RuntimeLimits::default()
            .with_max_call_depth(1_000_000)
            .with_max_eval_depth(1_000_000);
        let [mut calls, mut expressions] = [both; 2];
        calls.max_eval_depth = None;
        expressions.max_call_depth = None;
        for limits in [both, calls, expressions] {
            let err = runtime_with(limits).run(&src).unwrap_err();
            assert!(
                err.to_string().starts_with("1:"),
                "error must carry a position: {err}"
            );
            assert_budget_error(err, "native stack limit exceeded");
        }
    });
}

#[test]
fn block_builtin_recursion_hits_the_native_stack_budget_on_a_small_stack() {
    // Block-invoking builtins, method dispatch, and contract validation add
    // native frames that the flat depth counters cannot see.
    assert_native_stack_check_stops(
        "fn f(n) { if n <= 0 { 0 } else { [1].each { |x| [1].map { |y| [1].map { |z| try { -(-(-f(n - 1))) } rescue { 0 } } } } } }\nf(100000)",
    );
}

#[test]
fn mixed_interpolation_recursion_hits_the_native_stack_budget_on_a_small_stack() {
    assert_native_stack_check_stops(
        "fn f(n) { if n <= 0 { 0 } else { [\"#{try { [1].map { |x| [1].map { |y| [1].map { |z| [f(n - 1)] } } } } rescue { 0 }}\"] } }\nf(100000)",
    );
}

/// `depth` levels around a `0`, in the ways JSON and YAML can nest.
fn nested(depth: usize) -> [(&'static str, String); 7] {
    let around = |open: [&str; 2], close: [&str; 2]| {
        let open: String = (0..depth).map(|level| open[level % 2]).collect();
        let close: String = (0..depth).rev().map(|level| close[level % 2]).collect();
        format!("{open}0{close}")
    };
    let arrays = around(["[", "["], ["]", "]"]);
    let maps = around([r#"{"a":"#, r#"{"a":"#], ["}", "}"]);
    let mixed = around(["[", r#"{"a":"#], ["]", "}"]);
    [
        ("JSON", arrays.clone()),
        ("JSON", maps.clone()),
        ("JSON", mixed.clone()),
        ("YAML", arrays),
        ("YAML", maps),
        ("YAML", mixed),
        ("YAML", around(["- ", "- "], ["", ""])),
    ]
}

#[test]
fn json_and_yaml_may_nest_as_deeply_as_a_literal() {
    let texts = [
        "0",
        "[]",
        "[[]]",
        "[[0]]",
        "[[-0, -0]]",
        "{}",
        r#"{"a": {}}"#,
        r#"{"a": [{"b": 0}]}"#,
        r#"{"a": -0}"#,
    ];
    for limit in 0..4 {
        let limits = RuntimeLimits::default().with_max_value_depth(limit);
        for text in texts {
            let literal = runtime_with(limits).run(text).is_ok();
            for codec in ["JSON", "YAML"] {
                let parsed = runtime_with(limits).run(&format!("{codec}.parse({text:?})"));
                assert_eq!(parsed.is_ok(), literal, "{codec} {text} with limit {limit}");
            }
        }
    }
}

#[test]
fn parsed_nesting_is_limited_by_the_budget_and_the_native_stack_only() {
    let parse =
        |limits, codec, text: &str| runtime_with(limits).run(&format!("{codec}.parse({text:?})"));
    let limits = RuntimeLimits::default().with_max_value_depth(300);
    on_two_mib_stack(move || {
        for (codec, text) in nested(300) {
            parse(limits, codec, &text).unwrap();
            parse(RuntimeLimits::unlimited(), codec, &text).unwrap();
        }
        for (codec, text) in nested(301) {
            let err = parse(limits, codec, &text).unwrap_err();
            assert_budget_error(err, "value nesting limit exceeded (max 300)");
        }
        for (codec, text) in nested(1_000_000) {
            let err = parse(RuntimeLimits::unlimited(), codec, &text).unwrap_err();
            assert_budget_error(err, "native stack limit exceeded");
        }
    });
}

#[test]
fn whatever_is_parsed_can_be_used_without_a_stack_overflow() {
    on_two_mib_stack(|| {
        for shape in 0..nested(0).len() {
            let run = |depth: usize, rest: &str| {
                let (codec, text) = &nested(depth)[shape];
                runtime_with(RuntimeLimits::unlimited())
                    .run(&format!("x = {codec}.parse({text:?})\n{rest}"))
            };
            let depths: Vec<usize> = (1..2_000).collect();
            let deepest = depths.partition_point(|depth| run(*depth, "x").is_ok());
            run(
                deepest,
                r##"y = x
[x == y, "#{x}", x.inspect(), JSON.generate(x), YAML.generate(x), [x, y].sort().uniq().flatten()]"##,
            )
            .unwrap();
        }
    });
}

#[test]
fn plain_recursion_still_reports_the_call_depth_budget() {
    // The evaluation budget must not pre-empt the documented call-depth error
    // for ordinary recursive functions with shallow bodies.
    let mut rt = runtime_with(RuntimeLimits::default());
    let err = rt
        .run("fn f(n) { if n <= 0 { 0 } else { f(n - 1) } }\nf(40)")
        .unwrap_err();
    assert_budget_error(err, "call depth limit exceeded (max 32)");
}

#[test]
fn deeply_nested_expressions_within_the_parser_budget_still_evaluate() {
    // An 8 MiB thread matches the documented main-thread size and keeps the
    // parser's own (issue #318) stack usage out of this evaluation-budget
    // test. The parser budget is raised explicitly because #318 lowered the
    // default to 32 while this test targets evaluation nesting; all three
    // programs are non-recursive and inside value-depth budgets.
    let handle = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let mut rt = runtime_with(RuntimeLimits::default().with_max_parser_depth(128));

            // 128 nested unary operators is the deepest expression the
            // raised parser budget accepts. Its evaluation needs 129
            // expression frames, inside the default evaluation budget.
            let out = rt.run(&format!("{}true", "!".repeat(128))).unwrap();
            assert_eq!(out, Value::Bool(true));

            // Array nesting inside the value-depth budget must still
            // evaluate; this is the construct used by the issue repro.
            let out = rt
                .run(&format!("{}1{}", "[".repeat(60), "]".repeat(60)))
                .unwrap();
            let mut expected = Value::Int(1);
            for _ in 0..60 {
                expected = Value::from(vec![expected]);
            }
            assert_eq!(out, expected);

            // Nested `if` bodies are the most expensive expression frame
            // in the evaluator; 100 levels must stay inside the budget.
            let src = format!("{}1{}", "if true { ".repeat(100), " }".repeat(100));
            assert_eq!(rt.run(&src).unwrap(), Value::Int(1));
        })
        .expect("spawn");
    handle.join().expect("deep expressions must not crash");
}

#[test]
fn evaluation_nesting_budget_is_enforced_and_uncatchable() {
    // The budget counts expression frames, so a tiny configured limit trips
    // on a non-recursive expression. `try`/`rescue` must not swallow it: a
    // budget breach has to end the run.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_eval_depth(3));
    let err = rt.run("try { !!!!!!1 } rescue { 0 }").unwrap_err();
    assert_budget_error(err, "evaluation nesting limit exceeded (max 3)");
    assert_eq!(rt.usage().max_eval_depth, 3);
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
fn a_value_may_reach_a_limit_but_not_exceed_it() {
    use RuntimeLimits as Limits;
    type With = fn(Limits, usize) -> Limits;
    let nested = Value::from(vec![Value::from(vec![Value::Int(1)])]);
    let map = Value::from(BTreeMap::from([("key".to_string(), Value::from("four"))]));
    let bytes = Value::from(vec![Value::Bytes(vec![0; 4].into())]);
    let cases: [(_, With, _, _); 6] = [
        (&nested, Limits::with_max_value_depth, 2, "value nesting"),
        (&nested, Limits::with_max_value_nodes, 3, "value node"),
        (&Value::Nil, Limits::with_max_value_nodes, 1, "value node"),
        (&map, Limits::with_max_string_bytes, 4, "string size"),
        (&map, Limits::with_max_value_bytes, 7, "value byte"),
        (&bytes, Limits::with_max_bytes_size, 4, "bytes size"),
    ];
    for (value, with_limit, used, name) in cases {
        let check = |max| with_limit(Limits::unlimited(), max).check_value(value);
        check(used).unwrap();
        let expected = format!("{name} limit exceeded (max {})", used - 1);
        assert_eq!(check(used - 1).unwrap_err().to_string(), expected);
    }
    // A container without content has no level below it.
    let flat = Limits::unlimited().with_max_value_depth(0);
    assert_eq!(flat.check_value(&Value::from(vec![])), Ok(0));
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
    // parser. A unary chain far past the default depth of 32 would otherwise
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

#[test]
fn the_parameters_of_an_external_ast_are_checked() {
    use flare::ast::{Block, CallArg, Expr, ExprKind, FuncParam, Stmt};
    use flare::Span;

    let span = Span::new(1, 1);
    let nil = Expr::new(ExprKind::Nil, span);
    let param = |name: &str, default| FuncParam {
        name: name.into(),
        default,
    };
    let function = |params: Vec<FuncParam>| Stmt::Def {
        name: "f".into(),
        params: params.into(),
        body: [].into(),
        span,
    };
    let call = ExprKind::Call {
        receiver: Some(Box::new(Expr::new(ExprKind::Array(vec![]), span))),
        name: "reduce".into(),
        args: vec![CallArg::Positional(nil.clone())],
        block: Some(Block {
            params: vec!["a".into(), "a".into()],
            body: vec![],
        }),
    };
    for (statement, expected) in [
        (
            function(vec![param("a", None), param("a", None)]),
            "duplicate function parameter: a",
        ),
        (
            function(vec![param("a", Some(nil)), param("b", None)]),
            "parameter without default cannot follow parameter with default",
        ),
        (
            Stmt::Expr(Expr::new(call, span)),
            "duplicate block parameter: a",
        ),
    ] {
        let mut rt = runtime_with(RuntimeLimits::default());
        let err = rt.eval_program(&[statement]).unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
    }
}

/// Longer than the script may take, which has to be enough for a busy computer
/// to get to the write.
const SLOW_WRITE: Duration = Duration::from_millis(250);
const LESS_THAN_A_WRITE: Duration = Duration::from_millis(200);

/// A backend whose `apply` sleeps past the wall-clock budget and then
/// succeeds, so a post-write deadline check would report a persistent write as
/// a timeout.
struct SlowSuccessfulWrite {
    stored: BTreeMap<DocumentPath, BTreeMap<String, Value>>,
}

impl SlowSuccessfulWrite {
    fn new() -> Self {
        Self {
            stored: BTreeMap::new(),
        }
    }
}

impl Firestore for SlowSuccessfulWrite {
    fn get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn std::error::Error>> {
        Ok(self.stored.get(path).cloned().map(Value::from))
    }

    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn std::error::Error>> {
        std::thread::sleep(SLOW_WRITE);
        for write in writes {
            let current = self.stored.get(write.path());
            let now = || Ok(Timestamp { seconds: 0 });
            match write.apply(current, now)? {
                Some(document) => self.stored.insert(write.path().clone(), document),
                None => self.stored.remove(write.path()),
            };
        }
        Ok(())
    }

    fn run_query(&self, _query: &QueryRef) -> Result<QueryCandidates, Box<dyn std::error::Error>> {
        Ok(vec![])
    }

    fn begin_transaction(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        Err("transactions are not used by this test".into())
    }

    fn transaction_get(
        &self,
        _path: &DocumentPath,
    ) -> Result<Option<Value>, Box<dyn std::error::Error>> {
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
    let limits = RuntimeLimits::default().with_max_wall_clock(LESS_THAN_A_WRITE);
    let mut rt = Runtime::with_limits(SlowSuccessfulWrite::new(), limits);
    rt.run("set(\"users/slow\", {visits: increment(1)})")
        .unwrap();
}

#[test]
fn a_commit_in_memory_stops_when_the_time_is_over() {
    for block in ["batch", "transaction"] {
        let mut firestore = InMemoryFirestore::with_clock(|| {
            std::thread::sleep(SLOW_WRITE);
            Ok(Timestamp { seconds: 0 })
        });
        let limits = RuntimeLimits::default().with_max_wall_clock(LESS_THAN_A_WRITE);
        let script = format!(
            r#"{block} {{
              set("a/slow", {{time: server_timestamp()}})
              set("a/next", {{}})
            }}"#
        );
        let result = Runtime::with_limits(&mut firestore, limits).run(&script);
        assert_budget_error(result.unwrap_err(), "wall-clock limit exceeded");
        let [slow, next] = ["a/slow", "a/next"].map(|path| path.parse().unwrap());
        assert_eq!(firestore.get(&slow).unwrap(), None, "{block}");
        // The time was for the script, not for the host.
        let write = WriteOp::set(next, BTreeMap::new()).unwrap();
        firestore.apply(vec![write]).unwrap();
    }
}

#[test]
fn the_wall_clock_stops_a_script_that_makes_no_call() {
    let limits = RuntimeLimits::default().with_max_wall_clock(LESS_THAN_A_WRITE);
    let mut rt = Runtime::with_limits(SlowSuccessfulWrite::new(), limits);
    // The write uses up the time, but nobody looks at the clock after it.
    let script = format!("set(\"users/slow\", {{}})\n{}", "1\n".repeat(16));
    assert_budget_error(rt.run(&script).unwrap_err(), "wall-clock limit exceeded");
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
        fn get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn std::error::Error>> {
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
        fn transaction_get(
            &self,
            path: &DocumentPath,
        ) -> Result<Option<Value>, Box<dyn std::error::Error>> {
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
    // No statement of an empty block notices the time before the commit does.
    for block in [
        "transaction { }",
        "transaction { set(\"users/tx_slow\", {x: 1}) }",
    ] {
        assert_budget_error(rt.run(block).unwrap_err(), "wall-clock limit exceeded");
    }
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
    assert_eq!(out, Value::from("hello!"));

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

/// Build a script that materializes a string of `size` `a` characters using
/// only concatenation, so the test source stays small and the budget check is
/// what fails instead of the source or token limits. `size` must be a power of
/// two.
fn repeat_a_script(size: usize) -> String {
    assert!(size.is_power_of_two());
    let mut lines = vec!["a1 = \"a\"".to_string()];
    let mut current = 1usize;
    while current < size {
        let next = current * 2;
        lines.push(format!("a{next} = a{current} + a{current}"));
        current = next;
    }
    lines.join("\n")
}

#[test]
fn replace_checks_result_size_before_allocating() {
    // Before the pre-check this script allocated a 256 MiB result
    // (16,384 * 16,384 bytes) and only then failed the 20 KB budget. It must
    // now fail before the result is allocated.
    let src = format!(
        "{}\nb = a16384.replace(\"a\", \"b\")\na16384.replace(\"a\", b)",
        repeat_a_script(16_384)
    );
    let mut rt = runtime_with(RuntimeLimits::default().with_max_string_bytes(20_000));
    let err = rt.run(&src).unwrap_err();
    assert_budget_error(err, "string size limit exceeded (max 20000)");
}

#[test]
fn replace_rejects_terabyte_amplification_before_allocating() {
    // Two 8 MiB strings make `replace` request 8 MiB * 8 MiB = 64 TiB. Before
    // the pre-check the result string was allocated first, so this input
    // aborted the process instead of reporting the budget error.
    let src = format!(
        "{}\nb = a8388608.replace(\"a\", \"b\")\na8388608.replace(\"a\", b)",
        repeat_a_script(8 * 1024 * 1024)
    );
    let mut rt = runtime_with(RuntimeLimits::default().with_max_string_bytes(16 * 1024 * 1024));
    let err = rt.run(&src).unwrap_err();
    assert_budget_error(err, "string size limit exceeded (max 16777216)");
}

#[test]
fn replace_budget_error_cannot_be_rescued() {
    let limits = RuntimeLimits::default().with_max_string_bytes(10);
    let mut rt = runtime_with(limits);
    // 4 chars with 5 insertions of 2 bytes expand to 14 bytes.
    let err = rt
        .run(r#"try { "aaaa".replace("", "bb") } rescue { "caught" }"#)
        .unwrap_err();
    assert_budget_error(err, "string size limit exceeded (max 10)");
}

#[test]
fn join_checks_result_size_before_allocating() {
    let limits = RuntimeLimits::default().with_max_string_bytes(10);
    let mut rt = runtime_with(limits);

    // 12 bytes of elements plus 2 separator bytes exceed a 10-byte budget.
    let err = rt
        .run("[\"aaaa\", \"aaaa\", \"aaaa\"].join(\",\")")
        .unwrap_err();
    assert_budget_error(err, "string size limit exceeded (max 10)");

    // The separator counts toward the result length.
    let err = rt.run("[\"12345\", \"67890\"].join(\"-\")").unwrap_err();
    assert_budget_error(err, "string size limit exceeded (max 10)");

    // Non-string elements are measured by their `to_s` output.
    let err = rt.run("[1234567890, 1].join(\"\")").unwrap_err();
    assert_budget_error(err, "string size limit exceeded (max 10)");

    // The same values without the separator stay within the budget.
    let out = rt.run("[\"12345\", \"67890\"].join(\"\")").unwrap();
    assert_eq!(out, Value::from("1234567890"));

    // Every element fits the 20 KB budget, but their joined sum does not.
    let src = format!(
        "{}\n[a16384, a16384, a16384].join(\"\")",
        repeat_a_script(16_384)
    );
    let mut rt = runtime_with(RuntimeLimits::default().with_max_string_bytes(20_000));
    let err = rt.run(&src).unwrap_err();
    assert_budget_error(err, "string size limit exceeded (max 20000)");
}

#[test]
fn string_line_methods_check_value_budget_boundaries() {
    for source in [r#""a\n\nb".lines"#, r#""a\r\n\r\nb\r\n".lines()"#] {
        let mut rt = runtime_with(RuntimeLimits::default().with_max_value_nodes(3));
        assert_budget_error(
            rt.run(source).unwrap_err(),
            "value node limit exceeded (max 3)",
        );
        rt.set_limits(RuntimeLimits::default().with_max_value_nodes(4));
        let Value::Array(lines) = rt.run(source).unwrap() else {
            panic!("expected array: {source}");
        };
        assert_eq!(lines.len(), 3);
    }
    let mut rt = runtime_with(RuntimeLimits::default().with_max_value_nodes(1));
    assert_eq!(rt.run(r#""".lines"#).unwrap(), Value::from(vec![]));
    assert_eq!(rt.run(r#""a\r\n".chomp"#).unwrap(), Value::from("a"));
    for (limits, error) in [
        (
            RuntimeLimits::default().with_max_value_depth(0),
            "value nesting",
        ),
        (
            RuntimeLimits::default().with_max_string_bytes(4),
            "string size",
        ),
        (
            RuntimeLimits::default().with_max_value_bytes(4),
            "value byte",
        ),
    ] {
        let mut rt = runtime_with(limits);
        assert_budget_error(rt.run(r#""日\r\n".lines"#).unwrap_err(), error);
    }
    let mut rt = runtime_with(
        RuntimeLimits::default()
            .with_max_string_bytes(5)
            .with_max_value_bytes(5),
    );
    assert_eq!(
        rt.run(r#""日\r\n".lines"#).unwrap(),
        Value::from(vec![Value::from("日\r\n")])
    );
    assert_eq!(rt.run(r#""日\r\n".chomp"#).unwrap(), Value::from("日"));
}

#[test]
fn string_words_and_chars_check_node_budget_boundaries() {
    for source in [
        "\" 日本\\t語\\r\\ne\u{301} \".split",
        "\"日e\u{301}\".chars",
        "\"日e\u{301}\".split(\"\")",
        r#""a  b".split(" ")"#,
    ] {
        let mut rt = runtime_with(RuntimeLimits::default().with_max_value_nodes(3));
        let err = rt.run(source).unwrap_err();
        assert_budget_error(err, "value node limit exceeded (max 3)");
        rt.set_limits(RuntimeLimits::default().with_max_value_nodes(4));
        let Value::Array(parts) = rt.run(source).unwrap() else {
            panic!("expected array: {source}");
        };
        assert_eq!(parts.len(), 3, "{source}");
    }
    for source in [r#""".split"#, r#"" \t\r\n".split"#, r#""".chars"#] {
        let mut rt = runtime_with(RuntimeLimits::default().with_max_value_nodes(1));
        assert_eq!(rt.run(source).unwrap(), Value::from(vec![]), "{source}");
    }
}

#[test]
fn split_checks_node_budget_before_allocating() {
    // `split("")` makes one `Value` per character; before this check the whole
    // over-budget array was materialized before `check_value` saw it.
    let limits = RuntimeLimits::default().with_max_value_nodes(10);
    let mut rt = runtime_with(limits);
    let err = rt.run("\"abcdefghij\".split(\"\")").unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 10)");

    // A non-empty separator also owns one node per piece plus the array node.
    let err = rt.run("\"a,a,a,a,a,a,a,a,a,a\".split(\",\")").unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 10)");

    // At exactly the budget the same scripts succeed.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_value_nodes(11));
    let out = rt.run("\"abcdefghij\".split(\"\")").unwrap();
    assert_eq!(
        out,
        Value::Array(
            "abcdefghij"
                .chars()
                .map(|c| Value::from(c.to_string()))
                .collect()
        )
    );
    let out = rt.run("\"a,a,a,a,a,a,a,a,a,a\".split(\",\")").unwrap();
    assert_eq!(
        out,
        Value::Array((0..10).map(|_| Value::from("a")).collect())
    );
}

#[test]
fn string_method_edges_close_to_the_string_budget_are_unchanged() {
    let limits = RuntimeLimits::default().with_max_string_bytes(10);
    let mut rt = runtime_with(limits);

    // `split` pieces are substrings of the already validated receiver, so a
    // 10-byte receiver still splits even when the budget equals its length.
    let out = rt.run("\"abcdefghij\".split(\"\")").unwrap();
    assert_eq!(
        out,
        Value::Array(
            "abcdefghij"
                .chars()
                .map(|c| Value::from(c.to_string()))
                .collect()
        )
    );
    // Existing edge cases: no leading/trailing empties for an empty
    // separator, but they are kept for a non-empty one.
    assert_eq!(rt.run("\"\".split(\"\")").unwrap(), Value::from(vec![]));
    assert_eq!(
        rt.run("\"\".split(\",\")").unwrap(),
        Value::from(vec![Value::from(String::new())])
    );
    assert_eq!(
        rt.run("\",a,\".split(\",\")").unwrap(),
        Value::from(vec![
            Value::from(String::new()),
            Value::from("a"),
            Value::from(String::new()),
        ])
    );

    // `join` edges: omitted and empty separators, an empty array, and a
    // result exactly at the limit.
    assert_eq!(rt.run("[\"a\", \"b\"].join()").unwrap(), Value::from("ab"));
    assert_eq!(
        rt.run("[].join(\",\")").unwrap(),
        Value::from(String::new())
    );
    assert_eq!(
        rt.run("[1, 2, 3].join(\"-\")").unwrap(),
        Value::from("1-2-3")
    );
    assert_eq!(
        rt.run("[\"\", \"\"].join(\",\")").unwrap(),
        Value::from(",")
    );

    // `replace` edges: shorter replacements shrink, an empty pattern inserts
    // at every char boundary, and a result exactly at the limit is allowed.
    assert_eq!(
        rt.run(r#""banana".replace("a", "o")"#).unwrap(),
        Value::from("bonono")
    );
    assert_eq!(
        rt.run(r#""abc".replace("", "-")"#).unwrap(),
        Value::from("-a-b-c-")
    );
    assert_eq!(
        rt.run(r#""aaaaaaaaaa".replace("aa", "")"#).unwrap(),
        Value::from(String::new())
    );
    assert_eq!(
        rt.run(r#""aaaaa".replace("a", "aa")"#).unwrap(),
        Value::from("a".repeat(10))
    );
}

#[test]
fn replace_result_within_string_budget_is_unchanged() {
    let src = format!(
        "{}\nb = a16.replace(\"a\", \"b\")\na16.replace(\"a\", b)",
        repeat_a_script(16)
    );
    let mut rt = runtime_with(RuntimeLimits::default().with_max_string_bytes(256));
    let out = rt.run(&src).unwrap();
    assert_eq!(out, Value::from("b".repeat(256)));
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
    assert_eq!(out, Value::Bytes(vec![1, 2, 3, 4, 5].into()));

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
fn uniq_and_flatten_do_not_consume_loop_iterations() {
    let items: Vec<String> = (0..200).rev().map(|i| i.to_string()).collect();
    let array = format!("[{}]", items.join(","));
    let expected: Vec<Value> = (0..200).rev().map(Value::Int).collect();

    let mut rt = runtime_with(RuntimeLimits::default().with_max_loop_iterations(0));
    let out = rt.run(&format!("{array}.uniq()")).unwrap();
    assert_eq!(out, Value::from(expected.clone()));
    assert_eq!(rt.usage().loop_iterations, 0);

    let mut rt = runtime_with(RuntimeLimits::default().with_max_loop_iterations(0));
    let out = rt.run(&format!("{array}.flatten()")).unwrap();
    assert_eq!(out, Value::from(expected));
    assert_eq!(rt.usage().loop_iterations, 0);

    // Together more elements than the default budget has iterations (#563).
    let mut rt = runtime_with(RuntimeLimits::default());
    let out = rt.run("range(60000).uniq().flatten().len()").unwrap();
    assert_eq!(out, Value::Int(60_000));
    assert_eq!(rt.usage().loop_iterations, 0);
}

/// Deterministic permutation of `0..n` used to force the general sort path
/// instead of the adaptive sort's cheap path for already-ordered input.
fn shuffled_items(n: i64, step: i64) -> Vec<String> {
    (0..n).map(|i| ((i * step) % n).to_string()).collect()
}

fn int_array(range: std::ops::Range<i64>) -> Value {
    Value::Array(range.map(Value::Int).collect())
}

#[test]
fn ten_thousand_element_sort_succeeds_under_default_budgets() {
    // A shuffled 10,000-element sort needs roughly n log n comparisons. Before
    // the fix every comparison was charged to the default 100,000
    // loop-iteration budget, so this failed with "loop iteration limit
    // exceeded" even though the array itself is within the documented limit.
    let items = shuffled_items(10_000, 7919);
    let mut rt = runtime_with(RuntimeLimits::default());
    let out = rt.run(&format!("[{}].sort()", items.join(","))).unwrap();
    assert_eq!(out, int_array(0..10_000));
    // Sorting must not have been charged as loop iterations either.
    assert_eq!(rt.usage().loop_iterations, 0);
}

#[test]
fn ten_thousand_element_sort_by_succeeds_under_default_budgets() {
    // Exact reproduction from the issue: 10,000 rows from the documented
    // query-result ceiling, sorted by a key that is a permutation of 0..9999.
    // `sort_by` used to charge both the key evaluation and every comparison to
    // the loop-iteration budget, making success depend on the input order.
    let mut rt = runtime_with(RuntimeLimits::default());
    let out = rt
        .run(
            r#"
rows = range(0, 10000).map { |i| {id: i} }
sorted = rows.sort_by { |r| (r.id * 7919) % 10000 }
sorted.map { |r| (r.id * 7919) % 10000 }
"#,
        )
        .unwrap();
    assert_eq!(out, int_array(0..10_000));
    // Only the two `map` calls are loop iterations: the 10,000 `sort_by` key
    // evaluations and all comparisons must add nothing.
    assert_eq!(rt.usage().loop_iterations, 20_000);
}

#[test]
fn sorting_does_not_consume_loop_iterations() {
    // No loop-iteration budget at all: comparisons (sort) and key
    // evaluations (sort_by) must not consume it.
    let items: Vec<String> = (0..200).map(|i| ((i * 31) % 200).to_string()).collect();
    let array = format!("[{}]", items.join(","));
    let expected = int_array(0..200);

    let mut rt = runtime_with(RuntimeLimits::default().with_max_loop_iterations(0));
    assert_eq!(
        rt.run(&format!("{array}.sort()")).unwrap(),
        expected.clone()
    );
    assert_eq!(rt.usage().loop_iterations, 0);

    let mut rt = runtime_with(RuntimeLimits::default().with_max_loop_iterations(0));
    assert_eq!(
        rt.run(&format!("{array}.sort_by {{ |x| x }}")).unwrap(),
        expected
    );
    assert_eq!(rt.usage().loop_iterations, 0);
}

#[test]
fn small_sorts_keep_their_ordering() {
    let mut rt = runtime_with(RuntimeLimits::default());
    let out = rt.run("[3, 1, 2, 1].sort()").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(1),
            Value::Int(1),
            Value::Int(2),
            Value::Int(3)
        ])
    );

    // `sort_by` keeps the stable order of equal keys.
    let out = rt
        .run(
            r#"
[
  {name: "a", rank: 1},
  {name: "b", rank: 1},
  {name: "c", rank: 0}
].sort_by { |row| row.rank }.map { |row| row.name }
"#,
        )
        .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::from("c"), Value::from("a"), Value::from("b"),])
    );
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
    map.insert("key".to_string(), Value::from("value"));
    let value = Value::from(vec![
        Value::from("abc"),
        Value::Bytes(vec![0; 4].into()),
        Value::from(map),
        Value::Int(1),
        Value::Bool(true),
    ]);
    // "abc" (3) + Bytes(4) + map key "key" (3) + map value "value" (5).
    assert_eq!(flare::value_bytes(&value), 15);
    assert_eq!(flare::value_bytes(&Value::Int(1)), 0);
    assert_eq!(
        flare::value_bytes(&Value::ArrayUnion(
            vec![Value::Bytes(vec![1, 2].into())].into()
        )),
        2
    );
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
        Value::from(std::collections::BTreeMap::from([(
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
    let b = Value::from("a".repeat(128));
    let mut map = std::collections::BTreeMap::new();
    map.insert("name".to_string(), Value::from("flare"));
    map.insert(
        "tags".to_string(),
        Value::from(vec![Value::from("a"), b.clone()]),
    );
    assert_eq!(out, Value::from(vec![b.clone(), b, Value::from(map)]));
}

#[test]
fn value_nodes_counts_a_tree_iteratively() {
    use flare::value_nodes;
    assert_eq!(value_nodes(&Value::Int(1)), 1);
    assert_eq!(value_nodes(&Value::from(vec![])), 1);
    let tree = Value::from(vec![
        Value::Int(1),
        Value::from(std::collections::BTreeMap::from([(
            "k".to_string(),
            Value::from(vec![Value::Int(2), Value::Int(3)]),
        )])),
    ]);
    // array root + Int + Map + nested Array + two Ints = 6.
    assert_eq!(value_nodes(&tree), 6);
}

#[test]
fn repeated_call_arguments_charge_value_nodes_before_cloning_all() {
    // #521: `first(a, a)` used to clone both 10-node arrays and return the
    // first, bypassing the node budget because the return value is small.
    let limits = RuntimeLimits::default().with_max_value_nodes(15);
    let mut rt = runtime_with(limits);
    let err = rt
        .run("fn first(x, y) { x }\na = range(0, 9)\nfirst(a, a)")
        .unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 15)");

    // One argument is within budget; the default-budget array amplifier must
    // stop after the second clone instead of materializing all arguments.
    let mut rt = runtime_with(RuntimeLimits::default());
    let err = rt.run("a = range(0, 99999)\narray(a, a)").unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 100000)");
}

#[test]
fn array_and_map_literals_charge_nodes_per_element() {
    let limits = RuntimeLimits::default().with_max_value_nodes(10);
    // range(0, 4) is 5 nodes; root + one element = 6 fits.
    let mut ok_rt = runtime_with(limits);
    assert_eq!(
        ok_rt.run("a = range(0, 4)\n[a]").unwrap(),
        Value::from(vec![Value::from(vec![
            Value::Int(0),
            Value::Int(1),
            Value::Int(2),
            Value::Int(3)
        ])])
    );
    let mut array_rt = runtime_with(limits);
    let err = array_rt.run("a = range(0, 4)\n[a, a]").unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 10)");
    let mut map_rt = runtime_with(limits);
    let err = map_rt.run("a = range(0, 4)\n{x: a, y: a}").unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 10)");
}

#[test]
fn map_and_map_with_index_charge_accumulated_result_nodes() {
    let limits = RuntimeLimits::default().with_max_value_nodes(20);
    // a is 5 nodes. map returns root + one 5-node subtree per item:
    // after 3 items = 16 nodes, the 4th would be 21 > 20.
    let mut map_rt = runtime_with(limits);
    let err = map_rt.run("a = range(0, 4)\na.map { |x| a }").unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 20)");
    let mut map_index_rt = runtime_with(limits);
    let err = map_index_rt
        .run("a = range(0, 4)\na.map_with_index { |x, i| a }")
        .unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 20)");

    // A within-budget result still works.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_value_nodes(100));
    let out = rt
        .run("a = range(0, 4)\na.map { |x| range(0, x) }")
        .unwrap();
    assert_eq!(out.inspect(), "[[], [0], [0, 1], [0, 1, 2]]");
}

#[test]
fn sort_by_charges_temporary_key_nodes_before_sorting() {
    let limits = RuntimeLimits::default().with_max_value_nodes(25);
    let mut rt = runtime_with(limits);
    // big is 10 nodes; three temporary keys would hold 30 nodes even though
    // the returned 3-element array itself needs only 4.
    let err = rt
        .run("big = range(0, 9)\nitems = [0, 1, 2]\nitems.sort_by { |i| big }")
        .unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 25)");

    // Default-budget reproduction that previously returned => 100 after
    // allocating over five million temporary nodes.
    let mut rt = runtime_with(RuntimeLimits::default());
    let err = rt
        .run("big = range(0, 50000)\nr = range(0, 100).sort_by { |i| big }\nlen(r)")
        .unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 100000)");
}

#[test]
fn bytes_to_array_rejects_over_budget_result_before_allocating() {
    let mut rt = runtime_with(RuntimeLimits::default().with_max_value_nodes(4));
    // 3 bytes -> root + 3 Int leaves = 4 nodes, exactly at the limit.
    assert_eq!(
        rt.run("bytes(\"abc\").to_array()").unwrap(),
        Value::from(vec![Value::Int(97), Value::Int(98), Value::Int(99)])
    );
    // 4 bytes -> 5 nodes; reject before collecting the Vec.
    let err = rt.run("bytes(\"abcd\").to_array()").unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 4)");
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

#[test]
fn raised_step_limit_message_is_runtime_not_budget() {
    // A script that calls `raise(...)` with the same text as a real budget
    // failure must stay `ErrorKind::Runtime`: the sandbox host uses the kind,
    // not the message, to tell "I stopped the script" from "the script
    // failed itself".
    let mut rt = runtime_with(RuntimeLimits::default());
    let err = rt
        .run("raise(\"step limit exceeded (max 3)\")")
        .unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("raise should produce a FlareError");
    assert_eq!(ferr.kind, ErrorKind::Runtime, "{ferr}");

    let mut rt = runtime_with(RuntimeLimits::default().with_max_steps(3));
    let err = rt.run("a = 1\nb = 2\nc = 3\nd = 4\ne = 5").unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("step-limit breach should produce a FlareError");
    assert_eq!(ferr.kind, ErrorKind::Budget, "{ferr}");
}

#[test]
fn eval_program_and_run_fail_with_the_same_error() {
    use flare::lexer::lex_spanned;
    use flare::parser::Parser;

    let limits = RuntimeLimits::default().with_max_steps(3);
    for (source, kind) in [
        ("a = 1\nb = 2\nc = 3\n\nd = 4", ErrorKind::Budget),
        ("a = 1\n\n\nraise(\"wrong\")", ErrorKind::Runtime),
        ("a = 1\n\n\na = 2", ErrorKind::Runtime),
        ("a = 1\n\n\nupdate(\"a/b\", {})", ErrorKind::Backend),
    ] {
        let tokens = lex_spanned(source).unwrap();
        let program = Parser::from_spanned(tokens).parse_program().unwrap();
        let by_run = runtime_with(limits).run(source).unwrap_err();
        let error = by_run.downcast_ref::<FlareError>().unwrap();
        assert_eq!(error.kind, kind, "{error}");
        // Each of them fails in its last line.
        assert_eq!(error.span.unwrap().line, source.lines().count());
        let by_program = runtime_with(limits).eval_program(&program).unwrap_err();
        assert_eq!(by_program.downcast_ref::<FlareError>(), Some(error));
    }
}

#[test]
fn binding_many_large_strings_hits_the_live_binding_byte_budget() {
    // Issue #415: each distinct name binds a large string. With an
    // 80 KiB live-binding budget, the fifth binding should trip the
    // non-rescuable `FlareError::budget`.
    let limits = RuntimeLimits::default().with_max_live_binding_bytes(80 * 1024);
    let mut rt = runtime_with(limits);
    let src = r#"a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
b = a + a + a + a + a + a + a + a
c = b + b + b + b + b + b + b + b
d = c + c + c + c + c + c + c + c
big = d + d + d + d"#;
    let err = rt.run(src).unwrap_err();
    assert_budget_error(err, "live binding byte limit exceeded");
}

#[test]
fn dropping_a_scope_releases_its_live_binding_bytes() {
    // Issue #415: a block scope's bindings are released when the scope
    // drops, so looping a block that binds a large local must not grow
    // the live-binding budget monotonically.
    let limits = RuntimeLimits::default().with_max_live_binding_bytes(80 * 1024);
    let mut rt = runtime_with(limits);
    let src = r#"a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
b = a + a + a + a + a + a + a + a
c = b + b + b + b + b + b + b + b
d = c + c + c + c + c + c + c + c
10.times { |_| local = d + d }"#;
    rt.run(src)
        .expect("each iteration drops the prior scope, freeing bytes");
}

#[test]
fn bindings_of_earlier_runs_do_not_count_against_the_live_binding_budget() {
    let limits = RuntimeLimits::default().with_max_live_binding_nodes(150_000);
    let mut rt = runtime_with(limits);
    for _ in 0..3 {
        rt.run("a = range(0, 99999)").unwrap();
    }
}

#[test]
fn many_integer_array_bindings_hit_the_live_binding_node_budget() {
    // #522: range(0, 99999) is exactly 100,000 nodes and costs zero content
    // bytes, so the byte budget alone would allow any number of bindings.
    let limits = RuntimeLimits::default().with_max_live_binding_nodes(250_000);
    let mut rt = runtime_with(limits);
    rt.set_repl_mode(true);
    let err = rt
        .run("a = range(0, 99999)\nb = range(0, 99999)\nc = range(0, 99999)")
        .unwrap_err();
    assert_budget_error(err, "live binding node limit exceeded (max 250000)");
    // The first two bindings remain usable and a later scalar run still works.
    assert_eq!(rt.run("len(b)").unwrap(), Value::Int(99_999));
    assert_eq!(rt.run("1 + 1").unwrap(), Value::Int(2));
    // A third binding still cannot fit without freeing the earlier ones.
    let err = rt.run("c = range(0, 99999)").unwrap_err();
    assert_budget_error(err, "live binding node limit exceeded (max 250000)");
}

#[test]
fn live_binding_nodes_cover_default_parameters_and_release_on_scope_drop() {
    // The global `many` function binding itself is one node; each default is
    // a 10,000-node integer array. Both parameters fit exactly at 20,000
    // plus that one-node global.
    let limits = RuntimeLimits::default().with_max_live_binding_nodes(20_001);
    let mut rt = runtime_with(limits);
    // Each default evaluates to a 10,000-node integer array. Both parameters
    // fit exactly at 20,000; the temporary function scope must release them
    // so repeated calls succeed.
    let src = "fn many(a = range(0, 9999), b = range(0, 9999)) { 1 }\nmany()\nmany()\nmany()";
    assert_eq!(rt.run(src).unwrap(), Value::Int(1));

    // A block local holding a 15,000-node array is released each iteration.
    let src = "3.times { |_| xs = range(0, 14999) }\n\"ok\"";
    assert_eq!(rt.run(src).unwrap(), Value::from("ok"));
}

#[test]
fn staged_block_scopes_release_live_binding_bytes_and_nodes() {
    // #522 regression: StagedBlockGuard::drop used to truncate scopes without
    // returning their live-binding charges. Each 40-byte local must fit the
    // 80-byte budget independently.
    let limits = RuntimeLimits::default().with_max_live_binding_bytes(80);
    let mut rt = runtime_with(limits);
    let literal = "y".repeat(40);
    for block in ["batch", "transaction"] {
        let src = format!("5.times {{ |_| {block} {{ b = \"{literal}\" }} }}\n\"{block} ok\"");
        assert_eq!(rt.run(&src).unwrap(), Value::from(format!("{block} ok")));
    }

    // Node charges are also released for batch and transaction success/error
    // paths, including across separate run() calls on one Runtime.
    let node_limits = RuntimeLimits::default().with_max_live_binding_nodes(75_000);
    let mut rt = runtime_with(node_limits);
    for block in ["batch", "transaction"] {
        let src = format!("{block} {{ xs = range(0, 49999) }}");
        rt.run(&src).unwrap();
    }
    // If either staged block leaked its 50,000 nodes, this second run's
    // 50,000-node binding would exceed the 75,000-node budget.
    assert_eq!(
        rt.run("ys = range(0, 49999)\nlen(ys)").unwrap(),
        Value::Int(49_999)
    );

    // Error paths unwind and release their staged bindings too.
    let mut error_rt = runtime_with(RuntimeLimits::default().with_max_live_binding_nodes(75_000));
    let err = error_rt
        .run("batch { xs = range(0, 49999); raise(\"abort\") }")
        .unwrap_err();
    assert!(format!("{err}").contains("abort"), "{err}");
    assert_eq!(
        error_rt.run("xs = range(0, 49999)\nlen(xs)").unwrap(),
        Value::Int(49_999)
    );
}

#[test]
fn in_memory_firestore_rejects_writes_past_the_shared_byte_ceiling() {
    // #416: the in-memory backend tolerated unbounded growth within the
    // wall-clock budget. A finite `max_in_memory_backend_bytes` must
    // surface a positioned, uncatchable BudgetError.
    let mut rt = runtime_with(RuntimeLimits::default().with_max_in_memory_backend_bytes(5000));
    let err = rt
        .run("range(100).each { |i| set(doc(\"c/d#{i}\"), {v: \"pad padding padding padding padding padding\"}) }")
        .unwrap_err();
    assert_budget_error(err, "in-memory backend byte limit exceeded (max 5000)");
}

#[test]
fn in_memory_firestore_byte_ceiling_is_uncatchable() {
    // A BudgetError must bypass try / rescue (same contract as the other
    // budget errors).
    let script = "try { range(100).each { |i| set(doc(\"c/d#{i}\"), {v: \"pad padding padding padding padding padding\"}) } } rescue { 0 }";
    let mut rt = runtime_with(RuntimeLimits::default().with_max_in_memory_backend_bytes(5000));
    let err = rt.run(script).unwrap_err();
    assert_budget_error(err, "in-memory backend byte limit exceeded (max 5000)");
}

fn with_memory_ceiling(limit: usize) -> RuntimeLimits {
    RuntimeLimits::default().with_max_in_memory_backend_bytes(limit)
}

/// The most that is held at any time while `script` runs, as the smallest
/// ceiling it runs under.
fn memory_needed(script: &str) -> usize {
    let runs = |limit| runtime_with(with_memory_ceiling(limit)).run(script).is_ok();
    let (mut refused, mut enough) = (0, 1 << 24);
    assert!(runs(enough), "{script}");
    while enough - refused > 1 {
        let middle = (refused + enough) / 2;
        if runs(middle) {
            enough = middle;
        } else {
            refused = middle;
        }
    }
    enough
}

fn assert_ceiling_refuses(rt: &mut Runtime<InMemoryFirestore>, script: &str, limit: usize) {
    let message = format!("in-memory backend byte limit exceeded (max {limit})");
    assert_budget_error(rt.run(script).unwrap_err(), &message);
}

#[test]
fn document_charges_follow_each_version_through_rollback_and_recreation() {
    use flare::limits::SharedByteBudget;

    let mut fs = InMemoryFirestore::default();
    let path: DocumentPath = "users/a".parse().unwrap();
    let write = |n| {
        let data = BTreeMap::from([("name".to_string(), Value::from("x".repeat(n)))]);
        WriteOp::set(path.clone(), data).unwrap()
    };
    let ledger = SharedByteBudget::new(None);
    fs.set_shared_memory_budget(ledger.clone());
    fs.apply(vec![write(10)]).unwrap();
    let initial = ledger.used();
    let before = fs.get(&path).unwrap();
    let limited = SharedByteBudget::new(Some(initial + 10));
    fs.set_shared_memory_budget(limited.clone());
    assert_eq!(ledger.used(), 0);
    fs.begin_transaction().unwrap();
    fs.apply(vec![write(3), WriteOp::delete(path.clone()), write(20)])
        .unwrap();
    assert_eq!(limited.used(), initial + 10);
    assert_eq!(fs.transaction_get(&path).unwrap(), before);

    let current = fs.get(&path).unwrap();
    assert!(fs
        .commit_transaction(vec![write(1), write(5), write(21)])
        .is_err());
    assert_eq!(fs.get(&path).unwrap(), current);
    assert_eq!(fs.transaction_get(&path).unwrap(), before);
    assert_eq!(limited.used(), initial + 10);
    fs.abort_transaction().unwrap();
    fs.apply(vec![write(10)]).unwrap();
    assert_eq!(limited.used(), initial);
    fs.apply(vec![WriteOp::delete(path)]).unwrap();
    assert_eq!(limited.used(), 0);
}

#[test]
fn document_reads_check_current_limits_even_after_the_first_measurement() {
    let seed = r#"set("users/a", {n: 1})"#;
    let limit = memory_needed(seed);
    let mut rt = runtime_with(with_memory_ceiling(limit));
    rt.run(seed).unwrap();
    let get = r#"get("users/a")"#;
    rt.run(get).unwrap();
    rt.run("transaction { get(\"users/a\") }").unwrap();
    assert_ceiling_refuses(&mut rt, r#"set("users/b", {n: 2})"#, limit);
    rt.set_limits(with_memory_ceiling(limit).with_max_value_nodes(1));
    assert_budget_error(rt.run(get).unwrap_err(), "value node limit");
    rt.set_limits(with_memory_ceiling(limit).with_max_live_binding_nodes(3));
    let bindings = format!("a = {get}; b = {get}");
    assert_budget_error(rt.run(&bindings).unwrap_err(), "live binding node");
}

#[test]
fn stored_memory_is_content_plus_a_fixed_share_per_value() {
    const SLOT: usize = 64;
    const RECORD: usize = 512;
    // Of every array and Map.
    const SHARED: usize = 128;
    const EMPTY_DOCUMENT: usize = RECORD + SLOT + 3;
    for (script, expected) in [
        (r#"set("c/a", {})"#, EMPTY_DOCUMENT),
        // A field is a name and a value.
        (r#"set("c/a", {v: nil})"#, EMPTY_DOCUMENT + 2 * SLOT + 1),
        (r#"set("c/a", {v: "abc"})"#, EMPTY_DOCUMENT + 2 * SLOT + 4),
        (
            r#"set("c/a", {v: [nil, 1]})"#,
            EMPTY_DOCUMENT + 2 * SLOT + 1 + SHARED + 2 * SLOT,
        ),
        (
            r#"set("c/a", {v: {k: 1}})"#,
            EMPTY_DOCUMENT + 2 * SLOT + 1 + SHARED + RECORD + 2 * SLOT + 1,
        ),
        // Data, path, name, bucket, content type, generation, metageneration.
        (
            r#"storage_upload("p/a", bytes("abcd"), "a/b")"#,
            RECORD + 7 * SLOT + 4 + 3 + 3 + "flare-memory".len() + 3 + 1 + 1,
        ),
        // Email as key and in the record, uid, password.
        (
            r#"auth_sign_up("a@b.c", "secret")"#,
            RECORD + 4 * SLOT + 5 + 5 + "in-memory-user-1".len() + 6,
        ),
    ] {
        assert_eq!(memory_needed(script), expected, "{script}");
    }
}

#[test]
fn values_without_content_cannot_slip_past_the_memory_ceiling() {
    // An array of `nil` has no content bytes at all, yet takes 32 bytes of
    // memory per element.
    let mut rt = runtime_with(with_memory_ceiling(1 << 20));
    let script = "xs = range(90000).map { |i| nil }\nset(\"c/a\", {v: xs})";
    assert_ceiling_refuses(&mut rt, script, 1 << 20);
}

#[test]
fn storage_metadata_counts_towards_the_memory_ceiling() {
    // #550: only the data used to count, so an empty object could hold any
    // amount of memory in its content type.
    let content_type = format!("a/{}", "x".repeat(100_000));
    let upload = |path: &str| format!(r#"storage_upload("{path}", bytes([]), "{content_type}")"#);
    runtime_with(RuntimeLimits::default())
        .run(&upload("p/a"))
        .unwrap();

    let one = memory_needed(&upload("p/a"));
    assert!(one > 100_000, "{one}");
    let mut rt = runtime_with(with_memory_ceiling(2 * one - 1));
    rt.run(&upload("p/a")).unwrap();
    assert_ceiling_refuses(&mut rt, &upload("p/b"), 2 * one - 1);

    // Replacing the object gives back the long content type, and deleting it
    // gives back the rest.
    rt.run(r#"storage_upload("p/a", bytes([]), "a/b")"#)
        .unwrap();
    rt.run(&upload("p/b")).unwrap();
    rt.run(r#"storage_delete("p/a")"#).unwrap();
    rt.run(r#"storage_delete("p/b")"#).unwrap();
    rt.set_limits(with_memory_ceiling(one));
    rt.run(&upload("p/a")).unwrap();
}

#[test]
fn in_memory_firestore_byte_ceiling_leaves_store_unchanged_on_rejection() {
    // The rejected write must roll back cleanly so the store never shows
    // the over-budget state (atomicity contract shared with #400).
    let first = r#"set("c/a", {v: "small"})"#;
    let limit = memory_needed(first);
    let mut rt = runtime_with(with_memory_ceiling(limit));
    assert_ceiling_refuses(&mut rt, &format!("{first}\nset(\"c/b\", {{}})"), limit);
    assert!(matches!(rt.run(r#"get("c/a")"#).unwrap(), Value::Map(_)));
    assert_eq!(rt.run(r#"get("c/b")"#).unwrap(), Value::Nil);
}

#[test]
fn in_memory_storage_rejects_uploads_past_the_shared_byte_ceiling() {
    // Same ceiling applies to Storage so a repeated upload cannot
    // exhaust host memory (#416).
    let upload = r#"storage_upload("p/a", bytes([1, 2, 3]))"#;
    let limit = memory_needed(upload) - 1;
    let mut rt = runtime_with(with_memory_ceiling(limit));
    assert_ceiling_refuses(&mut rt, upload, limit);
    assert!(
        rt.run(r#"storage_metadata("p/a")"#).is_err(),
        "the rejected upload must leave no object behind"
    );
}

#[test]
fn all_in_memory_backends_share_one_byte_ceiling() {
    // #520, #549: the documented aggregate covers every in-memory backend.
    let writes = [
        r#"set("c/a", {v: "document"})"#,
        r#"storage_upload("p/a", bytes("object"))"#,
        r#"auth_sign_up("a@example.com", "password")"#,
    ];
    let all: usize = writes.iter().map(|write| memory_needed(write)).sum();
    for last in 0..writes.len() {
        let mut order = writes;
        order.swap(last, 2);
        assert_eq!(memory_needed(&order.join("\n")), all, "{order:?}");

        let mut rt = runtime_with(with_memory_ceiling(all - 1));
        rt.run(&order[..2].join("\n")).unwrap();
        assert_ceiling_refuses(&mut rt, order[2], all - 1);
    }
}

const STAGING_BLOCKS: [&str; 2] = ["batch", "transaction"];

#[test]
fn staged_writes_count_until_they_are_undone_or_committed() {
    // #547: a block could hold any amount of memory until its commit.
    let set_a = r#"set("c/a", {v: "document"})"#;
    let set_b = r#"set("c/b", {v: "document"})"#;
    let update_a = r#"update("c/a", {v: "document"})"#;
    let delete_a = r#"delete("c/a")"#;
    let undone = format!("try {{ {set_b}\n raise(\"undo\") }} rescue {{ nil }}");
    let one = memory_needed(set_a);
    let empty = memory_needed(r#"set("c/a", {})"#);
    for block in STAGING_BLOCKS {
        for (script, expected) in [
            (format!("{block} {{ {set_a} }}"), one),
            (format!("{block} {{ {set_a}\n{set_b} }}"), 2 * one),
            // Both writes wait, although only one document will be left.
            (format!("{block} {{ {set_a}\n{set_a} }}"), 2 * one),
            // Undoing gives back `set_b`, but not the `set_a` before it.
            (
                format!("{block} {{ {set_a}\n{undone}\n{set_b}\n{set_b} }}"),
                3 * one,
            ),
            // A stored document stays until the commit replaces it.
            (format!("{set_a}\n{block} {{ {update_a} }}"), 2 * one),
            (
                format!("{set_a}\n{block} {{ {delete_a} }}\n{set_a}"),
                one + empty,
            ),
            (
                format!("{block} {{ {set_a} }}\n{block} {{ {set_b} }}"),
                2 * one,
            ),
        ] {
            assert_eq!(memory_needed(&script), expected, "{script}");
        }
    }
}

#[test]
fn a_block_over_the_memory_ceiling_fails_at_the_write_and_keeps_nothing() {
    let set = r#"set("c/a", {v: "document"})"#;
    let one = memory_needed(set);
    let limit = 2 * one - 1;
    for block in STAGING_BLOCKS {
        let mut rt = runtime_with(with_memory_ceiling(limit));
        let script = format!("{block} {{\n  {set}\n  try {{ {set} }} rescue {{ nil }}\n}}");
        let err = rt.run(&script).unwrap_err();
        assert!(err.to_string().starts_with("3:9: "), "{err}");
        assert_budget_error(err, "in-memory backend byte limit exceeded");
        assert_eq!(rt.run(r#"get("c/a")"#).unwrap(), Value::Nil);
        rt.run(&format!("{block} {{ {set} }}")).unwrap();
    }
}

#[test]
fn a_panic_in_a_block_releases_its_staged_writes() {
    struct PanickingIo;
    impl flare::Io for PanickingIo {
        fn read(
            &self,
            _path: &std::path::Path,
            _max_bytes: Option<usize>,
        ) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
            panic!("read panic")
        }
        fn write(
            &mut self,
            _path: &std::path::Path,
            _content: &[u8],
            _max_bytes: Option<usize>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            Ok(())
        }
    }

    let set = r#"set("c/a", {v: "document"})"#;
    let read = r#"IO.File.read("x")"#;
    let limits = with_memory_ceiling(memory_needed(set));
    for block in STAGING_BLOCKS {
        let services = flare::Services::in_memory().with_io(PanickingIo);
        let mut rt = Runtime::from_services_with_limits(services, limits);
        let script = format!("{block} {{ {set}\n{read} }}");
        let run = std::panic::AssertUnwindSafe(|| rt.run(&script));
        assert!(std::panic::catch_unwind(run).is_err());
        rt.run(&format!("{block} {{ {set} }}")).unwrap();
    }
}

#[test]
fn users_count_towards_the_memory_ceiling_even_after_sign_out() {
    let sign_up = |name| format!(r#"auth_sign_up("{name}@example.com", "password")"#);
    let limit = memory_needed(&sign_up("a"));
    let mut rt = runtime_with(with_memory_ceiling(limit));
    rt.run(&sign_up("a")).unwrap();
    rt.run("auth_sign_out()").unwrap();

    let script = format!("try {{ {} }} rescue {{ nil }}", sign_up("b"));
    assert_ceiling_refuses(&mut rt, &script, limit);
    assert_eq!(rt.run("auth_current_user()").unwrap(), Value::Nil);
    assert!(rt
        .run(r#"auth_sign_in("b@example.com", "password")"#)
        .is_err());
}

#[test]
fn shared_byte_ceiling_releases_on_replace_delete_and_rollback() {
    let document = r#"set("c/a", {v: "document"})"#;
    let object = r#"storage_upload("p/a", bytes("object"))"#;
    let limit = memory_needed(document) + memory_needed(object);
    let mut rt = runtime_with(with_memory_ceiling(limit));
    rt.run(document).unwrap();
    // The ceiling is exactly full after `object`, so it only fits again if
    // everything in between was given back.
    for script in [
        r#"storage_upload("p/a", bytes("abc"))"#,
        r#"storage_upload("p/a", bytes("a"))"#,
        r#"storage_delete("p/a")"#,
    ] {
        rt.run(script).unwrap();
    }
    rt.run(object).unwrap();
    assert_ceiling_refuses(&mut rt, r#"storage_upload("p/a", bytes("objects"))"#, limit);

    // A rejected batch must give its reservation back.
    rt.run(r#"storage_delete("p/a")"#).unwrap();
    assert_ceiling_refuses(
        &mut rt,
        "batch {\n  set(\"c/rollback\", {})\n  set(\"c/overflow\", {})\n}",
        limit,
    );
    assert_eq!(rt.run(r#"get("c/rollback")"#).unwrap(), Value::Nil);
    assert_eq!(rt.run(r#"get("c/overflow")"#).unwrap(), Value::Nil);
    rt.run(object).unwrap();
}

#[test]
fn shared_byte_ceiling_can_be_changed_with_set_limits() {
    let script = r#"set("c/a", {v: "document"})
storage_upload("p/a", bytes("object"))"#;
    let upload = r#"storage_upload("p/b", bytes([1]))"#;
    let held = memory_needed(script);
    let needed = held + memory_needed(upload);
    let mut rt = runtime_with(RuntimeLimits::default());
    rt.run(script).unwrap();
    // Changing the limit must neither double-count nor lose what is held.
    for limit in [held, needed - 1] {
        rt.set_limits(with_memory_ceiling(limit));
        assert_ceiling_refuses(&mut rt, upload, limit);
    }
    rt.set_limits(with_memory_ceiling(needed));
    rt.run(upload).unwrap();
}

#[test]
fn a_lowered_byte_ceiling_refuses_growth_but_lets_the_stores_shrink() {
    // #562: a store that is already over a lowered ceiling must be able to
    // delete and shrink its way back under it.
    let mut rt = runtime_with(RuntimeLimits::default());
    rt.run(
        r#"set("a/delete", {x: "aaaaaaaaaa"})
set("a/set", {x: "aaaaaaaaaa"})
set("a/update", {x: "aaaaaaaaaa"})
set("a/merge", {x: "aaaaaaaaaa"})
storage_upload("o/delete", bytes("aaaaaaaaaa"))
storage_upload("o/replace", bytes("aaaaaaaaaa"))"#,
    )
    .unwrap();
    let usage = rt.usage();
    rt.set_limits(with_memory_ceiling(10));
    assert_eq!(rt.usage(), usage, "set_limits must not touch the counters");

    for growth in [
        r#"set("a/new", {x: 1})"#,
        r#"set("a/set", {x: "aaaaaaaaaaa"})"#,
        r#"update("a/update", {y: 1})"#,
        r#"set("a/merge", {y: 1}, merge: true)"#,
        r#"storage_upload("o/new", bytes("a"))"#,
        r#"storage_upload("o/replace", bytes("aaaaaaaaaaa"))"#,
        "batch {\n  delete(\"a/delete\")\n  set(\"a/new\", {x: 1})\n}",
    ] {
        assert_ceiling_refuses(&mut rt, growth, 10);
    }
    assert!(
        matches!(rt.run(r#"get("a/delete")"#).unwrap(), Value::Map(_)),
        "a refused batch must also undo its shrinking writes"
    );

    for same_size_or_smaller in [
        r#"set("a/set", {x: "bbbbbbbbbb"})"#,
        r#"set("a/set", {x: "b"})"#,
        r#"update("a/update", {x: "b"})"#,
        r#"set("a/merge", {x: "b"}, merge: true)"#,
        r#"storage_upload("o/replace", bytes("b"))"#,
        r#"delete("a/delete")"#,
        r#"storage_delete("o/delete")"#,
    ] {
        rt.run(same_size_or_smaller).unwrap();
    }

    let left = memory_needed(
        r#"set("a/set", {x: "b"})
set("a/update", {x: "b"})
set("a/merge", {x: "b"})
storage_upload("o/replace", bytes("b"))"#,
    );
    let upload = r#"storage_upload("o/new", bytes("abc"))"#;
    let limit = left + memory_needed(upload);
    rt.set_limits(with_memory_ceiling(limit));
    rt.run(upload).unwrap();
    assert_ceiling_refuses(&mut rt, r#"storage_upload("o/new", bytes("abcd"))"#, limit);
}

#[test]
fn a_seeded_backend_over_the_ceiling_can_shrink() {
    let mut fs = InMemoryFirestore::default();
    for path in ["a/1", "a/2"] {
        let data = [("x".to_string(), Value::from("a".repeat(20)))].into();
        let write = WriteOp::set(path.parse().unwrap(), data).unwrap();
        fs.apply(vec![write]).unwrap();
    }
    let set = r#"set("a/3", {x: "b"})"#;
    let limit = memory_needed(set);
    let mut rt = Runtime::with_limits(fs, with_memory_ceiling(limit));
    assert_ceiling_refuses(&mut rt, set, limit);
    rt.run(r#"delete("a/1")"#).unwrap();
    rt.run(r#"delete("a/2")"#).unwrap();
    rt.run(set).unwrap();
}

#[test]
fn references_and_queries_count_what_they_hold() {
    // #548: these variants used to be free leaves, so copying one into an
    // array held any amount of memory for one node and zero bytes apiece.
    let nodes = |max| RuntimeLimits::default().with_max_value_nodes(max);
    let bytes = |max| RuntimeLimits::default().with_max_value_bytes(max);
    for (setup, exact, one_less, message) in [
        // Array root + 2 x (query + filter array + 2 items).
        (
            r#"col("c").where("f", "==", [1, 2])"#,
            nodes(9),
            nodes(8),
            "value node limit exceeded (max 8)",
        ),
        // Array root + 2 x (query + 2 order_by entries).
        (
            r#"col("c").order_by("a").order_by("b")"#,
            nodes(7),
            nodes(6),
            "value node limit exceeded (max 6)",
        ),
        (
            r#"doc("users/a")"#,
            bytes(14),
            bytes(13),
            "value byte limit exceeded (max 13)",
        ),
        (
            r#"col("users")"#,
            bytes(10),
            bytes(9),
            "value byte limit exceeded (max 9)",
        ),
        (
            r#"col_group("users")"#,
            bytes(10),
            bytes(9),
            "value byte limit exceeded (max 9)",
        ),
        // 2 x ("users" + "age" + "name" + "x").
        (
            r#"col("users").order_by("age").where("name", "==", "x")"#,
            bytes(26),
            bytes(25),
            "value byte limit exceeded (max 25)",
        ),
    ] {
        let src = format!("r = {setup}\n[r, r].len()");
        let out = runtime_with(exact).run(&src);
        assert_eq!(out.unwrap(), Value::Int(2), "{setup}");
        let err = runtime_with(one_less).run(&src).unwrap_err();
        assert_budget_error(err, message);
        let rescued = format!("r = {setup}\ntry {{ [r, r] }} rescue {{ 0 }}");
        let err = runtime_with(one_less).run(&rescued).unwrap_err();
        assert_budget_error(err, message);
    }
}

#[test]
fn queries_cannot_smuggle_operands_past_the_node_budget() {
    let limits = RuntimeLimits::default()
        .with_max_value_nodes(2000)
        .with_max_live_binding_nodes(5000);
    let err = runtime_with(limits)
        .run("big = range(1500)\nrange(50).map { |i| col(\"c\").where(\"f\", \"==\", big) }")
        .unwrap_err();
    assert_budget_error(err, "value node limit exceeded (max 2000)");
}

#[test]
fn live_bindings_count_reference_paths() {
    let src = "a = doc(\"users/a\")\nb = doc(\"users/b\")\n0";
    let limits = |max| RuntimeLimits::default().with_max_live_binding_bytes(max);
    assert_eq!(runtime_with(limits(14)).run(src).unwrap(), Value::Int(0));
    let err = runtime_with(limits(13)).run(src).unwrap_err();
    assert_budget_error(err, "live binding byte limit exceeded (max 13)");
}

#[test]
fn auth_sessions_count_their_user_fields_and_tokens() {
    let email = format!("{}@b.com", "a".repeat(200));
    let src =
        format!("s = auth_sign_up(\"{email}\", \"password\")\nrange(1000).map {{ |x| s }}.len()");
    let limits = RuntimeLimits::default()
        .with_max_string_bytes(1000)
        .with_max_value_bytes(1000);
    let err = runtime_with(limits).run(&src).unwrap_err();
    assert_budget_error(err, "value byte limit exceeded (max 1000)");

    // A backend may return profile fields the script never supplied, so the
    // per-string limit has to cover them as well.
    let sign_in_with_string_limit = |max| {
        let mut auth = flare::InMemoryAuth::default();
        auth.seed_user(
            flare::AuthUser {
                uid: "u".into(),
                email: "a@b.com".into(),
                email_verified: true,
                display_name: Some("n".repeat(100)),
                photo_url: None,
                disabled: false,
                created_at: None,
                last_login_at: None,
                provider_id: None,
            },
            "password",
        );
        let services = flare::Services::in_memory().with_auth(auth);
        let limits = RuntimeLimits::default().with_max_string_bytes(max);
        Runtime::from_services_with_limits(services, limits)
            .run("auth_sign_in(\"a@b.com\", \"password\")\n0")
    };
    assert_eq!(sign_in_with_string_limit(100).unwrap(), Value::Int(0));
    let err = sign_in_with_string_limit(99).unwrap_err();
    assert_budget_error(err, "string size limit exceeded (max 99)");
}

#[test]
fn a_lowered_live_binding_limit_still_lets_the_repl_shrink_a_binding() {
    let mut rt = runtime_with(RuntimeLimits::default());
    rt.set_repl_mode(true);
    rt.run("s = \"xxxxxxxxxx\"\nt = \"yyyyyyyyyy\"").unwrap();
    rt.set_limits(RuntimeLimits::default().with_max_live_binding_bytes(5));

    rt.run("s = \"xxxx\"").unwrap();
    let err = rt.run("s = \"xxxxx\"").unwrap_err();
    assert_budget_error(err, "live binding byte limit exceeded (max 5)");
    assert_eq!(rt.run("s").unwrap(), Value::Str("xxxx".into()));
}
