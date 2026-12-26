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

/// What a value tree measures against every limit on values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Measure {
    pub(crate) cost: ValueCost,
    /// Levels below the root; 0 for a value without children.
    pub(crate) depth: usize,
    /// Longest string, for the per-string limit.
    pub(crate) longest_string: usize,
    /// Longest byte sequence, for the per-`Bytes` limit.
    pub(crate) longest_bytes: usize,
}

impl Measure {
    /// Measure a value tree. The measure is kept with the value, so only the
    /// first call has to look at the whole tree.
    pub(crate) fn of(value: &Value) -> Self {
        Self::known(value).unwrap_or_else(|| Self::of_new(value))
    }

    /// The measure of a value that has no children or was measured before.
    fn known(value: &Value) -> Option<Self> {
        match value.container() {
            Some((_, measure)) => measure.get().copied(),
            None => Some(Self::of_node(value)),
        }
    }

    /// Measure the deepest containers first. Each one then only adds up its
    /// direct children, so nesting cannot overflow the native stack.
    fn of_new(root: &Value) -> Self {
        let mut total = Self::default();
        let mut pending = vec![root];
        while let Some(value) = pending.last().copied() {
            if let Some(known) = Self::known(value) {
                total = known;
                pending.pop();
                continue;
            }
            let (children, measure) = value.container().expect("a leaf is always known");
            let waiting = pending.len();
            total = Self::of_node(value);
            for child in children {
                match Self::known(child) {
                    Some(known) => total.add_child(known),
                    None => pending.push(child),
                }
            }
            if pending.len() == waiting {
                measure.get_or_init(|| total);
                pending.pop();
            }
        }
        total
    }

    fn add_child(&mut self, child: Self) {
        self.cost.nodes = self.cost.nodes.saturating_add(child.cost.nodes);
        self.cost.bytes = self.cost.bytes.saturating_add(child.cost.bytes);
        self.depth = self.depth.max(child.depth + 1);
        self.longest_string = self.longest_string.max(child.longest_string);
        self.longest_bytes = self.longest_bytes.max(child.longest_bytes);
    }

