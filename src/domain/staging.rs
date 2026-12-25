//! The `batch` or `transaction` block a script is in, and the writes that wait
//! for its end.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use super::memory::{document_bytes, MemoryShare, SharedByteBudget};
use crate::error::BackendByteLimitExceeded;
use crate::firestore::WriteOp;

/// The block a script is in.
pub(crate) enum Staging {
    /// No block is open.
    Normal(Backend),
    Batch(StagedWrites, Backend),
    /// The backend has a transaction open for this block.
    Transaction(StagedWrites),
}

/// What earlier `transaction` blocks have left in the backend.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Backend {
    Idle,
    /// A transaction that is neither committed nor rolled back.
    TransactionOpen,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BlockKind {
    Batch,
    Transaction,
}

/// What a script cannot do in every block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Operation {
    Open(BlockKind),
    Get,
    Query,
    Storage,
}

/// The open block does not allow an operation.
#[derive(Debug, PartialEq)]
pub(crate) struct NotAllowed {
    operation: Operation,
    inside: BlockKind,
}

impl Staging {
    /// The one place that decides what a script may do in which block.
    pub(crate) fn check(&self, operation: Operation) -> Result<(), NotAllowed> {
        let inside = match self {
            Self::Normal(_) => return Ok(()),
            Self::Batch(..) => BlockKind::Batch,
            Self::Transaction(writes) if operation == Operation::Get && writes.is_empty() => {
                return Ok(());
            }
            Self::Transaction(_) => BlockKind::Transaction,
        };
        Err(NotAllowed { operation, inside })
    }

    /// Enter a block. For a transaction, the backend has to have begun one.
    pub(crate) fn enter(
        &mut self,
        kind: BlockKind,
        writes: StagedWrites,
    ) -> Result<(), NotAllowed> {
        let Self::Normal(backend) = *self else {
            return self.check(Operation::Open(kind));
        };
        *self = match kind {
            BlockKind::Batch => Self::Batch(writes, backend),
            BlockKind::Transaction => Self::Transaction(writes),
        };
        Ok(())
    }

    pub(crate) fn writes_mut(&mut self) -> Option<&mut StagedWrites> {
        match self {
            Self::Normal(_) => None,
            Self::Batch(writes, _) | Self::Transaction(writes) => Some(writes),
        }
    }

    /// Leave the block with its writes. A transaction is still open in the
    /// backend then, until it is committed or rolled back.
    pub(crate) fn leave(&mut self) -> Vec<WriteOp> {
        let backend = match self {
            Self::Normal(backend) | Self::Batch(_, backend) => *backend,
            Self::Transaction(_) => Backend::TransactionOpen,
        };
        match std::mem::replace(self, Self::Normal(backend)) {
            Self::Normal(_) => Vec::new(),
            Self::Batch(writes, _) | Self::Transaction(writes) => writes.into_writes(),
        }
    }

    /// The backend has committed or rolled back the transaction of a block
    /// that the script has left.
    pub(crate) fn transaction_closed(&mut self) {
        if let Self::Normal(backend) = self {
            *backend = Backend::Idle;
        }
    }
}

impl fmt::Display for BlockKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Batch => "batch",
            Self::Transaction => "transaction",
        })
    }
}

impl fmt::Display for NotAllowed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inside = self.inside;
        match (self.operation, inside) {
            (Operation::Open(kind), _) => write!(f, "nested {kind} is not allowed"),
            (Operation::Query, _) => write!(f, "queries are not allowed inside {inside}"),
            (Operation::Storage, _) => write!(f, "storage APIs are not allowed inside {inside}"),
            (Operation::Get, BlockKind::Batch) => write!(f, "get is not allowed inside batch"),
            (Operation::Get, BlockKind::Transaction) => write!(
                f,
                "get is not allowed after the first write in a transaction"
            ),
        }
    }
}

impl Error for NotAllowed {}

/// Writes that wait for their block to commit, in script order.
///
/// They count in the ledger of the in-memory backends, whichever backend they
/// are for: waiting must not get a write around the memory limit.
pub(crate) struct StagedWrites {
    writes: Vec<WriteOp>,
    memory: MemoryShare,
}

