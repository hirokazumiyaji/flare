//! Live variable bindings and what they cost.

use std::collections::hash_map::{Entry, HashMap};
use std::error::Error;

use super::accounting::{cost_of, CostLimits, ValueCost};
use crate::value::Value;

#[derive(Debug)]
enum Scope {
    Inline([Option<(String, Value)>; 2]),
    Hashed(HashMap<String, Value>),
}

impl Scope {
    fn get(&self, name: &str) -> Option<&Value> {
        match self {
            Self::Inline(slots) => slots
                .iter()
                .flatten()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value),
            Self::Hashed(values) => values.get(name),
        }
    }

    fn bind(
        &mut self,
        name: &str,
        value: Value,
        live: ValueCost,
        limits: CostLimits,
        check_rebind: impl FnOnce() -> Result<(), Box<dyn Error>>,
    ) -> Result<ValueCost, Box<dyn Error>> {
        match self {
            Self::Inline(slots) => {
                if let Some((_, bound)) = slots.iter_mut().flatten().find(|(key, _)| key == name) {
                    check_rebind()?;
                    let live = limits.resize(live, cost_of(bound), cost_of(&value))?;
                    *bound = value;
                    return Ok(live);
                }
                let live = limits.resize(live, ValueCost::default(), cost_of(&value))?;
                if let Some(slot) = slots.iter_mut().find(|slot| slot.is_none()) {
                    *slot = Some((name.to_string(), value));
                } else {
                    let mut values = HashMap::with_capacity(3);
                    for (name, value) in slots.iter_mut().filter_map(Option::take) {
                        values.insert(name, value);
                    }
                    values.insert(name.to_string(), value);
                    *self = Self::Hashed(values);
                }
                Ok(live)
            }
            Self::Hashed(values) => {
                let slot = values.entry(name.to_string());
                let previous = match &slot {
                    Entry::Occupied(bound) => {
                        check_rebind()?;
                        cost_of(bound.get())
                    }
                    Entry::Vacant(_) => ValueCost::default(),
                };
                let live = limits.resize(live, previous, cost_of(&value))?;
                slot.insert_entry(value);
                Ok(live)
            }
        }
    }

    fn release(&self, live: &mut ValueCost) {
        let mut release = |value: &Value| {
            let cost = cost_of(value);
            live.nodes -= cost.nodes;
            live.bytes -= cost.bytes;
        };
        match self {
            Self::Inline(slots) => slots.iter().flatten().for_each(|(_, value)| release(value)),
            Self::Hashed(values) => values.values().for_each(release),
        }
    }
}

/// A stack of scopes, outermost (global) first.
#[derive(Debug)]
pub(crate) struct Bindings {
    scopes: Vec<Scope>,
    /// First scope of the running function. It sees its own scopes and the
    /// global one, but none of its callers'.
    function_base: usize,
    /// Always the sum of the costs of every binding in `scopes`.
    live: ValueCost,
}

/// The state to return to when a scope ends.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScopeMark {
    depth: usize,
    function_base: usize,
}

impl Bindings {
    pub(crate) fn new() -> Self {
        Self {
            scopes: vec![Scope::Hashed(HashMap::new())],
            function_base: 0,
            live: ValueCost::default(),
        }
    }

    /// Open a scope that sees every name its surroundings see.
    pub(crate) fn enter_block(&mut self) -> ScopeMark {
        let mark = ScopeMark {
            depth: self.scopes.len(),
            function_base: self.function_base,
        };
        self.scopes.push(Scope::Inline([None, None]));
        mark
    }

    /// Open a scope that sees only the global names and its own.
    pub(crate) fn enter_function(&mut self) -> ScopeMark {
        let mark = self.enter_block();
        self.function_base = mark.depth;
        mark
    }

