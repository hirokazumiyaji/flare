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
    Normal,
    Batch(StagedWrites),
    Transaction(StagedWrites),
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
            Self::Normal => return Ok(()),
            Self::Batch(_) => BlockKind::Batch,
            Self::Transaction(writes) if operation == Operation::Get && writes.is_empty() => {
                return Ok(());
            }
            Self::Transaction(_) => BlockKind::Transaction,
        };
        Err(NotAllowed { operation, inside })
    }

    pub(crate) fn writes_mut(&mut self) -> Option<&mut StagedWrites> {
        match self {
            Self::Normal => None,
            Self::Batch(writes) | Self::Transaction(writes) => Some(writes),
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
    use super::*;

    fn staged(writes: usize) -> StagedWrites {
        let mut staged = StagedWrites::new(SharedByteBudget::new(None));
        for _ in 0..writes {
            let path = "c/d".to_string();
            staged.push(WriteOp::Delete { path }).unwrap();
        }
        staged
    }

    #[test]
    fn each_operation_is_allowed_or_refused_in_each_state() {
        const OPERATIONS: [Operation; 5] = [
            Operation::Open(BlockKind::Batch),
            Operation::Open(BlockKind::Transaction),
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

        for (state, staging, refusals) in [
            ("no block", Staging::Normal, [""; 5]),
            ("batch", Staging::Batch(staged(0)), in_batch),
            ("batch with a write", Staging::Batch(staged(1)), in_batch),
            (
                "transaction",
                Staging::Transaction(staged(0)),
                before_the_first_write,
            ),
            (
                "transaction with a write",
                Staging::Transaction(staged(1)),
                after_the_first_write,
            ),
        ] {
            for (operation, refusal) in OPERATIONS.into_iter().zip(refusals) {
                let answer = staging.check(operation).map_err(|e| e.to_string());
                let expected = match refusal {
                    "" => Ok(()),
                    refusal => Err(refusal.to_string()),
                };
                assert_eq!(answer, expected, "{operation:?} in {state}");
            }
        }
    }
}
