//! What expressions on arrays, Maps, strings and bytes return according to
//! §5 and §17.2, written with the standard library. A result has to have the
//! right value, and it has to count towards the limits of §13 exactly.
#![allow(dead_code)]

use std::collections::BTreeMap;

use super::query_model::Key;
use flare::Value;
use proptest::collection::{btree_map, vec};
use proptest::prelude::*;
use serde_json::json;

/// The variables of the expressions below.
#[derive(Debug, Clone)]
pub struct Input {
    a: Vec<Value>,
    b: Vec<Value>,
    m: BTreeMap<String, Value>,
    n: BTreeMap<String, Value>,
    s: String,
    t: String,
    z: Vec<u8>,
    i: usize,
    j: usize,
    p: bool,
}

/// Few characters, so that strings contain each other, and those that JSON
/// escapes or that take several bytes. Some read like a limit.
pub fn arb_text() -> impl Strategy<Value = String> {
    prop_oneof![
        8 => "[ab \n\r\t\"\\\\\u{df}\u{3042}]{0,4}",
        1 => Just("value node limit exceeded (max 1)".to_string()),
    ]
}

pub fn arb_json() -> impl Strategy<Value = Value> {
    arb_json_with(arb_text().boxed())
}

pub fn arb_json_with(
    text: impl Strategy<Value = String> + Clone + 'static,
) -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Nil),
        any::<bool>().prop_map(Value::Bool),
        (0..3i64).prop_map(Value::Int),
        any::<i64>().prop_map(Value::Int),
        text.clone().prop_map(Value::from),
    ];
    leaf.prop_recursive(3, 16, 4, move |inner| {
        prop_oneof![
            vec(inner.clone(), 0..4).prop_map(Value::from),
            btree_map(text.clone(), inner, 0..4).prop_map(Value::from),
        ]
    })
}

pub fn arb_input() -> impl Strategy<Value = Input> {
    let array = || vec(arb_json(), 0..5);
    let map = || btree_map(arb_text(), arb_json(), 0..5);
    let containers = (array(), array(), map(), map());
    let sequences = (arb_text(), arb_text(), vec(any::<u8>(), 0..4));
    let scalars = (0..5usize, 0..5usize, any::<bool>());
    (containers, sequences, scalars).prop_map(|((a, b, m, n), (s, t, z), (i, j, p))| Input {
        a,
        b,
        m,
        n,
        s,
        t,
        z,
        i,
        j,
        p,
    })
}

