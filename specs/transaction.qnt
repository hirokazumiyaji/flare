// Flare's batch / transaction / rollback state machine, after
// docs/spec.md §8; the Rust it mirrors is in src/domain/staging.rs,
// src/runtime/evaluator.rs and src/runtime/builtins/firestore.rs.
// Where docs/spec.md and this spec disagree, docs/spec.md is right.
// It is safety within the explored bounds, not a proof.

module mutation {
  type Mutation = NoMutation | StagedAppliedAtOnce | PartialBatch
    | StampPerWrite | EmptyCommitReverts | FailedRollbackClosesServer
    | RefusedCommitSkipsRollback | GetAfterWrite | ReadLiveStore
    | UnknownRetries
}

module transaction {
  import mutation.*
  const DOCS: Set[str]
  const VALUES: Set[int]
  const BROKEN: Mutation

  type Doc = Missing | Value(int) | Stamp(int)
  type WriteOp = OpSet({ path: str, v: int }) | OpSetStamp({ path: str })
               | OpUpdate({ path: str, v: int }) | OpDelete({ path: str })
  type Backend = Idle | TransactionOpen
  type Staging = Normal(Backend)
               | Batch({ writes: List[WriteOp], backend: Backend })
               | Transaction(List[WriteOp])
  type Outcome = Applied | Refused | Unknown(bool)
  type GotDoc = GotRefused | Got(Doc)
  type Action = Init | Enter({ kind: str, rollbackOk: bool })
              | Write(WriteOp) | Get({ path: str, got: GotDoc })
              | Rescue(int) | Leave({ outcome: Outcome, rollbackOk: bool })
              | WriteByOthers({ path: str, v: int })

  type State = {
    staging: Staging, open: bool,
    docs: str -> Doc, expected: str -> Doc,
    clock: int, snapshot: str -> Doc,
    lastRead: { path: str, got: GotDoc }, readOutsideSnapshot: bool,
    applied: int, expectedApplied: int,
    rollbackFailed: bool, lastAction: Action, ok: bool,
  }

  var s: State

  pure def stagedOf(st: Staging): List[WriteOp] = match st { | Normal(_) => [] | Batch(b) => b.writes | Transaction(w) => w }
  pure def backendOf(st: Staging): Backend = match st { | Normal(b) => b | Batch(b) => b.backend | Transaction(_) => TransactionOpen }
  pure def isNormal(st: Staging): bool = match st { | Normal(_) => true | _ => false }
  pure def isTx(st: Staging): bool = match st { | Transaction(_) => true | _ => false }
  pure def writesAllowed(st: Staging): bool = not(isNormal(st))
  pure def getAllowed(st: Staging): bool = match st { | Normal(_) => true | Batch(_) => false | Transaction(w) => w.length() == 0 }
  pure def withStaged(st: Staging, w: List[WriteOp]): Staging = match st { | Normal(b) => Normal(b) | Batch(b) => Batch({ writes: w, backend: b.backend }) | Transaction(_) => Transaction(w) }
  pure def opPath(op: WriteOp): str = match op { | OpSet(x) => x.path | OpSetStamp(x) => x.path | OpUpdate(x) => x.path | OpDelete(x) => x.path }
  pure def hasStamp(ops: List[WriteOp]): bool = ops.indices().fold(false, (acc, i) => acc or match ops.nth(i) { | OpSetStamp(_) => true | _ => false })
  pure def oneWriteOn(docs: str -> Doc, clk: int, op: WriteOp): str -> Doc = match op {
    | OpSet(x) => docs.put(x.path, Value(x.v)) | OpSetStamp(x) => docs.put(x.path, Stamp(clk))
    | OpUpdate(x) => docs.put(x.path, Value(x.v)) | OpDelete(x) => docs.put(x.path, Missing) }

