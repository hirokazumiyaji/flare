//! Live variable bindings and what they cost.

use std::collections::hash_map::{Entry, HashMap};
use std::error::Error;

use super::accounting::{cost_of, CostLimits, ValueCost};
use crate::value::Value;

/// A stack of scopes, outermost (global) first.
#[derive(Debug)]
pub(crate) struct Bindings {
    scopes: Vec<HashMap<String, Binding>>,
    /// First scope of the running function. It sees its own scopes and the
    /// global one, but none of its callers'.
    function_base: usize,
    /// Always the sum of the costs of every binding in `scopes`.
    live: ValueCost,
}

#[derive(Debug)]
struct Binding {
    value: Value,
    /// Kept so that a release returns exactly what was charged without
    /// walking the value again.
    cost: ValueCost,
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
            scopes: vec![HashMap::new()],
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
        self.scopes.push(HashMap::new());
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
        for binding in self.scopes[mark.depth..].iter().flat_map(HashMap::values) {
            self.live.nodes -= binding.cost.nodes;
            self.live.bytes -= binding.cost.bytes;
        }
        self.scopes.truncate(mark.depth);
        self.function_base = mark.function_base;
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Value> {
        let mut own = self.scopes[self.function_base..].iter().rev();
        own.find_map(|scope| scope.get(name))
            .or_else(|| self.scopes[0].get(name))
            .map(|binding| &binding.value)
    }

    /// Bind `name` in the innermost scope, replacing any binding it has there.
    /// A refusal leaves every binding as it was.
    pub(crate) fn bind(
        &mut self,
        name: &str,
        value: Value,
        limits: CostLimits,
    ) -> Result<(), Box<dyn Error>> {
        let scope = self.scopes.last_mut().expect("the global scope never ends");
        let slot = scope.entry(name.to_string());
        let previous = match &slot {
            Entry::Occupied(bound) => bound.get().cost,
            Entry::Vacant(_) => ValueCost::default(),
        };
        let cost = cost_of(&value);
        self.live = limits.resize(self.live, previous, cost)?;
        slot.insert_entry(Binding { value, cost });
        Ok(())
    }

    pub(crate) fn in_innermost(&self, name: &str) -> bool {
        self.scopes
            .last()
            .is_some_and(|scope| scope.contains_key(name))
    }

    pub(crate) fn only_global(&self) -> bool {
        self.scopes.len() == 1
    }

    pub(crate) fn global_names(&self) -> impl Iterator<Item = &String> {
        self.scopes[0].keys()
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
        Bind(String, Value),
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
            4 => ("[a-c]", value).prop_map(|(name, value)| Step::Bind(name, value)),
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
                    Step::Bind(name, value) => {
                        let mut bound = model.clone();
                        bound.last_mut().unwrap().1.insert(name.clone(), value.clone());
                        let (before, after) = (total(&model), total(&bound));
                        let fits = |before: usize, after: usize, max: Option<usize>| {
                            after <= before || max.is_none_or(|max| after <= max)
                        };
                        let accepted = fits(before.nodes, after.nodes, nodes)
                            && fits(before.bytes, after.bytes, bytes);
                        prop_assert_eq!(bindings.bind(&name, value, limits).is_ok(), accepted);
                        if accepted {
                            model = bound;
                        }
                    }
                }
                prop_assert_eq!(bindings.live, total(&model));
                for name in ["a", "b", "c"] {
                    prop_assert_eq!(bindings.get(name), lookup(&model, name));
                    prop_assert_eq!(
                        bindings.in_innermost(name),
                        model.last().unwrap().1.contains_key(name)
                    );
                }
            }
        }
    }
}
