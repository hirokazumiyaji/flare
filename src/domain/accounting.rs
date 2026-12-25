//! What runtime [`Value`]s cost against the execution budgets, and the totals
//! those costs add up to.

use std::error::Error;

use crate::auth::AuthSession;
use crate::error::BudgetError;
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
    pub(crate) own: ValueCost,
    /// Longest string held directly, for the per-string limit.
    pub(crate) longest_string: usize,
    /// Longest byte sequence held directly, for the per-`Bytes` limit.
    pub(crate) longest_bytes: usize,
}

impl NodeCost {
    pub(crate) fn of(value: &Value) -> Self {
        let mut node = Self {
            own: ValueCost { nodes: 1, bytes: 0 },
            ..Self::default()
        };
        // No wildcard arm here or in `Value::children`: a new variant must
        // state what it holds, or the budgets would silently miss it (#548).
        match value {
            Value::Str(text) | Value::Opaque(text) => node.add_string(text),
            Value::Bytes(bytes) => {
                node.own.bytes = bytes.len();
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
                    node.own.nodes += 1;
                    node.add_string(field);
                }
            }
            Value::AuthSession(session) => {
                let AuthSession {
                    user,
                    id_token,
                    refresh_token,
                    expires_at: _,
                } = session.as_ref();
                user.strings().for_each(|text| node.add_string(text));
                // Scripts never see a token, so its length is counted but not
                // held to the per-string limit.
                node.own.bytes += id_token.expose().len() + refresh_token.expose().len();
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
        self.own.bytes += text.len();
        self.longest_string = self.longest_string.max(text.len());
    }
}

/// Visit a value and everything below it.
///
/// The walk is iterative and keeps only composite values on its heap stack,
/// so it is safe for wide or deeply nested values produced by a backend.
pub(super) fn for_each_value(root: &Value, mut visit: impl FnMut(&Value)) {
    let mut stack = Vec::new();
    let mut next = Some(root);
    while let Some(value) = next {
        visit(value);
        for child in value.children().into_iter().flatten() {
            if child.is_composite() {
                stack.push(child);
            } else {
                visit(child);
            }
        }
        next = stack.pop();
    }
}

/// Measure a value tree.
pub(crate) fn cost_of(value: &Value) -> ValueCost {
    let mut total = ValueCost::default();
    for_each_value(value, |value| {
        let ValueCost { nodes, bytes } = NodeCost::of(value).own;
        total.nodes = total.nodes.saturating_add(nodes);
        total.bytes = total.bytes.saturating_add(bytes);
    });
    total
}

/// A budget refused to grow past `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LimitExceeded {
    pub(crate) max: usize,
}

/// The total after `previous` units of `used` become `next` units.
///
/// Only growth is checked against `max`: a total left above a lowered ceiling
/// could otherwise never shrink its way back under it (#562).
pub(crate) fn resized_total(
    used: usize,
    previous: usize,
    next: usize,
    max: Option<usize>,
) -> Result<usize, LimitExceeded> {
    let total = used.saturating_sub(previous).saturating_add(next);
    match max {
        Some(max) if next > previous && total > max => Err(LimitExceeded { max }),
        _ => Ok(total),
    }
}

/// Upper bounds of one cost budget; `None` is unbounded.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CostLimits {
    /// What error messages call the budget, such as `value`.
    pub(crate) name: &'static str,
    pub(crate) nodes: Option<usize>,
    pub(crate) bytes: Option<usize>,
}

impl CostLimits {
    /// [`resized_total`] for both halves of a cost.
    pub(crate) fn resize(
        &self,
        used: ValueCost,
        previous: ValueCost,
        next: ValueCost,
    ) -> Result<ValueCost, Box<dyn Error>> {
        let error = |unit: &str, LimitExceeded { max }| {
            BudgetError::new(format!("{} {unit} limit exceeded (max {max})", self.name))
        };
        Ok(ValueCost {
            bytes: resized_total(used.bytes, previous.bytes, next.bytes, self.bytes)
                .map_err(|refused| error("byte", refused))?,
            nodes: resized_total(used.nodes, previous.nodes, next.nodes, self.nodes)
                .map_err(|refused| error("node", refused))?,
        })
    }
}