  // A commit applies its writes one after the other, so an
  // `update` sees earlier writes in the same commit.  `missesSeq`
  // reports whether any `update` sees Missing in that walk.
  pure def missesSeq(docs: str -> Doc, ops: List[WriteOp]): bool =
    ops.indices().fold({ docs: docs, missed: false }, (acc, i) =>
      val op = ops.nth(i)
      match op {
        | OpUpdate(x) => if (acc.docs.get(x.path) == Missing) { docs: acc.docs, missed: true }
                         else { docs: oneWriteOn(acc.docs, 0, op), missed: acc.missed }
        | _ => { docs: oneWriteOn(acc.docs, 0, op), missed: acc.missed } }).missed
  pure def applyAtOneClock(docs: str -> Doc, clk: int, ops: List[WriteOp]): str -> Doc =
    ops.foldl(docs, (acc, op) => oneWriteOn(acc, clk, op))
  // Mutant StampPerWrite: every stamp picks its own clock.
  pure def applyPerWriteClock(docs: str -> Doc, clk: int, ops: List[WriteOp]): str -> Doc =
    ops.indices().fold(docs, (acc, i) => oneWriteOn(acc, clk + i, ops.nth(i)))

  pure val emptyDocs: str -> Doc = DOCS.mapBy(_ => Missing)

