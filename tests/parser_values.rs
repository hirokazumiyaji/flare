use flare::lexer::{lex, lex_spanned, Token};
use flare::limits::ParserLimits;
use flare::parser::Parser;
use flare::{run_script, FlareError, Span};

#[test]
fn positional_lookahead_preserves_names_and_nested_interpolations() {
    let source = r##"
        fn fields(a, b, c, d, e) { [a, b, c, d, e] }
        person = "Ada"
        d = 4
        fields(
            person
                .upcase,
            "outer #{"inner #{person}"}",
            {"": "", "名前": person, person:},
            d
            :,
            e: [person].map { |name| name.downcase },
        )
    "##;
    let value = run_script(source).unwrap();
    let expected = run_script(
        r#"["ADA", "outer inner Ada", {"": "", "名前": "Ada", person: "Ada"}, 4, ["ada"]]"#,
    )
    .unwrap();
    assert_eq!(value, expected);
}

#[test]
fn consumed_input_still_counts_towards_the_source_token_limit() {
    let source = r##"f("a#{1 + 2}")"##;
    for mut parser in [
        Parser::new(lex(source).unwrap()),
        Parser::from_spanned(lex_spanned(source).unwrap()),
    ] {
        assert_eq!(parser.parse_program().unwrap().len(), 1);
        assert!(parser.parse_program().unwrap().is_empty());
        let limits = ParserLimits {
            max_tokens: Some(7),
            ..ParserLimits::default()
        };
        let error = parser.with_limits(limits).parse_program().unwrap_err();
        assert!(
            error.to_string().contains("token limit exceeded"),
            "{error}"
        );
    }
}

#[test]
fn missing_ident_and_invalid_keys_keep_their_positions() {
    for (source, col, message) in [
        (r#"row."name""#, 5, "expected ident, got string"),
        (r##"{"x#{1}": 2}"##, 2, "interpolation is not allowed"),
        (r#"{x: 1, "x": 2}"#, 8, "duplicate map key: x"),
    ] {
        let error = Parser::from_spanned(lex_spanned(source).unwrap())
            .parse_program()
            .unwrap_err();
        let error = error.downcast_ref::<FlareError>().unwrap();
        assert_eq!(error.span, Some(Span::new(1, col)), "{source}");
        assert!(error.message.contains(message), "{source}: {error}");
    }
}

#[test]
fn plain_and_spanned_inputs_report_only_the_positions_they_have() {
    let source = "\n  row.1";
    let mut plain = Parser::new(lex(source).unwrap());
    let mut spanned = Parser::from_spanned(lex_spanned(source).unwrap());
    let error = |parser: &mut Parser| {
        parser
            .parse_program()
            .unwrap_err()
            .downcast::<FlareError>()
            .unwrap()
    };
    let plain = error(&mut plain);
    let spanned = error(&mut spanned);
    assert_eq!(plain.span, None);
    assert_eq!(spanned.span, Some(Span::new(2, 7)));
    assert_eq!(plain.message, spanned.message);

    let source = r##""#{1 + }""##;
    for mut parser in [
        Parser::new(lex(source).unwrap()),
        Parser::from_spanned(lex_spanned(source).unwrap()),
    ] {
        assert_eq!(error(&mut parser).span, Some(Span::new(1, 8)));
    }
}

#[test]
fn public_token_streams_need_no_explicit_eof() {
    let mut parser = Parser::new(vec![Token::Ident("value".into())]);
    let program = parser.parse_program().unwrap();
    assert_eq!(program.len(), 1);
}
