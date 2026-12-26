//! How much the in-memory stores hold together.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::accounting::{for_each_value, resized_total, LimitExceeded, Measure};
use crate::error::BudgetError;
use crate::value::Value;

/// Charged for every value, name, and string on top of its content.
///
/// Content alone says little about memory: an array of `nil` has none, and
/// neither does an empty Storage object. With this and [`RECORD_BYTES`] the
/// estimate is 1.0 to 2.0 times the heap a counting allocator saw for arrays,
/// Maps, documents, and objects of various sizes. Only empty Maps are
/// overstated further.
const SLOT_BYTES: usize = 64;

/// Charged for every Map, document, Storage object, and Auth user: even with
/// one entry, a `BTreeMap` allocates room for eleven.
const RECORD_BYTES: usize = 512;

/// Charged for every array and Map: its copies share a header that counts them
/// and keeps the measure, and a short array has room for four items.
const SHARED_BYTES: usize = 128;

/// Estimated heap bytes of a record that holds strings and byte sequences of
/// these lengths.
pub(crate) fn record_bytes(lengths: impl IntoIterator<Item = usize>) -> usize {
    lengths.into_iter().fold(RECORD_BYTES, |total, length| {
        total.saturating_add(SLOT_BYTES).saturating_add(length)
    })
}

/// Estimated heap bytes of the document `fields` stored at `path`.
pub(crate) fn document_bytes(path: &str, fields: &BTreeMap<String, Value>) -> usize {
    let names = fields.keys().map(String::len);
    let values = fields.values().map(value_bytes);
    values.fold(
        record_bytes(names.chain([path.len()])),
        usize::saturating_add,
    )
}

/// Estimated heap bytes of a value and of all that is in it.
pub(crate) fn value_bytes(value: &Value) -> usize {
    let mut total = 0usize;
    for_each_value(value, |value| {
        let content = match value {
            Value::Map(map) => {
                record_bytes(map.keys().map(String::len)).saturating_add(SHARED_BYTES)
            }
            Value::Array(_) | Value::ArrayUnion(_) | Value::ArrayRemove(_) => SHARED_BYTES,
            other => Measure::of_node(other).cost.bytes,
        };
        total = total.saturating_add(SLOT_BYTES).saturating_add(content);
    });
    total
}

/// Shared aggregate byte ledger for the in-memory backends and staged writes.
///
/// The runtime attaches one ledger to all of them, so that
/// `RuntimeLimits::max_in_memory_backend_bytes` bounds them together. It is
/// public only because the backend traits use it in their signatures;
/// embedders normally configure the limit through `RuntimeLimits`.
#[derive(Debug, Clone)]
pub struct SharedByteBudget {
    inner: Arc<Mutex<SharedByteBudgetState>>,
}

#[derive(Debug)]
struct SharedByteBudgetState {
    used: usize,
    max: Option<usize>,
}

impl SharedByteBudget {
    pub fn new(max: Option<usize>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SharedByteBudgetState { used: 0, max })),
        }
    }

    fn state(&self) -> MutexGuard<'_, SharedByteBudgetState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The bytes that everything in this ledger counts now.
    pub fn used(&self) -> usize {
        self.state().used
    }

    pub(crate) fn set_max(&self, max: Option<usize>) {
        self.state().max = max;
    }

    fn resize(&self, previous: usize, next: usize) -> Result<(), BudgetError> {
        let mut state = self.state();
        state.used = resized_total(state.used, previous, next, state.max).map_err(
            |LimitExceeded { max }| BudgetError::exceeded("in-memory backend byte", max),
        )?;
        Ok(())
    }

    fn resize_unchecked(&self, previous: usize, next: usize) {
        let mut state = self.state();
        state.used = state.used.saturating_sub(previous).saturating_add(next);
    }
}

/// What one holder of records has, counted in exactly one ledger until it is
/// dropped.
#[derive(Debug)]
pub(crate) struct MemoryShare {
    held: usize,
    ledger: SharedByteBudget,
}

impl MemoryShare {
    pub(crate) fn new(ledger: SharedByteBudget) -> Self {
        Self { held: 0, ledger }
    }

    /// Count this share in `ledger` from now on. Its memory is already in use,
    /// so the move is never refused.
    pub(crate) fn move_to(&mut self, ledger: SharedByteBudget) {
        self.ledger.resize_unchecked(self.held, 0);
        ledger.resize_unchecked(0, self.held);
        self.ledger = ledger;
    }

    /// Replace `previous` bytes of this share with `next`. A refusal changes
    /// nothing.
    pub(crate) fn resize(&mut self, previous: usize, next: usize) -> Result<(), BudgetError> {
        self.ledger.resize(previous, next)?;
        self.held = self.held - previous + next;
        Ok(())
    }