  action init = all {
    s' = { staging: Normal(Idle), open: false, docs: emptyDocs, expected: emptyDocs,
           clock: 0, snapshot: emptyDocs, lastRead: { path: "", got: GotRefused },
           readOutsideSnapshot: false, applied: 0, expectedApplied: 0,
           rollbackFailed: false, lastAction: Init, ok: true },
  }

  // `Enter(transaction)` with Normal(TransactionOpen) first retries the rollback
  // (`roll_back_open_transaction` in src/runtime/evaluator.rs); on refusal, no block opens.
  action enter(kind, rollbackOk) = all {
    kind == "batch" or kind == "transaction", isNormal(s.staging),
    val priorRb = backendOf(s.staging) == TransactionOpen
    val retried = not(kind == "transaction" and priorRb) or rollbackOk
    val newBackend = if (retried and kind == "transaction") TransactionOpen else backendOf(s.staging)
    val newStaging = if (not(retried)) Normal(backendOf(s.staging))
                     else if (kind == "transaction") Transaction([])
                     else Batch({ writes: [], backend: newBackend })
    s' = { ...s, staging: newStaging, open: isTx(newStaging) or newBackend == TransactionOpen,
           snapshot: s.docs, lastRead: { path: "", got: GotRefused },
           readOutsideSnapshot: false, rollbackFailed: not(retried),
           lastAction: Enter({ kind: kind, rollbackOk: rollbackOk }), ok: retried },
  }

  // One write entry point.  Inside a block it stages (`Staging::writes_mut`);
  // outside, it applies directly.  An ordinary update on Missing is refused;
  // staged misses are caught at commit time.
  action write(op) =
    val missed = match op { | OpUpdate(x) => s.docs.get(x.path) == Missing | _ => false }
    val tick = match op { | OpSetStamp(_) => s.clock + 1 | _ => s.clock }
    val leak = BROKEN == StagedAppliedAtOnce
    all {
      DOCS.contains(opPath(op)), isNormal(s.staging) implies not(missed),
      s' = if (writesAllowed(s.staging))
             { ...s, staging: withStaged(s.staging, stagedOf(s.staging).append(op)),
               docs: if (leak) oneWriteOn(s.docs, s.clock, op) else s.docs,
               lastAction: Write(op), ok: true }
           else { ...s, docs: oneWriteOn(s.docs, tick, op),
                  expected: oneWriteOn(s.expected, tick, op), clock: tick,
                  lastAction: Write(op), ok: true },
    }

  // Get is refused in a batch, or in a transaction after the first staged write.
  action doGet(path) = all {
    DOCS.contains(path),
    val allowed = getAllowed(s.staging) or BROKEN == GetAfterWrite
    val from = if (isNormal(s.staging) or BROKEN == ReadLiveStore) s.docs else s.snapshot
    val got = if (allowed) Got(from.get(path)) else GotRefused
    val divergent = isTx(s.staging) and match got { | Got(d) => d != s.snapshot.get(path) | GotRefused => false }
    s' = { ...s, lastRead: { path: path, got: got },
           readOutsideSnapshot: s.readOutsideSnapshot or divergent,
           lastAction: Get({ path: path, got: got }), ok: allowed },
  }

  action rescue(cp) = all {
    writesAllowed(s.staging), cp >= 0, cp <= stagedOf(s.staging).length(),
    s' = { ...s, staging: withStaged(s.staging, stagedOf(s.staging).slice(0, cp)),
           lastAction: Rescue(cp), ok: true },
  }

  // Leave a block.  The transaction's abort is bundled in via `rollbackOk`;
  // `Applied` (and `Unknown(true)`) require every sequential update to hit a non-Missing doc.
  action leave(outcome, rollbackOk) =
    val writes = stagedOf(s.staging)
    val isStamp = hasStamp(writes)
    val stampTick = if (isStamp) s.clock + 1 else s.clock
    val missed = missesSeq(s.docs, writes)
    val applyChosen = match outcome { | Applied => true | Refused => false | Unknown(a) => a }
    val reverts = BROKEN == EmptyCommitReverts and outcome == Applied and writes.length() == 0
    val partial = BROKEN == PartialBatch and outcome == Refused and writes.length() > 0
    val skipsRollback = BROKEN == RefusedCommitSkipsRollback and isTx(s.staging) and outcome != Applied
    val failedRbClosed = BROKEN == FailedRollbackClosesServer and isTx(s.staging) and outcome != Applied and not(rollbackOk)
    val newDocs = if (reverts) s.snapshot
                  else if (partial) oneWriteOn(s.docs, stampTick, writes.nth(0))
                  else if (applyChosen) (if (BROKEN == StampPerWrite) applyPerWriteClock(s.docs, stampTick, writes)
                                         else applyAtOneClock(s.docs, stampTick, writes))
                  else s.docs
    val newExpected = if (applyChosen and writes.length() > 0) applyAtOneClock(s.expected, stampTick, writes) else s.expected
    val recordApplied = (applyChosen or partial) and writes.length() > 0
    val expectedBump = if (applyChosen and writes.length() > 0) 1 else 0
    val appliedBump = if (not(recordApplied)) 0
                      else if (BROKEN == UnknownRetries and (outcome == Unknown(true) or outcome == Unknown(false))) 2
                      else 1
    val baseStaging = match s.staging {
      | Transaction(_) => if (outcome == Applied or rollbackOk) Normal(Idle) else Normal(TransactionOpen)
      | Batch(b) => Normal(b.backend) | Normal(_) => s.staging }
    val baseOpen = match s.staging {
      | Transaction(_) => not(outcome == Applied) and not(rollbackOk)
      | Batch(b) => b.backend == TransactionOpen | Normal(_) => false }
    val newStaging = if (skipsRollback) Normal(TransactionOpen) else if (failedRbClosed) Normal(Idle) else baseStaging
    all {
      writesAllowed(s.staging), not(applyChosen and missed),
      s' = { ...s, staging: newStaging, open: baseOpen or skipsRollback,
             rollbackFailed: baseOpen and not(failedRbClosed) and not(skipsRollback),
             docs: newDocs, expected: newExpected,
             clock: if (recordApplied and isStamp) stampTick else s.clock,
             applied: s.applied + appliedBump, expectedApplied: s.expectedApplied + expectedBump,
             lastAction: Leave({ outcome: outcome, rollbackOk: rollbackOk }), ok: outcome == Applied },
    }

  action writeByOthers(path, v) = all {
    DOCS.contains(path), VALUES.contains(v),
    s' = { ...s, docs: s.docs.put(path, Value(v)),
           expected: s.expected.put(path, Value(v)),
           lastAction: WriteByOthers({ path: path, v: v }), ok: true },
  }

  action step = any {
    nondet k = Set("batch", "transaction").oneOf() {
      nondet ok = Set(true, false).oneOf() { enter(k, ok) } },
    nondet p = DOCS.oneOf() { nondet v = VALUES.oneOf() { any {
      write(OpSet({ path: p, v: v })), write(OpSetStamp({ path: p })),
      write(OpUpdate({ path: p, v: v })), write(OpDelete({ path: p })),
      writeByOthers(p, v) } } },
    nondet p = DOCS.oneOf() { doGet(p) },
    nondet c = 0.to(2).oneOf() { rescue(c) },
    nondet o = Set(Applied, Refused, Unknown(true), Unknown(false)).oneOf() {
      nondet rb = Set(true, false).oneOf() { leave(o, rb) } },
  }

  val I_visible: bool = DOCS.forall(p => s.docs.get(p) == s.expected.get(p))
  val I_open_is_known: bool =
    s.open implies (isTx(s.staging) or backendOf(s.staging) == TransactionOpen)
  val I_rollback_attempted: bool =
    (isNormal(s.staging) and backendOf(s.staging) == TransactionOpen)
      implies s.rollbackFailed
  val I_no_get_after_write: bool = match s.lastAction {
    | Get(g) => match g.got {
                | Got(_) => isNormal(s.staging) or getAllowed(s.staging)
                | GotRefused => true }
    | _ => true }
  val I_snapshot_reads: bool = not(s.readOutsideSnapshot)
  val I_applied_once: bool = s.applied <= s.expectedApplied
  val inv: bool = all { I_visible, I_open_is_known, I_rollback_attempted,
                        I_no_get_after_write, I_snapshot_reads, I_applied_once }

  pure def setOp(p: str, v: int): WriteOp = OpSet({ path: p, v: v })
  pure def stampOp(p: str): WriteOp = OpSetStamp({ path: p })
  pure def updOp(p: str, v: int): WriteOp = OpUpdate({ path: p, v: v })
  pure def delOp(p: str): WriteOp = OpDelete({ path: p })

  run batchCommitsMixedOpsAtOneClockTest =
    init.then(write(setOp("a", 1))).then(enter("batch", true))
      .then(write(setOp("b", 2))).then(write(updOp("a", 2)))
      .then(write(stampOp("a"))).then(write(stampOp("b"))).then(leave(Applied, true))
      .expect(s.docs.get("a") == Stamp(s.clock) and s.docs.get("b") == Stamp(s.clock)
               and s.docs == s.expected and s.ok)

  run batchSetThenUpdateSucceedsTest =
    init.then(enter("batch", true)).then(write(setOp("a", 1)))
      .then(write(updOp("a", 2))).then(leave(Applied, true))
      .expect(s.docs.get("a") == Value(2) and s.ok)

  run batchDeleteThenUpdateRefusesTest =
    init.then(write(setOp("a", 1))).then(enter("batch", true)).then(write(delOp("a")))
      .then(write(updOp("a", 2))).then(leave(Refused, true))
      .expect(s.docs.get("a") == Value(1) and s.docs == s.expected)

  run unknownTrueBlockedWhenUpdateMissesTest =
    init.then(enter("batch", true)).then(write(updOp("a", 1))).then(leave(Unknown(false), true))
      .expect(s.docs.get("a") == Missing and not(s.ok))

  run transactionReadsThenWritesTest =
    init.then(write(setOp("a", 1))).then(enter("transaction", true)).then(doGet("a"))
      .then(write(setOp("b", 2))).then(leave(Applied, true))
      .expect(s.lastRead.got == Got(Value(1)) and s.docs.get("b") == Value(2) and s.docs == s.expected)

  run getRefusedInBatchAndAfterFirstWriteTest =
    init.then(enter("batch", true)).then(doGet("a"))
      .expect(s.lastRead.got == GotRefused and not(s.ok))
      .then(leave(Refused, true)).then(enter("transaction", true))
      .then(write(setOp("a", 1))).then(doGet("a")).expect(s.lastRead.got == GotRefused)
      .then(rescue(0)).then(doGet("a")).expect(s.lastRead.got == Got(Missing) and s.ok)

  run rescueNestedThenCommitTest =
    init.then(enter("transaction", true)).then(write(setOp("a", 1))).then(write(setOp("b", 1)))
      .then(rescue(1)).then(write(setOp("b", 2))).then(rescue(1))
      .then(write(setOp("b", 2))).then(leave(Applied, true))
      .expect(s.docs.get("a") == Value(1) and s.docs.get("b") == Value(2) and s.docs == s.expected)

  run rollbackFailsThenRetriesTest =
    init.then(enter("transaction", true)).then(write(setOp("a", 1))).then(leave(Refused, false))
      .expect(backendOf(s.staging) == TransactionOpen and s.rollbackFailed and s.open)
      .then(write(setOp("b", 2))).expect(s.docs.get("b") == Value(2))
      .then(enter("batch", true)).then(write(setOp("a", 2))).then(leave(Applied, true))
      .expect(backendOf(s.staging) == TransactionOpen)
      .then(enter("transaction", false)).expect(not(s.ok) and isNormal(s.staging))
      .then(enter("transaction", true)).then(write(setOp("b", 1))).then(leave(Applied, true))
      .expect(s.docs.get("b") == Value(1) and s.docs == s.expected and not(s.rollbackFailed))

  // An empty commit must not bring back the snapshot (#271).
  run emptyCommitKeepsWritesOfOthersTest =
    init.then(enter("batch", true)).then(writeByOthers("a", 1)).then(leave(Applied, true))
      .then(enter("transaction", true)).then(writeByOthers("b", 2)).then(leave(Applied, true))
      .expect(s.docs.get("a") == Value(1) and s.docs.get("b") == Value(2) and s.docs == s.expected)

  run unknownOutcomesNoRetryTest =
    init.then(enter("batch", true)).then(write(setOp("a", 1))).then(leave(Unknown(true), true))
      .expect(s.docs.get("a") == Value(1) and s.applied == 1)
      .then(enter("transaction", true)).then(write(setOp("b", 2))).then(leave(Unknown(false), true))
      .expect(s.docs.get("b") == Missing and s.applied == 1)
      .then(enter("transaction", true)).then(write(setOp("b", 2))).then(leave(Unknown(true), false))
      .expect(s.docs.get("b") == Value(2) and s.applied == 2 and s.open)
      .then(enter("transaction", true)).then(leave(Unknown(false), false))
      .expect(s.applied == 2 and s.open)

  run writeByOthersUnderTransactionSnapshotTest =
    init.then(write(setOp("a", 1))).then(enter("transaction", true))
      .then(doGet("a")).expect(s.lastRead.got == Got(Value(1)))
      .then(writeByOthers("a", 2)).then(doGet("a"))
      .expect(s.lastRead.got == Got(Value(1)) and not(s.readOutsideSnapshot) and s.docs.get("a") == Value(2))
      .then(leave(Applied, true)).then(doGet("a")).expect(s.lastRead.got == Got(Value(2)))
}

