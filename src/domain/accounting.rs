//! What a runtime [`Value`] costs against the execution budgets.

use crate::value::Value;

/// Cost of a whole value tree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ValueCost {
    pub(crate) nodes: usize,
    /// Bytes of the strings, byte sequences, and map keys the tree holds.
    pub(crate) bytes: usize,
}

/// Cost of one value without its [`Value::children`].
#[derive(Debug, Default)]
pub(crate) struct NodeCost {
    pub(crate) nodes: usize,
    pub(crate) bytes: usize,
    /// Longest string held directly, for the per-string limit.
    pub(crate) longest_string: usize,
    /// Longest byte sequence held directly, for the per-`Bytes` limit.
    pub(crate) longest_bytes: usize,
}

impl NodeCost {
    pub(crate) fn of(value: &Value) -> Self {
        let mut node = Self {
            nodes: 1,
            ..Self::default()
        };
        match value {
            Value::Str(text) => {
                node.bytes = text.len();
                node.longest_string = text.len();
            }
            Value::Bytes(bytes) => {
                node.bytes = bytes.len();
                node.longest_bytes = bytes.len();
            }
            Value::Map(map) => node.bytes = map.keys().map(String::len).sum(),
            _ => {}
        }
        node
    }
}

/// Measure a value tree.
///
/// The walk is iterative and keeps only composite values on its heap stack,
/// so it is safe for wide or deeply nested values produced by a backend.
pub(crate) fn cost_of(value: &Value) -> ValueCost {
    let mut total = ValueCost::default();
    let mut add = |value: &Value| {
        let node = NodeCost::of(value);
        total.nodes = total.nodes.saturating_add(node.nodes);
        total.bytes = total.bytes.saturating_add(node.bytes);
    };
    let mut stack = Vec::new();
    let mut next = Some(value);
    while let Some(value) = next {
        add(value);
        for child in value.children().into_iter().flatten() {
            if child.is_composite() {
                stack.push(child);
            } else {
                add(child);
            }
        }
        next = stack.pop();
    }
    total
}
