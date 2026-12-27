use flare::{run_script, run_script_with_limits, RuntimeLimits, Value};

#[test]
fn string_affixes_remove_one_literal_match_without_changing_the_source() {
    for (source, expected) in [
        (r#""users/a".delete_prefix("users/")"#, "a"),
        (r#""orders.csv".delete_suffix(".csv")"#, "orders"),
        (r#""日本/🙂".delete_prefix("日本/")"#, "🙂"),
        (r#""日本🙂".delete_suffix("🙂")"#, "日本"),
        (r#""xusers/a".delete_prefix("users/")"#, "xusers/a"),
        (
            r#""orders.csv.bak".delete_suffix(".csv")"#,
            "orders.csv.bak",
        ),
        (r#""aaaa".delete_prefix("aa")"#, "aa"),
        (r#""aaaa".delete_suffix("aa")"#, "aa"),
        (r#""a.b".delete_prefix("a.")"#, "b"),
        (r#""a.b".delete_suffix(".b")"#, "a"),
        (
            r#""日本/🙂.csv".delete_prefix("日本/").delete_suffix(".csv")"#,
            "🙂",
        ),
        ("\"e\u{301}\".delete_prefix(\"é\")", "e\u{301}"),
    ] {
        assert_eq!(
            run_script(source).unwrap(),
            Value::from(expected),
            "{source}"
        );
    }
    for method in ["delete_prefix", "delete_suffix"] {
        for (input, affix, expected) in [
            ("日本🙂", "", "日本🙂"),
            ("日本🙂", "missing", "日本🙂"),
            ("日本🙂", "日本🙂", ""),
            ("", "", ""),
            ("", "日本🙂", ""),
            ("a", "aa", "a"),
        ] {
            let source = format!(r#"s = "{input}"; [s.{method}("{affix}"), s]"#);
            assert_eq!(
                run_script(&source).unwrap(),
                Value::from(vec![Value::from(expected), Value::from(input)]),
                "{source}"
            );
        }
    }
}

#[test]
fn string_affixes_require_one_string_and_reject_keywords_and_blocks() {
    for method in ["delete_prefix", "delete_suffix"] {
        for (arguments, expected) in [
            ("()", "missing positional arguments"),
            ("(\"a\", missing)", "too many positional arguments"),
            ("(nil)", "must be a string"),
            ("(1)", "must be a string"),
            (
                "(\"a\", affix: missing)",
                "unknown keyword arguments: affix",
            ),
            ("(\"a\") { missing }", "does not take a block"),
        ] {
            let source = format!(r#""abc".{method}{arguments}"#);
            let err = run_script(&source).unwrap_err();
            assert!(err.to_string().contains(expected), "{source}: {err}");
        }
    }
}

#[test]
fn string_affixes_use_existing_value_limits() {
    for method in ["delete_prefix", "delete_suffix"] {
        for affix in ["日本", "", "🙂"] {
            let source = format!(r#""日本日本".{method}("{affix}")"#);
            assert!(run_script_with_limits(
                &source,
                RuntimeLimits::default()
                    .with_max_string_bytes(12)
                    .with_max_value_bytes(12)
                    .with_max_value_nodes(1)
            )
            .is_ok());
            for (limits, expected) in [
                (
                    RuntimeLimits::default().with_max_string_bytes(11),
                    "string size limit exceeded",
                ),
                (
                    RuntimeLimits::default().with_max_value_bytes(11),
                    "value byte limit exceeded",
                ),
            ] {
                let err = run_script_with_limits(&source, limits).unwrap_err();
                assert!(err.to_string().contains(expected), "{source}: {err}");
            }
        }
    }
}
