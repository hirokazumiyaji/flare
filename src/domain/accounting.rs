//! What a runtime [`Value`] costs against the execution budgets.

use crate::auth::AuthSession;
use crate::value::{QuerySource, Value};

/// Cost of a whole value tree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ValueCost {
    /// One per value, plus one per `order_by` entry of a query.
    pub(crate) nodes: usize,
    /// Bytes of every string and byte sequence the tree holds.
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
        // No wildcard arm here or in `Value::children`: a new variant must
        // state what it holds, or the budgets would silently miss it (#548).
        match value {
            Value::Str(text) | Value::Opaque(text) => node.add_string(text),
            Value::Bytes(bytes) => {
                node.bytes = bytes.len();
                node.longest_bytes = bytes.len();
            }
            Value::Map(map) => map.keys().for_each(|key| node.add_string(key)),
            Value::DocRef(doc) => node.add_string(&doc.path),
            Value::CollectionRef(collection) => node.add_string(&collection.path),
            Value::CollectionGroupRef(group) => node.add_string(&group.id),
            Value::QueryRef(query) => {
                let (QuerySource::Collection(source) | QuerySource::CollectionGroup(source)) =
                    &query.source;
                node.add_string(source);
                for filter in &query.filters {
                    node.add_string(&filter.field);
                }
                for (field, _) in &query.order_by {
                    node.nodes += 1;
                    node.add_string(field);
                }
            }
            Value::AuthSession(AuthSession {
                user,
                id_token,
                refresh_token,
                expires_at: _,
            }) => {
                user.strings().for_each(|text| node.add_string(text));
                // Scripts never see a token, so its length is counted but not
                // held to the per-string limit.
                node.bytes += id_token.expose().len() + refresh_token.expose().len();
            }
            Value::Int(_)
            | Value::Bool(_)
            | Value::Nil
            | Value::Array(_)
            | Value::Timestamp(_)
            | Value::ServerTimestamp
            | Value::ArrayUnion(_)
            | Value::ArrayRemove(_)
            | Value::DeleteField
            | Value::Increment(_)
            | Value::RedactedToken(_)
            | Value::Module(_)
            | Value::Func(_) => {}
        }
        node
    }

    fn add_string(&mut self, text: &str) {
        self.bytes += text.len();
        self.longest_string = self.longest_string.max(text.len());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthUser;
    use crate::value::{
        validate_value_limits_with_bytes, CollectionGroupRef, CollectionRef, Direction, DocRef,
        QueryFilter, QueryOp, QueryRef, Timestamp,
    };
    use proptest::collection::{btree_map, vec};
    use proptest::prelude::*;

    fn arb_text() -> impl Strategy<Value = String> {
        "[a-zé/]{0,12}"
    }

    fn arb_session() -> impl Strategy<Value = Value> {
        (
            vec(arb_text(), 4),
            vec(proptest::option::of(arb_text()), 5),
            any::<i64>(),
        )
            .prop_map(|(required, optional, expires_at)| {
                let [uid, email, id_token, refresh_token] = required.try_into().unwrap();
                let [display_name, photo_url, created_at, last_login_at, provider_id] =
                    optional.try_into().unwrap();
                let user = AuthUser {
                    uid,
                    email,
                    email_verified: false,
                    display_name,
                    photo_url,
                    disabled: false,
                    created_at,
                    last_login_at,
                    provider_id,
                };
                Value::AuthSession(AuthSession::new(user, id_token, refresh_token, expires_at))
            })
    }

    fn arb_value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            any::<i64>().prop_map(Value::Int),
            any::<bool>().prop_map(Value::Bool),
            Just(Value::Nil),
            Just(Value::ServerTimestamp),
            any::<i64>().prop_map(|seconds| Value::Timestamp(Timestamp { seconds })),
            vec(any::<u8>(), 0..12).prop_map(Value::Bytes),
            arb_text().prop_map(Value::Str),
            arb_text().prop_map(Value::Opaque),
            arb_text().prop_map(|path| Value::DocRef(DocRef { path })),
            arb_text().prop_map(|path| Value::CollectionRef(CollectionRef { path })),
            arb_text().prop_map(|id| Value::CollectionGroupRef(CollectionGroupRef { id })),
            arb_session(),
        ];
        leaf.prop_recursive(4, 48, 6, |inner| {
            prop_oneof![
                vec(inner.clone(), 0..6).prop_map(Value::Array),
                vec(inner.clone(), 0..6).prop_map(Value::ArrayUnion),
                vec(inner.clone(), 0..6).prop_map(Value::ArrayRemove),
                btree_map(arb_text(), inner.clone(), 0..6).prop_map(Value::Map),
                (
                    arb_text(),
                    any::<bool>(),
                    vec((arb_text(), inner), 0..4),
                    vec(arb_text(), 0..4),
                )
                    .prop_map(|(source, grouped, filters, order_by)| {
                        Value::QueryRef(QueryRef {
                            source: if grouped {
                                QuerySource::CollectionGroup(source)
                            } else {
                                QuerySource::Collection(source)
                            },
                            filters: filters
                                .into_iter()
                                .map(|(field, value)| QueryFilter {
                                    field,
                                    op: QueryOp::Eq,
                                    value,
                                })
                                .collect(),
                            order_by: order_by
                                .into_iter()
                                .map(|field| (field, Direction::Asc))
                                .collect(),
                            offset: None,
                            limit: None,
                        })
                    }),
            ]
        })
    }

    /// Recursive oracle that lists the payload instead of summing it, written
    /// from the spec §13 wording rather than from `NodeCost::of`.
    fn collect(value: &Value, nodes: &mut usize, payload: &mut Vec<Vec<u8>>) {
        *nodes += 1;
        let mut text = |text: &str| payload.push(text.as_bytes().to_vec());
        match value {
            Value::Str(s) | Value::Opaque(s) => text(s),
            Value::DocRef(DocRef { path }) | Value::CollectionRef(CollectionRef { path }) => {
                text(path)
            }
            Value::CollectionGroupRef(CollectionGroupRef { id }) => text(id),
            Value::Bytes(bytes) => payload.push(bytes.clone()),
            Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
                for item in items {
                    collect(item, nodes, payload);
                }
            }
            Value::Map(map) => {
                for (key, item) in map {
                    payload.push(key.as_bytes().to_vec());
                    collect(item, nodes, payload);
                }
            }
            Value::QueryRef(query) => {
                match &query.source {
                    QuerySource::Collection(s) | QuerySource::CollectionGroup(s) => text(s),
                }
                for (field, _) in &query.order_by {
                    *nodes += 1;
                    text(field);
                }
                for filter in &query.filters {
                    payload.push(filter.field.as_bytes().to_vec());
                    collect(&filter.value, nodes, payload);
                }
            }
            Value::AuthSession(session) => {
                text(session.id_token.expose());
                text(session.refresh_token.expose());
                let Value::Map(user) = session.user_value() else {
                    unreachable!()
                };
                for field in user.values() {
                    if let Value::Str(s) = field {
                        text(s);
                    }
                }
            }
            _ => {}
        }
    }

    proptest! {
        #[test]
        fn cost_matches_an_independent_oracle(value in arb_value()) {
            let (mut nodes, mut payload) = (0, Vec::new());
            collect(&value, &mut nodes, &mut payload);
            let bytes = payload.iter().map(Vec::len).sum();
            prop_assert_eq!(cost_of(&value), ValueCost { nodes, bytes });
        }

        #[test]
        fn the_validator_admits_exactly_the_measured_cost(value in arb_value()) {
            let cost = cost_of(&value);
            let admits = |nodes, bytes| {
                validate_value_limits_with_bytes(&value, None, Some(nodes), None, None, Some(bytes))
                    .is_ok()
            };
            prop_assert!(admits(cost.nodes, cost.bytes));
            prop_assert!(!admits(cost.nodes - 1, cost.bytes));
            if cost.bytes > 0 {
                prop_assert!(!admits(cost.nodes, cost.bytes - 1));
            }
        }
    }
}
