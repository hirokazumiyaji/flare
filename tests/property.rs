mod common;

use common::query_model::{arb_case, arb_field_value, arb_scalar, Key};
use common::script_model::{Counters, Documents, Failure, Script};
use flare::firestore::{QueryCandidates, WriteOp};
use flare::value::{CollectionGroupRef, QueryRef, Timestamp, Value};
use flare::{
    ErrorKind, FlareError, InMemoryAuth, InMemoryIo, InMemoryStorage, Runtime, RuntimeLimits,
    Services,
};
use flare::{Firestore, InMemoryFirestore};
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
    fn get(&self, path: &str) -> Result<Option<Value>, Box<dyn std::error::Error>> {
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

    fn transaction_get(&self, path: &str) -> Result<Option<Value>, Box<dyn std::error::Error>> {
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
            path: "test_col/test_doc".to_string(),
            data: data.clone(),
            merge: false,
        }])
        .expect("in-memory set must succeed");

        let retrieved = fs
            .get("test_col/test_doc")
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
            let path = segments.join("/");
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
        let query = CollectionGroupRef { id: "items".into() }.to_query();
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
    fn arrays_are_sorted_in_the_order_of_queries(
        items in prop::collection::vec(arb_field_value(arb_scalar()), 0..24),
    ) {
        let mut firestore = InMemoryFirestore::default();
        let writes = items.iter().enumerate().map(|(index, item)| WriteOp::Set {
            path: format!("t/{index}"),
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
