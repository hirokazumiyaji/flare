use flare::lexer::{lex, lex_spanned, lex_with_limits, Token};
use flare::limits::ParserLimits;
use flare::{run_script, run_script_with_limits, ErrorKind, FlareError, RuntimeLimits, Value};

#[test]
fn decimal_grouping_lexer_preserves_tokens_and_positions() {
    let tokens = lex_spanned("0_0_7 - 1_000\r\n_1").unwrap();
    let expected = [
        (Token::Int(7), 1, 1),
        (Token::Minus, 1, 7),
        (Token::Int(1000), 1, 9),
        (Token::Newline, 1, 14),
        (Token::Ident("_1".into()), 2, 1),
        (Token::Eof, 2, 3),
    ];
    for (actual, (token, line, col)) in tokens.iter().zip(&expected) {
        assert_eq!(&actual.token, token);
        assert_eq!((actual.span.line, actual.span.col), (*line, *col));
    }
    assert_eq!(tokens.len(), expected.len());
}

#[test]
fn decimal_grouping_errors_point_at_the_invalid_separator() {
    for (source, position) in [
        ("1_", "1:2"),
        ("1__000", "1:2"),
        ("1_000_", "1:6"),
        ("1_foo", "1:2"),
        ("1_２", "1:2"),
        ("1_\n000", "1:2"),
        ("1_\r\n000", "1:2"),
        ("1_ 000", "1:2"),
        ("-1_", "1:3"),
        ("\n  1__0", "2:4"),
        ("\"#{1_}\"", "1:5"),
    ] {
        for err in [lex(source).unwrap_err(), run_script(source).unwrap_err()] {
            assert_eq!(
                err.downcast_ref::<FlareError>().unwrap().kind,
                ErrorKind::Lex
            );
            assert_eq!(
                err.to_string(),
                format!("{position}: integer separator must be between digits"),
                "{source:?}"
            );
        }
    }
}

#[test]
fn decimal_grouping_preserves_decimal_and_i64_semantics() {
    for (source, expected) in [
        ("1_000_000", 1_000_000),
        ("1_2_34", 1234),
        ("0_010", 10),
        ("000000000000000000000000000000000000001", 1),
        ("-1_000", -1000),
        ("9_223_372_036_854_775_807", i64::MAX),
        ("0 - 9_223_372_036_854_775_807 - 1", i64::MIN),
    ] {
        assert_eq!(
            run_script(source).unwrap(),
            Value::Int(expected),
            "{source}"
        );
    }
    for source in [
        "9223372036854775808",
        "9_223_372_036_854_775_808",
        "-9_223_372_036_854_775_808",
        "99_999_999_999_999_999_999",
    ] {
        let err = run_script(source).unwrap_err();
        assert_eq!(
            err.downcast_ref::<FlareError>().unwrap().kind,
            ErrorKind::Lex
        );
        assert!(
            err.to_string().contains("integer literal out of range"),
            "{err}"
        );
    }
    let err = run_script("9_223_372_036_854_775_807 + 1").unwrap_err();
    assert!(err.to_string().contains("integer overflow"), "{err}");
}

#[test]
fn decimal_grouping_works_in_scripts_without_changing_to_i() {
    assert_eq!(
        run_script("_1 = -1_000\namount = 1_000_000\n\"#{amount + _1}\"").unwrap(),
        Value::from("999000")
    );
    assert_eq!(run_script("\"#{1_000}\"").unwrap(), Value::from("1000"));
    assert_eq!(run_script("1_000\n2_000").unwrap(), Value::Int(2000));
    assert_eq!(run_script("1_000.to_i()").unwrap(), Value::Int(1000));
    assert_eq!(run_script("to_i(1_000)").unwrap(), Value::Int(1000));
    assert_eq!(run_script("\"0010\".to_i()").unwrap(), Value::Int(10));
    for source in ["\"1_000\".to_i()", "to_i(\"1_000\")"] {
        let err = run_script(source).unwrap_err();
        assert!(err.to_string().contains("invalid integer: 1_000"), "{err}");
    }
}

#[test]
fn decimal_grouping_counts_as_one_token_including_interpolation() {
    let limits = ParserLimits {
        max_tokens: Some(1),
        ..ParserLimits::default()
    };
    assert_eq!(
        lex_with_limits("1_000_000", limits).unwrap(),
        vec![Token::Int(1_000_000), Token::Eof]
    );
    let err = lex_with_limits("1_000\n2_000", limits).unwrap_err();
    assert_eq!(err.to_string(), "1:6: token limit exceeded (max 1)");
    assert_eq!(
        run_script_with_limits("1_000_000", RuntimeLimits::default().with_max_tokens(1)).unwrap(),
        Value::Int(1_000_000)
    );
    assert_eq!(
        run_script_with_limits("\"#{1_000}\"", RuntimeLimits::default().with_max_tokens(3))
            .unwrap(),
        Value::from("1000")
    );
    let err = run_script_with_limits("\"#{1_000}\"", RuntimeLimits::default().with_max_tokens(2))
        .unwrap_err();
    assert_eq!(err.to_string(), "1:1: token limit exceeded (max 2)");
}
