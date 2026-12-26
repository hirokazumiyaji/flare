//! Shared Firestore parity scripts. Each case builds a script and the value
//! that it must return with `InMemoryFirestore` and with the emulator. The
//! emulator tests run every case with both; `tests/in_memory.rs` runs them
//! with the in-memory backend, so that they also run without an emulator.

use crate::common::{test_collection, unique};
use crate::map;
use flare::Value;

#[allow(dead_code)]
pub const PARITY_CASES: &[fn() -> (String, Value)] = &[
    query_field_paths,
    where_compare,
    dotted_field_path_update,
    replacement_set_non_simple_transform_keys,
    delete_field_and_increment,
    extended_query,
    first_document_on_page,
    membership_null_and_empty_array_queries,
    value_validation_valid_write,
    merge_set_expands_nested_map_to_leaf_paths,
];

fn first_document_on_page() -> (String, Value) {
    let group = unique("orders");
    let collection = format!("users/{group}/{group}");
    let script = format!(
        r#"set("{collection}/a", {{n: 2}})
set("{collection}/b", {{n: 3}})
set("{collection}/c", {{n: 1}})
orders = col("{collection}")
page = orders.where("n", ">=", 1).order_by("n", "desc").offset(1).limit(2)
[
  orders.first()["__name__"],
  col_group("{group}").first()["__name__"],
  page.first().n,
  page.get().len(),
  orders.where("n", "==", 4).first(),
  orders.offset(3).first(),
  orders.limit(0).first()
]"#
    );
    let first = Value::from(format!("{collection}/a"));
    let expected = Value::from(vec![
        first.clone(),
        first,
        Value::Int(2),
        Value::Int(2),
        Value::Nil,
        Value::Nil,
        Value::Nil,
    ]);
    (script, expected)
}

fn query_field_paths() -> (String, Value) {
    let run = unique("qfp");
    let one = format!("users/{run}/rows/one");
    let two = format!("users/{run}/rows/two");
    let script = format!(
        r#"set("{one}", {{"a-b": 1, "a.b": 2, profile: {{age: 3}}}})
set("{two}", {{"a-b": 9, "a.b": 8, profile: {{age: 1}}}})
[
  col("users/{run}/rows").where("a-b", "==", 1).get()[0]["__name__"],
  col("users/{run}/rows").where("`a.b`", "==", 2).get()[0]["__name__"],
  col("users/{run}/rows").where("profile.age", ">=", 3).get()[0]["__name__"],
  col("users/{run}/rows").where("__name__", "==", "{one}").get().len(),
  col("users/{run}/rows").where("__name__", "==", doc("{two}")).get().len(),
  col("users/{run}/rows").order_by("a-b", "asc").get()[0]["__name__"]
]"#,
    );
    let expected = Value::from(vec![
        Value::from(one.clone()),
        Value::from(one.clone()),
        Value::from(one.clone()),
        Value::Int(1),
        Value::Int(1),
        Value::from(one),
    ]);
    (script, expected)
}

fn where_compare() -> (String, Value) {
    let collection = test_collection("where_compare");
    let script = format!(
        r#"set("{collection}/1", {{name: "alice", created: timestamp(100), active: true}})
set("{collection}/2", {{name: "bob", created: timestamp(200), active: false}})
[
  col("{collection}").where("name", ">", "a").get().len(),
  col("{collection}").where("created", ">", timestamp(150)).get().len(),
  col("{collection}").where("active", ">", false).get().len(),
]"#
    );
    (
        script,
        Value::from(vec![Value::Int(2), Value::Int(1), Value::Int(1)]),
    )
}

fn dotted_field_path_update() -> (String, Value) {
    let path = format!("{}/dotted", test_collection("dotted_field_path_update"));
    let script = format!(
        r#"set("{path}", {{profile: {{name: "a", age: 1}}, n: 5}})
update("{path}", {{"profile.name": "b"}})
set("{path}", {{"profile.age": 2}}, merge: true)
get("{path}")"#
    );
    let expected = map! {
        "profile" => map! {
            "name" => Value::from("b"),
            "age" => Value::Int(2)
        },
        "n" => Value::Int(5)
    };
    (script, expected)
}

/// A replacement `set` treats every map key as one literal field name, so the
/// path of a transform must be quoted unless the name is simple.
fn replacement_set_non_simple_transform_keys() -> (String, Value) {
    let collection = test_collection("replacement_set_dotted_sentinel");
    let script = format!(
        r#"set("{collection}/names", {{"a-b": 1, "1start_digit": 2, "a`b": 3, "a\\b": 4}})
set("{collection}/names", {{"a-b": increment(1), "1start_digit": increment(2), "a`b": increment(3), "a\\b": increment(4)}})
set("{collection}/dotted", {{"a.b": [1]}})
set("{collection}/dotted", {{"a.b": array_union([2])}})
set("{collection}/remove", {{"x.y": ["a"]}})
set("{collection}/remove", {{"x.y": array_remove(["a"])}})
[
  get("{collection}/names")["a-b"],
  get("{collection}/names")["1start_digit"],
  get("{collection}/names")["a`b"],
  get("{collection}/names")["a\\b"],
  get("{collection}/dotted")["a.b"],
  get("{collection}/remove")["x.y"],
]"#
    );
    let expected = Value::from(vec![
        Value::Int(1),
        Value::Int(2),
        Value::Int(3),
        Value::Int(4),
        Value::from(vec![Value::Int(2)]),
        Value::from(vec![]),
    ]);
    (script, expected)
}