    /// Measure one value without its children.
    pub(super) fn of_node(value: &Value) -> Self {
        let mut node = Self {
            cost: ValueCost { nodes: 1, bytes: 0 },
            ..Self::default()
        };
        // No wildcard arm here or in `Value::container`: a new variant must
        // state what it holds, or the budgets would silently miss it (#548).
        match value {
            Value::Str(text) => node.add_string(text),
            Value::Opaque(text) => node.add_string(text),
            Value::Bytes(bytes) => {
                node.cost.bytes = bytes.len();
                node.longest_bytes = bytes.len();
            }
            Value::Map(map) => map.keys().for_each(|key| node.add_string(key)),
            Value::DocRef(doc) => node.add_string(&doc.path),
            Value::CollectionRef(collection) => node.add_string(&collection.path),
            Value::CollectionGroupRef(group) => node.add_string(&group.id),
            Value::QueryRef(query) => {
                node.add_string(match &query.source {
                    QuerySource::Collection(path) => path,
                    QuerySource::CollectionGroup(id) => id,
                });
                for filter in &query.filters {
                    node.add_string(filter.field().as_str());
                }
                for (field, _) in &query.order_by {
                    node.cost.nodes += 1;
                    node.add_string(field.as_str());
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
                node.cost.bytes += id_token.expose().len() + refresh_token.expose().len();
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
        self.cost.bytes += text.len();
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
        for child in value
            .container()
            .into_iter()
            .flat_map(|(children, _)| children)
        {
            if child.container().is_some() {
                stack.push(child);
            } else {
                visit(child);
            }
        }
        next = stack.pop();
    }
}

/// What a value tree costs against the budgets.
pub(crate) fn cost_of(value: &Value) -> ValueCost {
    Measure::of(value).cost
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
            BudgetError::exceeded(&format!("{} {unit}", self.name), max)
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
    use crate::domain::paths::CollectionPath;
    use crate::limits::RuntimeLimits;
    use crate::value::{
        CollectionGroupRef, CollectionRef, Direction, DocRef, QueryFilter, QueryOp, QueryRef,
        Shared, Timestamp,
    };
    use proptest::collection::{btree_map, vec};
    use proptest::prelude::*;
    use std::fmt::Debug;
    use std::str::FromStr;

    fn arb_text() -> impl Strategy<Value = String> {
        "[a-zé/]{0,12}"
    }

    /// Texts of the pattern `valid` as the type that checks them.
    fn checked<T: FromStr<Err: Debug> + Debug>(valid: &'static str) -> impl Strategy<Value = T> {
        valid.prop_map(|text| text.parse().unwrap())
    }

    fn arb_collection() -> impl Strategy<Value = CollectionPath> {
        prop_oneof![checked("[a-zé]{1,6}"), checked("[a-z]/[a-z]/[a-zé]{1,6}")]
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
            vec(any::<u8>(), 0..12).prop_map(|bytes| Value::Bytes(bytes.into())),
            arb_text().prop_map(Value::from),
            arb_text().prop_map(Value::Opaque),
            checked("[a-zé]{1,6}/[a-zé]{1,6}").prop_map(|path| Value::DocRef(DocRef { path })),
            arb_collection().prop_map(|path| Value::CollectionRef(CollectionRef { path })),
            checked("[a-zé]{1,6}")
                .prop_map(|id| Value::CollectionGroupRef(CollectionGroupRef { id })),
            arb_session(),
        ];
        leaf.prop_recursive(4, 48, 6, |inner| {
            prop_oneof![
                vec(inner.clone(), 0..6).prop_map(Value::from),
                vec(inner.clone(), 0..6).prop_map(|items| Value::ArrayUnion(items.into())),
                vec(inner.clone(), 0..6).prop_map(|items| Value::ArrayRemove(items.into())),
                btree_map(arb_text(), inner.clone(), 0..6).prop_map(Value::from),
                (
                    prop_oneof![
                        arb_collection().prop_map(QuerySource::Collection),
                        checked("[a-zé]{1,6}").prop_map(QuerySource::CollectionGroup),
                    ],
                    vec((checked("[a-zé]{1,6}"), inner), 0..4),
                    vec(checked("[a-zé]{1,6}"), 0..4),
                )
                    .prop_map(|(source, filters, order_by)| {
                        Value::QueryRef(Shared::from(QueryRef {
                            source,
                            filters: filters
                                .into_iter()
                                .filter_map(|(field, value)| {
                                    QueryFilter::new(field, QueryOp::Eq, value).ok()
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

    /// What a recursive walk finds, written from the spec §13 wording rather
    /// than from [`Measure::of`].
    #[derive(Default)]
    struct Seen {
        nodes: usize,
        depth: usize,
        strings: Vec<usize>,
        tokens: Vec<usize>,
        byte_sequences: Vec<usize>,
    }

    impl Seen {
        fn in_tree(value: &Value) -> Measure {
            let mut seen = Self::default();
            seen.visit(value, 0);
            let content = [&seen.strings, &seen.tokens, &seen.byte_sequences];
            Measure {
                cost: ValueCost {
                    nodes: seen.nodes,
                    bytes: content.into_iter().flatten().sum(),
                },
                depth: seen.depth,
                longest_string: seen.strings.into_iter().max().unwrap_or(0),
                longest_bytes: seen.byte_sequences.into_iter().max().unwrap_or(0),
            }
        }

        fn visit(&mut self, value: &Value, depth: usize) {
            self.nodes += 1;
            self.depth = self.depth.max(depth);
            match value {
                Value::Str(s) => self.strings.push(s.len()),
                Value::Opaque(s) => self.strings.push(s.len()),
                Value::DocRef(DocRef { path }) => self.strings.push(path.len()),
                Value::CollectionRef(CollectionRef { path }) => self.strings.push(path.len()),
                Value::CollectionGroupRef(CollectionGroupRef { id }) => self.strings.push(id.len()),
                Value::Bytes(bytes) => self.byte_sequences.push(bytes.len()),
                Value::Array(items) | Value::ArrayUnion(items) | Value::ArrayRemove(items) => {
                    for item in items {
                        self.visit(item, depth + 1);
                    }
                }
                Value::Map(map) => {
                    for (key, item) in map {
                        self.strings.push(key.len());
                        self.visit(item, depth + 1);
                    }
                }
                Value::QueryRef(query) => {
                    self.strings.push(match &query.source {
                        QuerySource::Collection(path) => path.len(),
                        QuerySource::CollectionGroup(id) => id.len(),
                    });
                    for (field, _) in &query.order_by {
                        self.nodes += 1;
                        self.strings.push(field.as_str().len());
                    }
                    for filter in &query.filters {
                        self.strings.push(filter.field().as_str().len());
                        self.visit(filter.value(), depth + 1);
                    }
                }
                Value::AuthSession(session) => {
                    self.tokens.push(session.id_token.expose().len());
                    self.tokens.push(session.refresh_token.expose().len());
                    let Value::Map(user) = session.user_value() else {
                        unreachable!()
                    };
                    for field in user.values() {
                        if let Value::Str(s) = field {
                            self.strings.push(s.len());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    #[test]
    fn content_with_many_owners_is_measured_once() {
        // 2^64 - 1 values in 63 arrays: a walk over all of them would not end.
        let mut value = Value::Nil;
        for _ in 0..63 {
            value = Value::from(vec![value.clone(), value]);
        }
        let measure = Measure::of(&value);
        assert_eq!((measure.cost.nodes, measure.depth), (usize::MAX, 63));
    }

    proptest! {
        #[test]
        fn a_measure_matches_an_independent_oracle(value in arb_value()) {
            prop_assert_eq!(Measure::of(&value), Seen::in_tree(&value));
        }

        #[test]
        fn the_limits_admit_exactly_what_was_measured(value in arb_value()) {
            let Measure { cost, depth, longest_string, longest_bytes } = Measure::of(&value);
            let admits = |[depth, nodes, string, bytes, total]: [usize; 5]| {
                RuntimeLimits::unlimited()
                    .with_max_value_depth(depth)
                    .with_max_value_nodes(nodes)
                    .with_max_string_bytes(string)
                    .with_max_bytes_size(bytes)
                    .with_max_value_bytes(total)
                    .check_value(&value)
                    .is_ok()
            };
            let exact = [depth, cost.nodes, longest_string, longest_bytes, cost.bytes];
            prop_assert!(admits(exact));
            for (index, limit) in exact.into_iter().enumerate().filter(|(_, limit)| *limit > 0) {
                let mut too_low = exact;
                too_low[index] = limit - 1;
                prop_assert!(!admits(too_low), "limit {}", index);
            }
        }

        /// A remembered measure must not outlive the content it describes,
        /// whether the changed content had another owner or not.
        #[test]
        fn changed_content_is_measured_again(items in vec(arb_value(), 0..4), added in vec(arb_value(), 2)) {
            let mut changed = Shared::from(items.clone());
            let other_owner = Value::Array(changed.clone());
            let before = Measure::of(&other_owner);
            for item in &added {
                changed.make_mut().push(item.clone());
                let changed = Value::Array(changed.clone());
                prop_assert_eq!(Measure::of(&changed), Seen::in_tree(&changed));
            }
            prop_assert_eq!(Value::Array(changed), Value::from([items, added].concat()));
            prop_assert_eq!(Measure::of(&other_owner), before);
            prop_assert_eq!(Seen::in_tree(&other_owner), before);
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
