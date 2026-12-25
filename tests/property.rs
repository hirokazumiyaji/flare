mod common;

use common::query_model::{arb_case, arb_field_value, arb_scalar, Key};
use common::script_model::{Counters, Documents, Failure, Script};
use common::value_model::{
    arb_input, arb_json, arb_json_with, arb_text, size, to_json, Size, EXPRESSIONS,
};
use flare::firestore::{QueryCandidates, WriteOp};
use flare::value::{CollectionGroupRef, QueryRef, Timestamp, Value};
use flare::{
    run_script_with_services, ErrorKind, FlareError, InMemoryAuth, InMemoryIo, InMemoryStorage,
    Runtime, RuntimeLimits, Services,
};
use flare::{DocumentPath, Firestore, InMemoryFirestore};
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::time::Duration;

/// Firestore が保存できる Timestamp の秒範囲(0001-01-01〜9999-12-31 UTC)。
///
/// write の共有 validator は範囲外の Timestamp を両 backend で拒否するため、
/// `InMemoryFirestore::apply` に書き込む値の生成器はこの範囲に制限する。
fn arb_timestamp_seconds() -> impl Strategy<Value = i64> {
    -62_135_596_800i64..253_402_300_800i64
}

fn arb_leaf_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        any::<String>().prop_map(Value::from),
        any::<i64>().prop_map(Value::Int),
        any::<bool>().prop_map(Value::Bool),
        Just(Value::Nil),
        arb_timestamp_seconds().prop_map(|s| Value::Timestamp(Timestamp { seconds: s })),
        any::<Vec<u8>>().prop_map(|bytes| Value::Bytes(bytes.into())),
    ]
}

fn arb_field_name() -> impl Strategy<Value = String> {
    "[a-zA-Z][a-zA-Z0-9_]{0,15}"
}

fn arb_value() -> impl Strategy<Value = Value> {
    let leaf = arb_leaf_value();
    leaf.prop_recursive(
        4,  // max depth
        64, // max size
        8,  // items per collection
        |inner| {
            prop_oneof![
                prop::collection::btree_map(arb_field_name(), inner.clone(), 0..8)
                    .prop_map(Value::from),
                prop::collection::vec(
                    prop_oneof![
                        arb_leaf_value(),
                        prop::collection::btree_map(arb_field_name(), inner, 0..8)
                            .prop_map(Value::from)
                    ],
                    0..8
                )
                .prop_map(Value::from),
            ]
        },
    )
}

fn arb_map_value() -> impl Strategy<Value = BTreeMap<String, Value>> {
    prop::collection::btree_map(arb_field_name(), arb_value(), 0..10)
}

/// A backend that implements nothing it does not have to.
struct RequiredMethodsOnly(InMemoryFirestore);

impl Firestore for RequiredMethodsOnly {
    fn get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn std::error::Error>> {
        self.0.get(path)
    }

    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn std::error::Error>> {
        self.0.apply(writes)
    }

    fn run_query(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn std::error::Error>> {
        self.0.run_query(query)
    }

    fn begin_transaction(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.0.begin_transaction()
    }

    fn transaction_get(
        &self,
        path: &DocumentPath,
    ) -> Result<Option<Value>, Box<dyn std::error::Error>> {
        self.0.transaction_get(path)
    }

    fn commit_transaction(
        &mut self,
        writes: Vec<WriteOp>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.0.commit_transaction(writes)
    }

    fn abort_transaction(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.0.abort_transaction()
    }
}

proptest! {
    #[test]
    fn prop_in_memory_firestore_round_trip(data in arb_map_value()) {
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![WriteOp::Set {
            path: "test_col/test_doc".parse().unwrap(),
            data: data.clone(),
            merge: false,
        }])
        .expect("in-memory set must succeed");

        let retrieved = fs
            .get(&"test_col/test_doc".parse().unwrap())
            .expect("in-memory get must succeed")
            .expect("document must exist");

        prop_assert_eq!(retrieved, Value::from(data));
    }