fn delete_field_and_increment() -> (String, Value) {
    let path = format!("{}/sentinel", test_collection("field_sentinels"));
    let script = format!(
        "set(\"{path}\", {{name: \"a\", age: 1, visits: 10}})\nupdate(\"{path}\", {{age: delete_field(), visits: increment(5)}})\nget(\"{path}\")"
    );
    let expected = map! {
        "name" => Value::from("a"),
        "visits" => Value::Int(15)
    };
    (script, expected)
}

fn extended_query() -> (String, Value) {
    let collection = test_collection("extended_query");
    let script = format!(
        r#"set("{collection}/r1", {{ord: 1, age: 20, tags: ["a", "b"]}})
set("{collection}/r2", {{ord: 2, age: 30, tags: ["b", "c"]}})
set("{collection}/r3", {{ord: 3, age: 20, tags: ["c"]}})
set("{collection}/r4", {{ord: 4, age: 40}})
set("{collection}/r5", {{ord: 5, age: 50, tags: []}})
set("{collection}/r6", {{other: 1}})
[
  col("{collection}").order_by("ord", "desc").limit(2).get().map {{ |r| r["ord"] }},
  col("{collection}").where("age", "!=", 20).get().len(),
  col("{collection}").where("age", "in", [20, 30]).get().len(),
  col("{collection}").where("tags", "array_contains", "b").get().len(),
  col("{collection}").where("tags", "array_contains_any", ["a", "c"]).get().len(),
  col("{collection}").order_by("ord", "asc").offset(3).get().len(),
  col("{collection}").where("age", ">=", 20).count(),
]"#
    );
    let expected = Value::from(vec![
        Value::from(vec![Value::Int(5), Value::Int(4)]),
        Value::Int(3),
        Value::Int(3),
        Value::Int(2),
        Value::Int(3),
        Value::Int(2),
        Value::Int(5),
    ]);
    (script, expected)
}

/// As in Firestore, only `==` finds `nil`, in a field or in an array.
fn membership_null_and_empty_array_queries() -> (String, Value) {
    let run = unique("qparity");
    let script = format!(
        r#"set("users/{run}/rows/n1", {{v: 1, tags: [1, nil]}})
set("users/{run}/rows/n2", {{v: nil, tags: [nil]}})
set("users/{run}/rows/n3", {{v: "1", tags: []}})
set("users/{run}/rows/n4", {{tags: [2]}})
set("users/{run}/rows/n5", {{v: 2, tags: [1, 2]}})
[
  col("users/{run}/rows").where("v", "==", nil).get().len(),
  col("users/{run}/rows").where("v", "!=", nil).get().len(),
  col("users/{run}/rows").where("v", "!=", 1).get().len(),
  col("users/{run}/rows").where("v", "not-in", [1]).get().len(),
  col("users/{run}/rows").where("v", "in", [nil]).get().len(),
  col("users/{run}/rows").where("v", "not-in", []).get().len(),
  col("users/{run}/rows").where("v", "not-in", [1, nil]).get().len(),
  col("users/{run}/rows").where("tags", "array_contains", nil).get().len(),
  col("users/{run}/rows").where("tags", "array_contains_any", [nil]).get().len(),
  col("users/{run}/rows").where("tags", "array_contains_any", []).get().len(),
  col("users/{run}/rows").where("v", "in", []).get().len(),
  col("users/{run}/rows").where("v", "!=", 1).where("v", "!=", 2).get().len(),
  col("users/{run}/rows").where("v", "in", [1, 2]).where("v", "not-in", [2]).get().len(),
  col("users/{run}/rows").where("tags", "array_contains_any", [1]).where("tags", "array_contains_any", [2]).get().len(),
]"#
    );
    let expected = Value::from(vec![
        Value::Int(1),
        Value::Int(3),
        Value::Int(2),
        Value::Int(2),
        Value::Int(0),
        Value::Int(3),
        Value::Int(0),
        Value::Int(0),
        Value::Int(0),
        Value::Int(0),
        Value::Int(0),
        Value::Int(1),
        Value::Int(1),
        Value::Int(1),
    ]);
    (script, expected)
}

fn merge_set_expands_nested_map_to_leaf_paths() -> (String, Value) {
    // #405: a merge `set` whose value is a nested Map must expand to leaf
    // field paths (Firebase SDK semantics). Sibling fields under `p` and `q`
    // survive, a deep nest reaches into level 3, and an EMPTY Map replaces
    // the whole subtree (acts as a leaf).
    let run = unique("merge405");
    let path = format!("users/{run}/docs/x");
    let script = format!(
        r#"set("{path}", {{p: {{x: 1, y: 2}}, q: {{a: {{b: 10, c: 20}}}}, z: {{keep: true}}}})
set("{path}", {{p: {{x: 9}}, q: {{a: {{b: 99}}}}, z: {{}}}}, merge: true)
get("{path}")"#
    );
    let expected = map! {
        "p" => map! {
            "x" => Value::Int(9),
            "y" => Value::Int(2)
        },
        "q" => map! {
            "a" => map! {
                "b" => Value::Int(99),
                "c" => Value::Int(20)
            }
        },
        "z" => Value::from(std::collections::BTreeMap::new())
    };
    (script, expected)
}

fn value_validation_valid_write() -> (String, Value) {
    let run = unique("values");
    let path = format!("users/{run}/docs/valid");
    let script = format!(
        r#"set("{path}", {{rows: [{{values: [1, 2]}}, {{values: [3]}}]}})
get("{path}")"#
    );
    let expected = map! {
        "rows" => Value::from(vec![
            map! {"values" => Value::from(vec![Value::Int(1), Value::Int(2)])},
            map! {"values" => Value::from(vec![Value::Int(3)])},
        ])
    };
    (script, expected)
}