impl StagedWrites {
    pub(crate) fn new(ledger: SharedByteBudget) -> Self {
        Self {
            writes: Vec::new(),
            memory: MemoryShare::new(ledger),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.writes.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }

    pub(crate) fn push(&mut self, write: WriteOp) -> Result<(), BackendByteLimitExceeded> {
        self.memory.resize(0, write_bytes(&write))?;
        self.writes.push(write);
        Ok(())
    }

    /// Forget every write after the first `len`.
    pub(crate) fn truncate(&mut self, len: usize) {
        let forgotten: usize = self.writes.drain(len..).map(|w| write_bytes(&w)).sum();
        self.memory.hold_unchecked(self.memory.held() - forgotten);
    }

    /// Hand the writes over, which no longer count from here on.
    pub(crate) fn into_writes(self) -> Vec<WriteOp> {
        self.writes
    }
}

/// A write takes as much memory as the document it carries.
fn write_bytes(write: &WriteOp) -> usize {
    match write {
        WriteOp::Set { path, data, .. } | WriteOp::Update { path, data } => {
            document_bytes(path, data)
        }
        WriteOp::Delete { path } => document_bytes(path, &BTreeMap::new()),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::Backend::{Idle, TransactionOpen};
    use super::BlockKind::{Batch, Transaction};
    use super::*;
    use crate::domain::paths::DocumentPath;

    /// The open block, how many writes it has staged, and the backend.
    type State = (Option<BlockKind>, usize, Backend);

    const NORMAL: State = (None, 0, Idle);
    const LEFT_OPEN: State = (None, 0, TransactionOpen);

    fn state_of(staging: &Staging) -> State {
        match staging {
            Staging::Normal(backend) => (None, 0, *backend),
            Staging::Batch(writes, backend) => (Some(Batch), writes.len(), *backend),
            Staging::Transaction(writes) => (Some(Transaction), writes.len(), TransactionOpen),
        }
    }

    fn enter(staging: &mut Staging, kind: BlockKind) -> Result<(), NotAllowed> {
        staging.enter(kind, StagedWrites::new(SharedByteBudget::new(None)))
    }

    fn stage(staging: &mut Staging) {
        if let Some(writes) = staging.writes_mut() {
            let path = "c/d".parse().unwrap();
            writes.push(WriteOp::Delete { path }).unwrap();
        }
    }

    fn staging_in((block, writes, backend): State) -> Staging {
        let mut staging = Staging::Normal(backend);
        if let Some(kind) = block {
            enter(&mut staging, kind).unwrap();
        }
        (0..writes).for_each(|_| stage(&mut staging));
        assert_eq!(state_of(&staging), (block, writes, backend));
        staging
    }

    proptest! {
        #[test]
        fn exactly_the_waiting_writes_count_in_the_ledger(
            // Stage a write to this path, or forget half of the writes.
            steps in prop::collection::vec(prop::option::weighted(0.8, "c/[a-z]{1,200}"), 0..20),
            max in 0..10_000usize,
        ) {
            let mut writes = StagedWrites::new(SharedByteBudget::new(Some(max)));
            let mut paths = Vec::new();
            for step in steps {
                if let Some(path) = step {
                    let path: DocumentPath = path.parse().unwrap();
                    let bytes = document_bytes(&path, &BTreeMap::new());
                    let fits = writes.memory.held() + bytes <= max;
                    let staged = writes.push(WriteOp::Delete { path: path.clone() });
                    prop_assert_eq!(staged.is_ok(), fits);
                    paths.extend(fits.then_some(path));
                } else {
                    paths.truncate(paths.len() / 2);
                    writes.truncate(paths.len());
                }
                let bytes = paths.iter().map(|path| document_bytes(path, &BTreeMap::new()));
                prop_assert_eq!(writes.memory.held(), bytes.sum::<usize>());
            }
            let left = writes.into_writes().into_iter().map(|write| match write {
                WriteOp::Delete { path } => path,
                other => unreachable!("{other:?}"),
            });
            prop_assert_eq!(left.collect::<Vec<_>>(), paths);
        }
    }

    #[test]
    fn each_operation_is_allowed_or_refused_in_each_state() {
        const OPERATIONS: [Operation; 5] = [
            Operation::Open(Batch),
            Operation::Open(Transaction),
            Operation::Get,
            Operation::Query,
            Operation::Storage,
        ];
        let in_batch = [
            "nested batch is not allowed",
            "nested transaction is not allowed",
            "get is not allowed inside batch",
            "queries are not allowed inside batch",
            "storage APIs are not allowed inside batch",
        ];
        let before_the_first_write = [
            "nested batch is not allowed",
            "nested transaction is not allowed",
            "",
            "queries are not allowed inside transaction",
            "storage APIs are not allowed inside transaction",
        ];
        let mut after_the_first_write = before_the_first_write;
        after_the_first_write[2] = "get is not allowed after the first write in a transaction";

        for (state, refusals) in [
            (NORMAL, [""; 5]),
            (LEFT_OPEN, [""; 5]),
            ((Some(Batch), 0, Idle), in_batch),
            ((Some(Batch), 1, Idle), in_batch),
            ((Some(Batch), 0, TransactionOpen), in_batch),
            ((Some(Batch), 1, TransactionOpen), in_batch),
            (
                (Some(Transaction), 0, TransactionOpen),
                before_the_first_write,
            ),
            (
                (Some(Transaction), 1, TransactionOpen),
                after_the_first_write,
            ),
        ] {
            let mut staging = staging_in(state);
            for (operation, refusal) in OPERATIONS.into_iter().zip(refusals) {
                let answer = staging.check(operation).map_err(|e| e.to_string());
                let expected = match refusal {
                    "" => Ok(()),
                    refusal => Err(refusal.to_string()),
                };
                assert_eq!(answer, expected, "{operation:?} in {state:?}");
                if let (Operation::Open(kind), Err(refusal)) = (operation, answer) {
                    let entered = enter(&mut staging, kind).map_err(|e| e.to_string());
                    assert_eq!(entered, Err(refusal), "{operation:?} in {state:?}");
                    assert_eq!(state_of(&staging), state, "{operation:?}");
                }
            }
        }
    }

    #[test]
    fn each_step_leads_from_each_state_to_the_next() {
        let batch = |writes, backend| (Some(Batch), writes, backend);
        let transaction = |writes| (Some(Transaction), writes, TransactionOpen);
        // The state, and the one after a write, leaving the block, and closing
        // the transaction in the backend.
        for (state, written, left, closed) in [
            (NORMAL, NORMAL, NORMAL, NORMAL),
            (LEFT_OPEN, LEFT_OPEN, LEFT_OPEN, NORMAL),
            (batch(0, Idle), batch(1, Idle), NORMAL, batch(0, Idle)),
            (
                batch(1, TransactionOpen),
                batch(2, TransactionOpen),
                LEFT_OPEN,
                batch(1, TransactionOpen),
            ),
            (transaction(0), transaction(1), LEFT_OPEN, transaction(0)),
            (transaction(1), transaction(2), LEFT_OPEN, transaction(1)),
        ] {
            let mut staging = staging_in(state);
            stage(&mut staging);
            assert_eq!(state_of(&staging), written, "a write in {state:?}");

            let mut staging = staging_in(state);
            assert_eq!(staging.leave().len(), state.1);
            assert_eq!(state_of(&staging), left, "leaving {state:?}");

            let mut staging = staging_in(state);
            staging.transaction_closed();
            assert_eq!(state_of(&staging), closed, "closing in {state:?}");
        }
        for backend in [Idle, TransactionOpen] {
            for (kind, entered) in [(Batch, batch(0, backend)), (Transaction, transaction(0))] {
                let mut staging = Staging::Normal(backend);
                enter(&mut staging, kind).unwrap();
                assert_eq!(state_of(&staging), entered, "{kind:?} from {backend:?}");
            }
        }
    }
}