    /// Drop every scope opened since `mark` and release what they held.
    pub(crate) fn leave(&mut self, mark: ScopeMark) {
        for scope in &self.scopes[mark.depth..] {
            scope.release(&mut self.live);
        }
        self.scopes.truncate(mark.depth);
        self.function_base = mark.function_base;
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Value> {
        let mut own = self.scopes[self.function_base.max(1)..].iter().rev();
        own.find_map(|scope| scope.get(name))
            .or_else(|| self.scopes[0].get(name))
    }

    /// Bind `name` in the innermost scope. The right-hand side may have
    /// introduced the name since the initial check, so verify replacements.
    /// A refusal leaves every binding as it was.
    pub(crate) fn bind(
        &mut self,
        name: &str,
        value: Value,
        limits: CostLimits,
        check_rebind: impl FnOnce() -> Result<(), Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        let scope = self.scopes.last_mut().expect("the global scope never ends");
        self.live = scope.bind(name, value, self.live, limits, check_rebind)?;
        Ok(())
    }

    pub(crate) fn only_global(&self) -> bool {
        self.scopes.len() == 1
    }

    pub(crate) fn global_names(&self) -> impl Iterator<Item = &String> {
        match &self.scopes[0] {
            Scope::Hashed(values) => values.keys(),
            Scope::Inline(_) => unreachable!("the global scope is always hashed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::collection::vec;
    use proptest::option;
    use proptest::prelude::*;

    use super::*;

    #[derive(Debug, Clone)]
    enum Step {
        EnterBlock,
        EnterFunction,
        /// Leave this many scopes at once, as an unwinding panic does.
        Leave(usize),
        Bind(String, Value, bool),
    }

    fn arb_step() -> impl Strategy<Value = Step> {
        let text = "[a-z]{0,6}".prop_map(Value::from);
        let value = prop_oneof![
            any::<i64>().prop_map(Value::Int),
            text.clone(),
            vec(text, 0..5).prop_map(Value::from),
        ];
        prop_oneof![
            1 => Just(Step::EnterBlock),
            1 => Just(Step::EnterFunction),
            1 => (1..4usize).prop_map(Step::Leave),
            4 => ("[a-d]", value, any::<bool>())
                .prop_map(|(name, value, rebind)| Step::Bind(name, value, rebind)),
        ]
    }

    /// The obvious implementation: every scope with whether a call opened it.
    type Model = Vec<(bool, BTreeMap<String, Value>)>;

    fn total(model: &Model) -> ValueCost {
        let costs = model
            .iter()
            .flat_map(|(_, scope)| scope.values().map(cost_of));
        costs.fold(ValueCost::default(), |sum, cost| ValueCost {
            nodes: sum.nodes + cost.nodes,
            bytes: sum.bytes + cost.bytes,
        })
    }

    fn lookup<'a>(model: &'a Model, name: &str) -> Option<&'a Value> {
        for (is_function, scope) in model.iter().rev() {
            if let Some(value) = scope.get(name) {
                return Some(value);
            }
            if *is_function {
                break;
            }
        }
        model[0].1.get(name)
    }

    proptest! {
        #[test]
        fn live_cost_is_the_sum_of_every_binding(
            steps in vec(arb_step(), 0..40),
            nodes in option::of(0..20usize),
            bytes in option::of(0..60usize),
        ) {
            let limits = CostLimits { name: "live binding", nodes, bytes };
            let mut bindings = Bindings::new();
            let mut marks = Vec::new();
            let mut model: Model = vec![(false, BTreeMap::new())];
            for step in steps {
                match step {
                    Step::EnterBlock => {
                        marks.push(bindings.enter_block());
                        model.push((false, BTreeMap::new()));
                    }
                    Step::EnterFunction => {
                        marks.push(bindings.enter_function());
                        model.push((true, BTreeMap::new()));
                    }
                    Step::Leave(count) => {
                        let kept = marks.len().saturating_sub(count);
                        if let Some(outermost) = marks.drain(kept..).next() {
                            bindings.leave(outermost);
                            model.truncate(kept + 1);
                        }
                    }
                    Step::Bind(name, value, rebind) => {
                        let mut bound = model.clone();
                        let previous = bound.last_mut().unwrap().1.insert(name.clone(), value.clone());
                        let (before, after) = (total(&model), total(&bound));
                        let fits = |before: usize, after: usize, max: Option<usize>| {
                            after <= before || max.is_none_or(|max| after <= max)
                        };
                        let accepted = (rebind || previous.is_none())
                            && fits(before.nodes, after.nodes, nodes)
                            && fits(before.bytes, after.bytes, bytes);
                        let result = bindings.bind(&name, value, limits, || {
                            if rebind { Ok(()) } else { Err("duplicate".into()) }
                        });
                        prop_assert_eq!(result.is_ok(), accepted);
                        if accepted {
                            model = bound;
                        }
                    }
                }
                prop_assert_eq!(bindings.live, total(&model));
                prop_assert_eq!(bindings.only_global(), model.len() == 1);
                let mut globals = bindings.global_names().cloned().collect::<Vec<_>>();
                globals.sort();
                prop_assert_eq!(globals, model[0].1.keys().cloned().collect::<Vec<_>>());
                for name in ["a", "b", "c", "d"] {
                    prop_assert_eq!(bindings.get(name), lookup(&model, name));
                }
            }
        }
    }

    #[test]
    fn local_scopes_promote_and_release_every_binding() {
        let limits = CostLimits {
            name: "live binding",
            nodes: None,
            bytes: None,
        };
        let mut bindings = Bindings::new();
        bindings
            .bind("a", Value::from("global"), limits, || Ok(()))
            .unwrap();
        let global_cost = bindings.live;
        let mark = bindings.enter_block();
        for (i, name) in ["a", "b", "c", "d", "e", "f", "g", "h"].iter().enumerate() {
            bindings
                .bind(name, Value::Int(i as i64), limits, || Ok(()))
                .unwrap();
            assert_eq!(bindings.live.nodes, global_cost.nodes + i + 1);
        }
        for (i, name) in ["a", "b", "c", "d", "e", "f", "g", "h"].iter().enumerate() {
            assert_eq!(bindings.get(name), Some(&Value::Int(i as i64)));
        }
        let inner = bindings.enter_function();
        bindings
            .bind("b", Value::from("function"), limits, || Ok(()))
            .unwrap();
        assert_eq!(bindings.get("a"), Some(&Value::from("global")));
        assert_eq!(bindings.get("b"), Some(&Value::from("function")));
        assert_eq!(bindings.get("c"), None);
        bindings.leave(inner);
        assert_eq!(bindings.get("b"), Some(&Value::Int(1)));
        bindings.leave(mark);
        assert_eq!(bindings.live, global_cost);
        assert_eq!(bindings.get("a"), Some(&Value::from("global")));
        assert_eq!(bindings.get("b"), None);
    }

    #[test]
    fn replacements_and_refusals_preserve_inline_and_hashed_scopes() {
        for count in 1..=3 {
            let limits = CostLimits {
                name: "live binding",
                nodes: Some(count),
                bytes: Some(count * 2),
            };
            let mut bindings = Bindings::new();
            let mark = bindings.enter_block();
            for name in ["a", "b", "c"].into_iter().take(count) {
                bindings
                    .bind(name, Value::from("xx"), limits, || Ok(()))
                    .unwrap();
            }
            bindings
                .bind("a", Value::from("yy"), limits, || Ok(()))
                .unwrap();
            let live = bindings.live;
            for (name, value) in [("a", Value::from("zzz")), ("d", Value::Int(0))] {
                assert!(bindings.bind(name, value, limits, || Ok(())).is_err());
                assert_eq!(bindings.live, live);
                assert_eq!(bindings.get("a"), Some(&Value::from("yy")));
                assert_eq!(bindings.get("d"), None);
            }
            bindings.leave(mark);
            assert_eq!(bindings.live, ValueCost::default());
        }
    }
}