    #[test]
    fn collection_group_selects_documents_owned_by_that_collection(
        levels in prop::collection::vec(
            (
                prop::sample::select(vec!["items", "notes"]),
                prop::sample::select(vec!["items", "a", "b"]),
            ),
            0..8,
        ),
    ) {
        let mut segments = Vec::new();
        let mut writes = Vec::new();
        let mut expected = Vec::new();
        for (collection, document) in levels {
            segments.extend([collection, document]);
            let path: DocumentPath = segments.join("/").parse().unwrap();
            if collection == "items" {
                expected.push(path.clone());
            }
            writes.push(WriteOp::Set {
                path,
                data: BTreeMap::new(),
                merge: false,
            });
        }

        let mut fs = InMemoryFirestore::default();
        fs.apply(writes).unwrap();
        let query = CollectionGroupRef {
            id: "items".parse().unwrap(),
        }.to_query();
        let paths: Vec<_> = fs.run_query_page(&query).unwrap()
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        prop_assert_eq!(fs.count_query(&query).unwrap(), expected.len() as i64);
        prop_assert_eq!(paths, expected);
    }

    /// `tests/firestore_emulator.rs` compares the emulator with the same model.
    #[test]
    fn in_memory_queries_agree_with_the_model(case in arb_case("t/1", "items")) {
        case.check(&mut InMemoryFirestore::default())?;
    }

    #[test]
    fn default_query_methods_agree_with_the_model(case in arb_case("t/1", "items")) {
        case.check(&mut RequiredMethodsOnly(InMemoryFirestore::default()))?;
    }

