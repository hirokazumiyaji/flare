use flare::{
    run_script, run_script_with_limits, run_script_with_services, ErrorKind, FlareError,
    ProjectConfig, RuntimeLimits, Services, Value,
};

#[test]
fn count_length_matches_and_truthy_results_without_services() {
    let value = run_script_with_services(
        r#"
        xs = [nil, false, nil, 0, "", {k: [1]}, {k: [1]}]
        [xs.count, xs.count(), xs.count(nil), xs.count(false), xs.count({k: [1]}),
         xs.count { |x| x }, xs.select { |x| x }.size, xs.size,
         [].count(0), [].count { |x| raise("never") }]
        "#,
        Services::empty(ProjectConfig::default()),
    )
    .unwrap();
    assert_eq!(value.inspect(), "[7, 7, 2, 1, 2, 4, 4, 7, 0, 0]");
}

#[test]
fn count_visits_in_order_and_keeps_query_count_separate() {
    let value = run_script(
        r#"
        set("sales/a", {paid: true, id: 1})
        set("sales/b", {paid: false, id: 2})
        set("sales/c", {paid: true, id: 3})
        set("calls/log", {n: 0})
        q = col("sales").order_by("id")
        total = q.get.count { |row|
            set("calls/log", {n: 10 * get("calls/log").n + row.id})
            row.paid
        }
        [q.count, total, get("calls/log").n]
    "#,
    )
    .unwrap();
    assert_eq!(value.inspect(), "[3, 2, 123]");
}

#[test]
fn a_value_takes_priority_and_the_block_is_skipped() {
    let value = run_script(
        r#"
        set("calls/needle", {n: 0})
        fn needle() {
            set("calls/needle", {n: get("calls/needle").n + 1})
            2
        }
        n = [2, 1, 2].count(needle()) { |x| raise("not called") }
        [n, get("calls/needle").n]
    "#,
    )
    .unwrap();
    assert_eq!(value.inspect(), "[2, 1]");
}

#[test]
fn count_checks_arity_before_evaluating_arguments_even_on_empty_input() {
    for (suffix, message) in [
        (r#"(raise("early"), 0)"#, "too many positional"),
        (r#"(n: raise("early"))"#, "unknown keyword"),
        (r#"(raise("early")) { || true }"#, "block expects"),
        (" { |x, y| true }", "block expects"),
    ] {
        let err = run_script(&format!("[].count{suffix}")).unwrap_err();
        assert!(err.to_string().contains(message), "{suffix}: {err}");
    }
}

#[test]
fn count_stops_on_return_and_error() {
    let value = run_script(
        r#"
        fn stop() {
            [1, 2, 3].count { |x|
                return 17 if x == 2
                raise "late" if x == 3
                true
            }
            99
        }
        stop()
    "#,
    )
    .unwrap();
    assert_eq!(value, Value::Int(17));
    let error = run_script(r#"[1, 2].count { |x| raise "first" if x == 1 }"#).unwrap_err();
    assert!(error.to_string().contains("first"), "{error}");
}

#[test]
fn count_charges_only_scanned_elements() {
    let limits = |n| RuntimeLimits::default().with_max_loop_iterations(n);
    assert_eq!(
        run_script_with_limits("[1, 2, 3].count", limits(0)).unwrap(),
        Value::Int(3)
    );
    for source in ["[1, 2, 1].count(1)", "[1, 2, 1].count { |x| x == 1 }"] {
        assert_eq!(
            run_script_with_limits(source, limits(3)).unwrap(),
            Value::Int(2)
        );
        let error =
            run_script_with_limits(&format!("try {{ {source} }} rescue {{ 0 }}"), limits(2))
                .unwrap_err();
        assert_eq!(
            error.downcast_ref::<FlareError>().unwrap().kind,
            ErrorKind::Budget
        );
        assert!(
            error.to_string().contains("loop iteration"),
            "{source}: {error}"
        );
    }
}
