//! Shared Firestore parity scripts. Each case builds one script + expected
//! value tuple that must be identical on `InMemoryFirestore` and the
//! emulator. The emulator integration tests run both backends through the
//! `assert_parity_ok` helper; a default-feature test iterates the same
//! cases against the in-memory backend so the parity scripts are exercised
//! outside the emulator feature as well.

use crate::common::{test_collection, unique};
use crate::map;
use flare::Value;

#[allow(dead_code)]
pub struct ParityCase {
    pub name: &'static str,
    pub build: fn() -> (String, Value),
}

#[allow(dead_code)]
pub const PARITY_OK_CASES: &[ParityCase] = &[
    ParityCase {
        name: "query_field_paths",
        build: query_field_paths,
    },
    ParityCase {
        name: "where_compare",
        build: where_compare,
    },
    ParityCase {
        name: "dotted_field_path_update",
        build: dotted_field_path_update,
    },
    ParityCase {
        name: "replacement_set_non_simple_transform_keys",
        build: replacement_set_non_simple_transform_keys,
    },
    ParityCase {
        name: "delete_field_and_increment",
        build: delete_field_and_increment,
    },
    ParityCase {
        name: "extended_query",
        build: extended_query,
    },
    ParityCase {
        name: "membership_null_and_empty_array_queries",
        build: membership_null_and_empty_array_queries,
    },
    ParityCase {
        name: "value_validation_valid_write",
        build: value_validation_valid_write,
    },
    ParityCase {
        name: "merge_set_expands_nested_map_to_leaf_paths",
        build: merge_set_expands_nested_map_to_leaf_paths,
    },
];

pub fn query_field_paths() -> (String, Value) {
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
    let expected = Value::Array(vec![
        Value::Str(one.clone()),
        Value::Str(one.clone()),
        Value::Str(one.clone()),
        Value::Int(1),
        Value::Int(1),
        Value::Str(one),
    ]);
    (script, expected)
}

pub fn where_compare() -> (String, Value) {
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
        Value::Array(vec![Value::Int(2), Value::Int(1), Value::Int(1)]),
    )
}

pub fn dotted_field_path_update() -> (String, Value) {
    let path = format!("{}/dotted", test_collection("dotted_field_path_update"));
    let script = format!(
        r#"set("{path}", {{profile: {{name: "a", age: 1}}, n: 5}})
update("{path}", {{"profile.name": "b"}})
set("{path}", {{"profile.age": 2}}, merge: true)
get("{path}")"#
    );
    let expected = map! {
        "profile" => map! {
            "name" => Value::Str("b".to_string()),
            "age" => Value::Int(2)
        },
        "n" => Value::Int(5)
    };
    (script, expected)
}

pub fn replacement_set_non_simple_transform_keys() -> (String, Value) {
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
    let expected = Value::Array(vec![
        Value::Int(1),
        Value::Int(2),
        Value::Int(3),
        Value::Int(4),
        Value::Array(vec![Value::Int(2)]),
        Value::Array(vec![]),
    ]);
    (script, expected)
}

pub fn delete_field_and_increment() -> (String, Value) {
    let path = format!("{}/sentinel", test_collection("field_sentinels"));
    let script = format!(
        "set(\"{path}\", {{name: \"a\", age: 1, visits: 10}})\nupdate(\"{path}\", {{age: delete_field(), visits: increment(5)}})\nget(\"{path}\")"
    );
    let expected = map! {
        "name" => Value::Str("a".to_string()),
        "visits" => Value::Int(15)
    };
    (script, expected)
}

pub fn extended_query() -> (String, Value) {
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
    let expected = Value::Array(vec![
        Value::Array(vec![Value::Int(5), Value::Int(4)]),
        Value::Int(3),
        Value::Int(3),
        Value::Int(2),
        Value::Int(3),
        Value::Int(2),
        Value::Int(5),
    ]);
    (script, expected)
}

pub fn membership_null_and_empty_array_queries() -> (String, Value) {
    let run = unique("qparity");
    let script = format!(
        r#"set("users/{run}/rows/n1", {{v: 1, tags: [1, nil]}})
set("users/{run}/rows/n2", {{v: nil, tags: [nil]}})
set("users/{run}/rows/n3", {{v: "1", tags: []}})
set("users/{run}/rows/n4", {{tags: [2]}})
set("users/{run}/rows/n5", {{v: 2, tags: [1, 2]}})
[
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
    let expected = Value::Array(vec![
        Value::Int(3),
        Value::Int(3),
        Value::Int(3),
        Value::Int(1),
        Value::Int(4),
        Value::Int(0),
        Value::Int(2),
        Value::Int(2),
        Value::Int(0),
        Value::Int(0),
        Value::Int(2),
        Value::Int(1),
        Value::Int(1),
    ]);
    (script, expected)
}

pub fn merge_set_expands_nested_map_to_leaf_paths() -> (String, Value) {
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
        "z" => Value::Map(std::collections::BTreeMap::new())
    };
    (script, expected)
}

pub fn value_validation_valid_write() -> (String, Value) {
    let run = unique("values");
    let path = format!("users/{run}/docs/valid");
    let script = format!(
        r#"set("{path}", {{rows: [{{values: [1, 2]}}, {{values: [3]}}]}})
get("{path}")"#
    );
    let expected = map! {
        "rows" => Value::Array(vec![
            map! {"values" => Value::Array(vec![Value::Int(1), Value::Int(2)])},
            map! {"values" => Value::Array(vec![Value::Int(3)])},
        ])
    };
    (script, expected)
}