module transaction_ok { import mutation.* import transaction(DOCS=Set("a","b"),VALUES=Set(1,2),BROKEN=NoMutation).* }
module transaction_mut_staged_applied_at_once { import mutation.* import transaction(DOCS=Set("a","b"),VALUES=Set(1,2),BROKEN=StagedAppliedAtOnce).* }
module transaction_mut_partial_batch { import mutation.* import transaction(DOCS=Set("a","b"),VALUES=Set(1,2),BROKEN=PartialBatch).* }
module transaction_mut_stamp_per_write { import mutation.* import transaction(DOCS=Set("a","b"),VALUES=Set(1,2),BROKEN=StampPerWrite).* }
module transaction_mut_empty_commit_reverts { import mutation.* import transaction(DOCS=Set("a","b"),VALUES=Set(1,2),BROKEN=EmptyCommitReverts).* }
module transaction_mut_failed_rollback_closes_server { import mutation.* import transaction(DOCS=Set("a","b"),VALUES=Set(1,2),BROKEN=FailedRollbackClosesServer).* }
module transaction_mut_refused_commit_skips_rollback { import mutation.* import transaction(DOCS=Set("a","b"),VALUES=Set(1,2),BROKEN=RefusedCommitSkipsRollback).* }
module transaction_mut_get_after_write { import mutation.* import transaction(DOCS=Set("a","b"),VALUES=Set(1,2),BROKEN=GetAfterWrite).* }
module transaction_mut_read_live_store { import mutation.* import transaction(DOCS=Set("a","b"),VALUES=Set(1,2),BROKEN=ReadLiveStore).* }
module transaction_mut_unknown_retries { import mutation.* import transaction(DOCS=Set("a","b"),VALUES=Set(1,2),BROKEN=UnknownRetries).* }