    /// All scripts of a case run in one `Runtime`: whether they succeed or
    /// fail, they must leave nothing behind but their documents.
    #[test]
    fn scripts_agree_with_the_model(
        scripts in prop::collection::vec(
            (prop::collection::vec(any::<u8>(), 0..300), 0..8, 0.0..1.0),
            1..8,
        ),
    ) {
        let mut runtime = Runtime::new(InMemoryFirestore::default());
        let mut documents = Documents::new();
        for (choices, limited, share) in scripts {
            let script = Script::new(&choices);
            let mut limits = Counters { steps: 2_000, loops: 200 };
            let (_, used) = script.run(&mut documents.clone(), limits);
            match limited {
                1 => limits.steps = (used.steps as f64 * share) as u64,
                2 => limits.loops = (used.loops as f64 * share) as u64,
                _ => {}
            }
            let (expected, used) = script.run(&mut documents, limits);

            let mut runtime_limits = RuntimeLimits::default()
                .with_max_steps(limits.steps)
                .with_max_loop_iterations(limits.loops);
            runtime_limits.max_wall_clock = None;
            runtime.set_limits(runtime_limits);
            let result = runtime.run(&script.to_string()).map_err(|error| {
                let error = error.downcast_ref::<FlareError>().expect("a FlareError");
                Failure { kind: error.kind, message: error.message.clone() }
            });
            prop_assert_eq!(result, expected.map(Value::Int), "{}", script);
            let usage = runtime.usage();
            let usage = Counters { steps: usage.steps, loops: usage.loop_iterations };
            prop_assert_eq!(usage, used, "{}", script);

            runtime.set_limits(RuntimeLimits::default());
            let stored = runtime.run(r#"range(3).map { |i| (get("d/#{i}") || {}).n }"#).unwrap();
            let expected = (0..3).map(|i| documents.get(&i).map_or(Value::Nil, |n| Value::Int(*n)));
            prop_assert_eq!(stored, Value::from(expected.collect::<Vec<_>>()), "{}", script);
        }
    }

    #[test]
    fn expressions_agree_with_the_standard_library(input in arb_input()) {
        let io = InMemoryIo::new();
        let mut runtime = Runtime::from_services(Services::in_memory().with_io(io.clone()));
        runtime.set_repl_mode(true);
        for (name, value) in input.variables() {
            io.insert(name, to_json(&value).to_string());
            let read = runtime.run(&format!("{name} = JSON.parse(File.read(\"{name}\"))"));
            prop_assert_eq!(read.unwrap(), value);
        }
        for (expression, model) in EXPRESSIONS {
            let mut run_within = |[nodes, bytes, string, depth]: Size| {
                let limits = RuntimeLimits::default()
                    .with_max_value_nodes(nodes)
                    .with_max_value_bytes(bytes)
                    .with_max_string_bytes(string)
                    .with_max_value_depth(depth);
                runtime.set_limits(limits);
                runtime.run(&format!("try {{ {expression} }} rescue {{ \"rescued\" }}"))
            };
            let expected = model(&input);
            let needed = size(&expected);
            // So much is allowed for the arguments, which are collected first.
            let words: Vec<_> = expression.split(|c: char| !c.is_alphanumeric()).collect();
            let used = input.variables().into_iter().filter(|(name, _)| words.contains(name));
            let arguments = size(&Value::from(used.map(|(_, value)| value).collect::<Vec<_>>()));
            let enough: Size = std::array::from_fn(|k| needed[k].max(arguments[k]));

            let result = run_within(enough).map_err(|error| error.to_string());
            prop_assert_eq!(result, Ok(expected), "{}", expression);
            for k in (0..4).filter(|k| needed[*k] > 0) {
                let mut too_small = enough;
                too_small[k] = needed[k] - 1;
                let error = run_within(too_small).expect_err(expression);
                let error = error.downcast_ref::<FlareError>().expect("a FlareError");
                prop_assert_eq!(&error.kind, &ErrorKind::Budget, "{}: {}", expression, error);
            }
        }
    }

    /// The error names the key, which may read like a limit (#557).
    #[test]
    fn a_repeated_key_is_an_error_that_can_be_rescued(key in arb_text(), value in arb_json()) {
        let name = to_json(&key.as_str().into()).to_string();
        let first = format!("{{{name}: {}, ", to_json(&value));
        let io = InMemoryIo::new();
        io.insert("text", format!("{first}{name}: 1}}"));
        let start = first.chars().count();
        for (format, column) in [("JSON", start + name.chars().count()), ("YAML", start + 1)] {
            let parse = format!("{format}.parse(File.read(\"text\"))");
            let script = format!("try {{ {parse} }} rescue |e| {{ [e.kind, e.message] }}");
            let error = run_script_with_services(&script, Services::in_memory().with_io(io.clone()));
            let reason = format!("duplicate map key \"{key}\" at line 1 column {column}");
            let message = format!("{format}.parse error: {reason}");
            prop_assert_eq!(error.unwrap(), Value::from(vec!["Runtime".into(), message.into()]));
        }
    }

    /// Texts of characters that YAML gives a meaning, or cannot hold as they are.
    #[test]
    fn yaml_parse_reads_what_yaml_generate_writes(
        value in arb_json_with(
            "(<<|~|null|true|[0-9]e9|0x1|[-?:,\\[\\]{}#&*!|>'\"%@`.+01a\u{e9} \n\t\r\u{1}\u{85}\u{a0}\u{2028}\u{feff}\u{1f600}]){0,4}",
        ),
    ) {
        let io = InMemoryIo::new();
        io.insert("value", to_json(&value).to_string());
        let script = r#"YAML.parse(YAML.generate(JSON.parse(File.read("value"))))"#;
        let services = Services::in_memory().with_io(io);
        prop_assert_eq!(run_script_with_services(script, services).unwrap(), value);
    }

    #[test]
    fn timestamps_agree_with_the_calendar(
        (year, month, day) in prop_oneof![
            4 => (0..=9999i64, 1..=12usize, 1..=31i64),
            1 => Just((0, 12, 31)),
            1 => Just((1, 1, 1)),
            1 => Just((9999, 12, 31)),
        ],
        time in 0..86_400i64,
        offset in -1439..=1439i64,
    ) {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let february = if leap { 29 } else { 28 };
        let months = [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        // Year 0 is a leap year. 1970-01-01 is day 719,528 of the calendar.
        let years = year * 365 + (year + 3) / 4 - (year + 99) / 100 + (year + 399) / 400;
        let days = years + months[..month - 1].iter().sum::<i64>() + day - 1 - 719_528;
        let utc = days * 86_400 + time;

        let clock = format!("{:02}:{:02}:{:02}", time / 3600, time / 60 % 60, time % 60);
        let text = format!("{year:04}-{month:02}-{day:02}T{clock}");
        let sign = if offset < 0 { '-' } else { '+' };
        let zone = format!("{sign}{:02}:{:02}", offset.abs() / 60, offset.abs() % 60);
        // The years 1 to 9999, in UTC.
        let supported = |seconds: i64| {
            day <= months[month - 1] && (-62_135_596_800..253_402_300_800).contains(&seconds)
        };
        let parsed = flare::run_script(&format!("timestamp(\"{text}{zone}\").to_unix()"));
        let there = utc - offset * 60;
        prop_assert_eq!(parsed.ok(), supported(there).then_some(Value::Int(there)));

        prop_assume!(day <= months[month - 1]);
        let shown = flare::run_script(&format!("timestamp({utc}).to_rfc3339()"));
        let expected = Value::from(format!("{text}+00:00"));
        prop_assert_eq!(shown.ok(), supported(utc).then_some(expected));
    }

    #[test]
    fn arrays_are_sorted_in_the_order_of_queries(
        items in prop::collection::vec(arb_field_value(arb_scalar()), 0..24),
    ) {
        let mut firestore = InMemoryFirestore::default();
        let writes = items.iter().enumerate().map(|(index, item)| WriteOp::Set {
            path: format!("t/{index}").parse().unwrap(),
            data: BTreeMap::from([("item".to_string(), item.clone())]),
            merge: false,
        });
        firestore.apply(writes.collect()).unwrap();
        let script = r#"col("t").get().map { |row| row.item }.sort()"#;
        let sorted = flare::run_script_with_firestore(script, firestore).unwrap();
        let mut expected = items;
        expected.sort_by_key(Key::of);
        prop_assert_eq!(sorted, Value::from(expected));
    }
}

#[cfg(feature = "emulator")]
proptest! {
    #[test]
    fn prop_emulator_codec_round_trip(val in arb_value()) {
        use flare::firestore::{decode_field_value_bounded, encode_field_value_bounded};

        let encoded = encode_field_value_bounded("test", &val, 0, 100)
            .expect("encoding valid Value within depth should succeed");
        let decoded = decode_field_value_bounded(&encoded, "projects/test/databases/(default)", 0, 100)
            .expect("decoding should succeed");
        prop_assert_eq!(decoded, val);
    }
}

/// Small, mostly-but-not-always valid programs drawn from the shapes the
/// fuzz corpus seeds exercise: binary expressions, assignments, builtin
/// calls, `if` / `while` / `try`, array/map literals, method chains. The
/// generator is deliberately noisy (random identifiers, mismatched arities,
/// stray tokens) so the test covers parse errors and runtime errors as well
/// as successful runs.
fn arb_small_program() -> impl Strategy<Value = String> {
    let atom = prop_oneof![
        Just("1".to_string()),
        Just("0".to_string()),
        Just("-1".to_string()),
        Just("\"x\"".to_string()),
        Just("true".to_string()),
        Just("false".to_string()),
        Just("nil".to_string()),
        Just("[1, 2, 3]".to_string()),
        Just("{a: 1, b: 2}".to_string()),
        Just("now()".to_string()),
    ];
    let expr = atom.prop_recursive(3, 32, 4, |inner| {
        let bin_op = prop_oneof![
            Just("+".to_string()),
            Just("-".to_string()),
            Just("*".to_string()),
            Just("/".to_string()),
            Just("==".to_string()),
            Just("!=".to_string()),
            Just("<".to_string()),
            Just(">".to_string()),
            Just("&&".to_string()),
            Just("||".to_string()),
        ];
        prop_oneof![
            (inner.clone(), bin_op.clone(), inner.clone())
                .prop_map(|(l, op, r)| format!("({l} {op} {r})")),
            inner.clone().prop_map(|e| format!("!({e})")),
            inner.clone().prop_map(|e| format!("len({e})")),
            inner.clone().prop_map(|e| format!("to_s({e})")),
            inner.clone().prop_map(|e| format!("inspect({e})")),
            (inner.clone(), inner.clone()).prop_map(|(c, b)| format!("if {c} {{ {b} }}")),
            (inner.clone(), inner.clone(), inner.clone())
                .prop_map(|(c, a, b)| format!("if {c} {{ {a} }} else {{ {b} }}")),
            inner
                .clone()
                .prop_map(|e| format!("try {{ {e} }} rescue |e| {{ e }}")),
            inner
                .clone()
                .prop_map(|e| format!("[{e}, {e}, {e}].map {{ |x| x }}")),
        ]
    });
    prop::collection::vec(expr, 1..6).prop_map(|stmts| stmts.join("\n"))
}

fn make_runtime(limits: RuntimeLimits) -> Runtime<InMemoryFirestore, InMemoryStorage> {
    let services = Services::in_memory()
        .with_io(InMemoryIo::new())
        .with_auth(InMemoryAuth::new());
    Runtime::from_services_with_limits(services, limits)
}

/// 予算の不変条件。小さい上限の下で任意の生成プログラムを実行しても、
///
/// 1. 実行は Ok か FlareError で終わる(panic しない)。
/// 2. エラーの場合は種別が Lex/Parse/Runtime/Backend のどれかで、
///    Runtime/Backend は位置情報(span)を持つ。
/// 3. `usage.steps` が設定した `max_steps` を越えない。
/// 4. `usage.elapsed` が壁時計予算の K 倍を越えない(1 ステップ分の
///    超過は許容するが、無制限に走り続けない)。
///
/// 意図的に遅い(または確保の多い)ビルトインを入れると、ここか fuzz の
/// `run_script` ターゲットが先に落ちる。
fn assert_budget_invariants(source: &str) -> Result<(), proptest::test_runner::TestCaseError> {
    const MAX_STEPS: u64 = 2_000;
    const WALL_CLOCK_MS: u64 = 50;
    const WALL_CLOCK_SLOP: u32 = 50;

    let limits = RuntimeLimits::default()
        .with_max_steps(MAX_STEPS)
        .with_max_wall_clock_ms(WALL_CLOCK_MS)
        .with_max_loop_iterations(200);
    let mut runtime = make_runtime(limits);

    let result = runtime.run(source);
    let usage = runtime.usage();

    if let Err(err) = &result {
        let flare_err = err.downcast_ref::<FlareError>().ok_or_else(|| {
            proptest::test_runner::TestCaseError::fail(format!(
                "runtime returned a non-FlareError: {err}"
            ))
        })?;
        match flare_err.kind {
            ErrorKind::Lex | ErrorKind::Parse => {}
            ErrorKind::Runtime | ErrorKind::Backend | ErrorKind::Budget => {
                prop_assert!(
                    flare_err.span.is_some(),
                    "runtime/backend/budget error without span: {flare_err}\nsource={source:?}"
                );
            }
            _ => {}
        }
    }

    prop_assert!(
        usage.steps <= MAX_STEPS,
        "usage.steps={} exceeded MAX_STEPS={} (source={:?})",
        usage.steps,
        MAX_STEPS,
        source
    );
    let budget = Duration::from_millis(WALL_CLOCK_MS);
    prop_assert!(
        usage.elapsed <= budget * WALL_CLOCK_SLOP,
        "usage.elapsed={:?} exceeded {}x wall-clock budget ({:?}) (source={:?})",
        usage.elapsed,
        WALL_CLOCK_SLOP,
        budget,
        source
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        max_shrink_iters: 256,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_budget_invariants_hold_for_generated_programs(source in arb_small_program()) {
        assert_budget_invariants(&source)?;
    }

    /// `str::from_utf8` が通る任意のバイト列も fuzz の `run_script`
    /// ターゲットと同じように予算の不変条件を満たす。lex/parse エラー
    /// が大半になるが、どの入力でも panic しないことを確かめる。
    #[test]
    fn prop_budget_invariants_hold_for_arbitrary_text(source in "\\PC{0,256}") {
        assert_budget_invariants(&source)?;
    }
}