    pub(crate) fn held(&self) -> usize {
        self.held
    }

    /// Hold `held` bytes even if the limit does not allow it, because they
    /// are in use already: a write is undone, or a host adds test data.
    pub(crate) fn hold_unchecked(&mut self, held: usize) {
        self.ledger.resize_unchecked(self.held, held);
        self.held = held;
    }
}

impl Default for MemoryShare {
    /// A share of its own unlimited ledger, for a store used without a runtime.
    fn default() -> Self {
        Self::new(SharedByteBudget::new(None))
    }
}

impl Clone for MemoryShare {
    /// A copy is more memory than the original's ledger agreed to, so it gets
    /// a ledger of its own with the same limit.
    fn clone(&self) -> Self {
        let ledger = SharedByteBudget::new(self.ledger.state().max);
        ledger.resize_unchecked(0, self.held);
        Self {
            held: self.held,
            ledger,
        }
    }
}

impl Drop for MemoryShare {
    fn drop(&mut self) {
        self.ledger.resize_unchecked(self.held, 0);
    }
}

#[cfg(test)]
mod tests {
    use proptest::collection::vec;
    use proptest::option;
    use proptest::prelude::*;

    use super::*;

    #[derive(Debug, Clone)]
    enum Step {
        /// Replace one stored item of the share, or add a new one.
        Resize {
            item: usize,
            next: usize,
        },
        RollBack,
        MoveToOtherLedger,
        Copy,
        Drop,
        SetMax(Option<usize>),
    }

    fn arb_step() -> impl Strategy<Value = Step> {
        prop_oneof![
            6 => (0..4usize, 0..50usize).prop_map(|(item, next)| Step::Resize { item, next }),
            1 => Just(Step::RollBack),
            1 => Just(Step::MoveToOtherLedger),
            1 => Just(Step::Copy),
            1 => Just(Step::Drop),
            1 => option::of(0..200usize).prop_map(Step::SetMax),
        ]
    }

    /// A share next to the items it was charged for.
    #[derive(Default)]
    struct Holder {
        share: MemoryShare,
        items: [usize; 4],
        checkpoint: [usize; 4],
        ledger: usize,
    }

    impl Holder {
        fn held(&self) -> usize {
            self.items.iter().sum()
        }
    }

    proptest! {
        #[test]
        fn a_ledger_holds_exactly_what_its_shares_hold(
            steps in vec((0..3usize, arb_step()), 0..60),
            max in option::of(0..200usize),
        ) {
            let mut maxes = [max, None];
            let ledgers = maxes.map(SharedByteBudget::new);
            let mut holders: [Holder; 3] = Default::default();
            for holder in &mut holders {
                holder.share.move_to(ledgers[0].clone());
            }
            for (index, step) in steps {
                let total = |holders: &[Holder], ledger: usize| -> usize {
                    holders.iter().filter(|h| h.ledger == ledger).map(Holder::held).sum()
                };
                let used = total(&holders, holders[index].ledger);
                let holder = &mut holders[index];
                match step {
                    Step::Resize { item, next } => {
                        let previous = holder.items[item];
                        let fits = next <= previous
                            || maxes[holder.ledger].is_none_or(|max| used - previous + next <= max);
                        prop_assert_eq!(holder.share.resize(previous, next).is_ok(), fits);
                        if fits {
                            holder.checkpoint = holder.items;
                            holder.items[item] = next;
                        }
                    }
                    Step::RollBack => {
                        holder.items = holder.checkpoint;
                        holder.share.hold_unchecked(holder.held());
                    }
                    Step::MoveToOtherLedger => {
                        holder.ledger = 1 - holder.ledger;
                        holder.share.move_to(ledgers[holder.ledger].clone());
                    }
                    Step::Copy => {
                        let copy = holder.share.clone();
                        prop_assert_eq!(copy.held(), holder.held());
                        prop_assert_eq!(ledgers[holder.ledger].state().used, used);
                        prop_assert_eq!(copy.ledger.state().max, maxes[holder.ledger]);
                    }
                    Step::Drop => {
                        let share = MemoryShare::new(ledgers[holder.ledger].clone());
                        *holder = Holder { share, ledger: holder.ledger, ..Holder::default() };
                    }
                    Step::SetMax(max) => {
                        maxes[holder.ledger] = max;
                        ledgers[holder.ledger].set_max(max);
                    }
                }
                for (ledger, budget) in ledgers.iter().enumerate() {
                    prop_assert_eq!(budget.state().used, total(&holders, ledger));
                }
            }
        }
    }
}