/// Running cost of the values being gathered into one aggregate.
///
/// Charge each value before storing it: the aggregate then stops at the value
/// that crosses the budget instead of after all of them were built.
#[derive(Debug)]
pub(crate) struct TreeBudget {
    limits: CostLimits,
    used: ValueCost,
}

impl TreeBudget {
    /// A budget for loose values, such as an argument list.
    pub(crate) fn new(limits: CostLimits) -> Self {
        Self {
            limits,
            used: ValueCost::default(),
        }
    }

    /// A budget for an array or map, whose own node is already counted.
    pub(crate) fn container(limits: CostLimits) -> Self {
        Self {
            limits,
            used: ValueCost { nodes: 1, bytes: 0 },
        }
    }

    /// Add `cost`, or leave the budget unchanged when it does not fit.
    pub(crate) fn charge(&mut self, cost: ValueCost) -> Result<(), Box<dyn Error>> {
        self.used = self.limits.resize(self.used, ValueCost::default(), cost)?;
        Ok(())
    }

    pub(crate) fn charge_value(&mut self, value: &Value) -> Result<(), Box<dyn Error>> {
        self.charge(cost_of(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthUser;
    use crate::value::{
        validate_value_limits_with_bytes, CollectionGroupRef, CollectionRef, Direction, DocRef,
        QueryFilter, QueryOp, QueryRef, Shared, Timestamp,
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
                let session = AuthSession::new(user, id_token, refresh_token, expires_at);
                Value::AuthSession(Box::new(session))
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
                vec(inner.clone(), 0..6).prop_map(Value::from),
                vec(inner.clone(), 0..6).prop_map(|items| Value::ArrayUnion(items.into())),
                vec(inner.clone(), 0..6).prop_map(|items| Value::ArrayRemove(items.into())),
                btree_map(arb_text(), inner.clone(), 0..6).prop_map(Value::from),
                (
                    arb_text(),
                    any::<bool>(),
                    vec((arb_text(), inner), 0..4),
                    vec(arb_text(), 0..4),
                )
                    .prop_map(|(source, grouped, filters, order_by)| {
                        Value::QueryRef(Shared::from(QueryRef {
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
                        }))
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

        /// Charging values one by one adds up to the cost of the finished
        /// array, so a budget of exactly that cost admits all of them and
        /// nothing more.
        #[test]
        fn a_budget_adds_up_and_a_refusal_changes_nothing(items in vec(arb_value(), 0..8)) {
            let whole = cost_of(&Value::from(items.clone()));
            let mut budget = TreeBudget::container(CostLimits {
                name: "value",
                nodes: Some(whole.nodes),
                bytes: Some(whole.bytes),
            });
            for item in &items {
                budget.charge_value(item).unwrap();
            }
            prop_assert_eq!(budget.used, whole);
            for (cost, unit) in [
                (ValueCost { nodes: 1, bytes: 0 }, format!("node limit exceeded (max {})", whole.nodes)),
                (ValueCost { nodes: 0, bytes: 1 }, format!("byte limit exceeded (max {})", whole.bytes)),
            ] {
                let refused = budget.charge(cost).unwrap_err();
                prop_assert_eq!(refused.to_string(), format!("value {unit}"));
                prop_assert_eq!(budget.used, whole);
            }
        }

        #[test]
        fn a_total_is_refused_only_when_it_grows_past_the_limit(
            (used, previous) in (0..500usize).prop_flat_map(|used| (Just(used), 0..=used)),
            next in 0..500usize,
            max in proptest::option::of(0..1000usize),
            slack in 0..100usize,
        ) {
            let total = used - previous + next;
            let grows_past = |max: Option<usize>| next > previous && max.is_some_and(|max| total > max);
            match resized_total(used, previous, next, max) {
                Ok(resized) => {
                    prop_assert_eq!(resized, total);
                    prop_assert!(!grows_past(max));
                    prop_assert!(!grows_past(max.map(|max| max + slack)), "raising a limit refused it");
                }
                Err(refused) => {
                    prop_assert!(grows_past(max));
                    prop_assert_eq!(Some(refused.max), max);
                }
            }
        }
    }
}
