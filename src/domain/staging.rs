//! The writes of an open `batch` or `transaction` block.

use std::collections::BTreeMap;

use super::memory::{document_bytes, MemoryShare, SharedByteBudget};
use crate::error::BackendByteLimitExceeded;
use crate::firestore::WriteOp;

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