impl Input {
    pub fn variables(&self) -> [(&'static str, Value); 12] {
        let json = to_json(&array(self.a.clone()));
        [
            ("a", Value::from(self.a.clone())),
            ("b", Value::from(self.b.clone())),
            ("m", Value::from(self.m.clone())),
            ("n", Value::from(self.n.clone())),
            ("s", Value::from(self.s.clone())),
            ("t", Value::from(self.t.clone())),
            ("z", array(self.z.iter().map(|byte| int((*byte).into())))),
            ("i", int(self.i)),
            ("j", int(self.j)),
            ("p", Value::Bool(self.p)),
            ("u", json.to_string().into()),
            ("v", format!("[&x {json}, *x]").into()),
        ]
    }
}

pub fn to_json(value: &Value) -> serde_json::Value {
    match value {
        Value::Nil => json!(null),
        Value::Bool(value) => json!(value),
        Value::Int(value) => json!(value),
        Value::Str(text) => json!(text.as_str()),
        Value::Array(items) => items.iter().map(to_json).collect(),
        Value::Map(map) => map.iter().map(|(k, v)| (k.clone(), to_json(v))).collect(),
        other => panic!("JSON has no {other:?}"),
    }
}

/// What the limits count: nodes, content bytes, bytes of the longest string,
/// and depth.
pub type Size = [usize; 4];

pub fn size(value: &Value) -> Size {
    let [mut nodes, mut bytes, mut longest, mut depth] = [1, 0, 0, 0];
    let (strings, children): (Vec<&str>, Vec<&Value>) = match value {
        Value::Str(text) => (vec![text], vec![]),
        Value::Array(items) => (vec![], items.iter().collect()),
        Value::Map(map) => (
            map.keys().map(String::as_str).collect(),
            map.values().collect(),
        ),
        Value::Bytes(content) => return [1, content.len(), 0, 0],
        _ => (vec![], vec![]),
    };
    for string in strings {
        bytes += string.len();
        longest = longest.max(string.len());
    }
    for child in children.into_iter().map(size) {
        nodes += child[0];
        bytes += child[1];
        longest = longest.max(child[2]);
        depth = depth.max(child[3] + 1);
    }
    [nodes, bytes, longest, depth]
}

fn int(value: usize) -> Value {
    Value::Int(value as i64)
}

fn truthy(value: &&Value) -> bool {
    !matches!(value, Value::Nil | Value::Bool(false))
}

fn array(items: impl IntoIterator<Item = Value>) -> Value {
    Value::from(items.into_iter().collect::<Vec<_>>())
}

fn map(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    let entries = entries.into_iter().map(|(key, value)| (key.into(), value));
    Value::from(entries.collect::<BTreeMap<String, Value>>())
}

type Expression = (&'static str, fn(&Input) -> Value);

pub const EXPRESSIONS: &[Expression] = &[
    ("[a, m, a]", |x| {
        let a = Value::from(x.a.clone());
        array([a.clone(), x.m.clone().into(), a])
    }),
    ("{x: a, y: s}", |x| {
        map([("x", x.a.clone().into()), ("y", x.s.clone().into())])
    }),
    ("array(a, s, a)", |x| {
        let a = Value::from(x.a.clone());
        array([a.clone(), x.s.clone().into(), a])
    }),
    ("a + b", |x| array([x.a.clone(), x.b.clone()].concat())),
    ("a.count(b.first)", |x| {
        let target = x.b.first().unwrap_or(&Value::Nil);
        int(x.a.iter().filter(|item| *item == target).count())
    }),
    ("a.count { |item| item }", |x| {
        int(x.a.iter().filter(truthy).count())
    }),
    ("z.sum(i) { |item| item + 1 }", |x| {
        int(x.i + x.z.iter().map(|v| usize::from(*v) + 1).sum::<usize>())
    }),
    ("a.min_by { |item| item }", |x| {
        x.a.iter()
            .min_by_key(|v| Key::of(v))
            .cloned()
            .unwrap_or(Value::Nil)
    }),
    ("z.max_by { |item| item % 2 }", |x| {
        x.z.iter()
            .rev()
            .max_by_key(|v| **v % 2)
            .map_or(Value::Nil, |v| int((*v).into()))
    }),
    ("a.compact", |x| {
        array(x.a.iter().filter(|v| !matches!(v, Value::Nil)).cloned())
    }),
    ("a.dig(i)&.nil?", |x| match x.a.get(x.i) {
        Some(Value::Nil) | None => Value::Nil,
        Some(_) => Value::Bool(false),
    }),
    ("a.len()", |x| int(x.a.len())),
    ("a.first()", |x| x.a.first().cloned().unwrap_or(Value::Nil)),
    ("a.last()", |x| x.a.last().cloned().unwrap_or(Value::Nil)),
    ("a.contains(b.first())", |x| {
        Value::Bool(x.a.contains(x.b.first().unwrap_or(&Value::Nil)))
    }),
    ("a.reverse()", |x| array(x.a.iter().rev().cloned())),
    ("a.take(i)", |x| array(x.a.iter().take(x.i).cloned())),
    ("a.drop(i)", |x| array(x.a.iter().skip(x.i).cloned())),
    ("a.slice(i, j)", |x| {
        array(x.a.iter().skip(x.i).take(x.j).cloned())
    }),
    ("(a + b).uniq()", |x| {
        let mut seen = Vec::new();
        for item in x.a.iter().chain(&x.b) {
            if !seen.contains(item) {
                seen.push(item.clone());
            }
        }
        seen.into()
    }),
    ("a.flatten()", |x| {
        array(x.a.iter().flat_map(|item| match item {
            Value::Array(items) => items.to_vec(),
            other => vec![other.clone()],
        }))
    }),
    ("a.flat_map { |item| [item, item] }", |x| {
        array(x.a.iter().flat_map(|v| [v.clone(), v.clone()]))
    }),
    ("a.partition { |item| item }", |x| {
        let (yes, no): (Vec<_>, Vec<_>) = x.a.iter().partition(truthy);
        array([
            array(yes.into_iter().cloned()),
            array(no.into_iter().cloned()),
        ])
    }),
    ("a.filter_map { |item| item }", |x| {
        array(x.a.iter().filter(truthy).cloned())
    }),
    ("a.map { |x| [x, x] }", |x| {
        array(x.a.iter().map(|item| array([item.clone(), item.clone()])))
    }),
    ("a.map_with_index { |x, k| [k, x] }", |x| {
        array(
            (0..)
                .zip(&x.a)
                .map(|(k, item)| array([int(k), item.clone()])),
        )
    }),
    ("a.filter { |x| x }", |x| {
        array(x.a.iter().filter(truthy).cloned())
    }),
    ("a.reject { |x| x }", |x| {
        array(x.a.iter().filter(|item| !truthy(item)).cloned())
    }),
    ("a.find { |x| x }", |x| {
        x.a.iter().find(truthy).cloned().unwrap_or(Value::Nil)
    }),
    ("a.any?", |x| Value::Bool(x.a.iter().any(|v| truthy(&v)))),
    ("a.all?", |x| Value::Bool(x.a.iter().all(|v| truthy(&v)))),
    ("a.none?", |x| Value::Bool(!x.a.iter().any(|v| truthy(&v)))),
    ("a.any { |x| x }", |x| {
        Value::Bool(x.a.iter().any(|v| truthy(&v)))
    }),
    ("a.all { |x| x }", |x| {
        Value::Bool(x.a.iter().all(|v| truthy(&v)))
    }),
    ("a.reduce([]) { |all, x| [x] + all }", |x| {
        array(x.a.iter().rev().cloned())
    }),
    ("m.len()", |x| int(x.m.len())),
    ("m.keys()", |x| array(x.m.keys().cloned().map(Value::from))),
    ("m.values()", |x| array(x.m.values().cloned())),
    ("m.entries()", |x| {
        let entries = x.m.clone().into_iter();
        array(entries.map(|(key, value)| array([key.into(), value])))
    }),
    ("m.map { |key, value| [value, key] }", |x| {
        array(
            x.m.iter()
                .map(|(k, v)| array([v.clone(), k.clone().into()])),
        )
    }),
    ("m.fetch(t) { |key| key }", |x| {
        x.m.get(&x.t).cloned().unwrap_or_else(|| x.t.clone().into())
    }),
    ("m.select { |k, v| v }", |x| {
        let mut entries = x.m.clone();
        entries.retain(|_, v| truthy(&&*v));
        entries.into()
    }),
    ("m.reject { |k, v| k == t }", |x| {
        let mut entries = x.m.clone();
        entries.remove(&x.t);
        entries.into()
    }),
    ("m.compact()", |x| {
        let mut entries = x.m.clone();
        entries.retain(|_, v| !matches!(v, Value::Nil));
        entries.into()
    }),
    ("m.transform_values { |item| [item, p] }", |x| {
        let mut entries = x.m.clone();
        for v in entries.values_mut() {
            *v = array([v.clone(), Value::Bool(x.p)]);
        }
        entries.into()
    }),
    ("m.has_key(t)", |x| Value::Bool(x.m.contains_key(&x.t))),
    ("m.delete(t)", |x| {
        let kept = x.m.iter().filter(|(key, _)| **key != x.t);
        Value::from(BTreeMap::from_iter(
            kept.map(|(key, value)| (key.clone(), value.clone())),
        ))
    }),
    ("m.merge(n)", |x| {
        let entries = x.m.clone().into_iter().chain(x.n.clone());
        Value::from(BTreeMap::from_iter(entries))
    }),
    ("s + t", |x| format!("{}{}", x.s, x.t).into()),
    ("\"#{s}#{t}#{s}\"", |x| {
        format!("{}{}{}", x.s, x.t, x.s).into()
    }),
    ("s.len()", |x| int(x.s.chars().count())),
    ("s.slice(i, j)", |x| {
        Value::from(x.s.chars().skip(x.i).take(x.j).collect::<String>())
    }),
    ("s.split(t)", |x| match x.t.as_str() {
        "" => array(x.s.chars().map(|c| c.to_string().into())),
        t => array(x.s.split(t).map(Value::from)),
    }),
    ("s.chars", |x| {
        array(x.s.chars().map(|c| c.to_string().into()))
    }),
    ("s.split", |x| {
        array(x.s.split_whitespace().map(Value::from))
    }),
    ("s.lines", |x| {
        array(x.s.split_inclusive('\n').map(Value::from))
    }),
    ("s.chomp", |x| {
        let mut text = x.s.clone();
        if text.ends_with('\n') {
            text.pop();
        }
        if text.ends_with('\r') {
            text.pop();
        }
        text.into()
    }),
    ("s.delete_prefix(t)", |x| {
        x.s.strip_prefix(&x.t).unwrap_or(&x.s).into()
    }),
    ("s.delete_suffix(t)", |x| {
        x.s.strip_suffix(&x.t).unwrap_or(&x.s).into()
    }),
    ("s.replace(t, s)", |x| x.s.replace(&x.t, &x.s).into()),
    ("s.trim()", |x| x.s.trim().into()),
    ("s.upcase()", |x| x.s.to_uppercase().into()),
    ("s.downcase()", |x| x.s.to_lowercase().into()),
    ("s.starts_with(t)", |x| Value::Bool(x.s.starts_with(&x.t))),
    ("s.ends_with(t)", |x| Value::Bool(x.s.ends_with(&x.t))),
    ("s.contains(t)", |x| Value::Bool(x.s.contains(&x.t))),
    ("JSON.parse(u)", |x| array(x.a.clone())),
    ("YAML.parse(u)", |x| array(x.a.clone())),
    ("YAML.parse(v)", |x| {
        let a = Value::from(x.a.clone());
        array([a.clone(), a])
    }),
    ("JSON.generate(m, pretty: p)", |x| {
        let json = to_json(&x.m.clone().into());
        let pretty = serde_json::to_string_pretty(&json).unwrap();
        Value::from(if x.p { pretty } else { json.to_string() })
    }),
    ("bytes(s).to_str()", |x| x.s.clone().into()),
    ("bytes(s).to_array()", |x| {
        array(x.s.bytes().map(|byte| int(byte.into())))
    }),
    ("bytes(z)", |x| Value::Bytes(x.z.clone().into())),
    ("bytes(z).to_str()", |x| {
        String::from_utf8(x.z.clone()).map_or("rescued".into(), Value::from)
    }),
];
