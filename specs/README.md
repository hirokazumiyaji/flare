# Models

State machines in [Quint](https://quint-lang.org) for the parts of flare where a
bug hides in the order of events.

| Model | Describes |
|---|---|
| `transaction.qnt` | `batch` and `transaction` (`docs/spec.md` §8): staged writes, `rescue`, commits without an answer, rollbacks that fail |

`docs/spec.md` is right where a model disagrees with it. Whoever changes a rule
there changes the model in the same pull request.

A check covers all histories up to some length, and random ones that are longer.
This is safety within these bounds, not a proof.

## Commands

Both scripts need [mise](https://mise.jdx.dev), which fetches Quint 0.35.0 and
Java 21.

- `scripts/check-specs.sh` checks types, runs the scenarios, and looks for a
  history that violates an invariant: all histories of 3 steps with Apalache,
  then 10,000 random ones of 10 steps. For every broken variant of a model
  (`module transaction_mut_…`) it has to find one. This takes about 4 minutes.
  Apalache does not finish 4 steps within 8.
- `scripts/gen-traces.sh` writes what happens in the scenarios and in four random
  runs of 20 steps to `specs/traces/`, one state per line. The seeds are fixed,
  so a second run changes nothing.

## Replaying the traces

`cargo test --test mbt` replays every trace on the runtime with the in-memory
backend. After each step it compares the documents, what `get` returned, whether
the backend still has a transaction, how many commits it has applied, and how a
block ended. `Refused` is replayed once for each thing that it stands for. This
needs neither Quint nor a network.

With `--features emulator` and `FIRESTORE_EMULATOR_HOST`, the traces also run on
the Firestore emulator, except those in which a write has to wait for the locks
of a transaction.

When a replay fails, the message has the trace, the step and the script. Either
flare or the model is wrong, and `docs/spec.md` says which. After a change to a
model, run both scripts and commit the new traces with it. A new action also
needs a step in `tests/mbt/`.

## `transaction.qnt`

| Action | In the code |
|---|---|
| `enter` | `builtin_batch`, `builtin_transaction`, `Evaluator::run_staged_block`; before a transaction also `roll_back_open_transaction` |
| `write` | `Evaluator::dispatch_write`; inside a block it only stages |
| `doGet` | `builtin_get`, `Staging::check` |
| `rescue` | `eval_try_rescue_expr`, `StagedWrites::truncate` |
| `leave` | the end of a block, `StagedBlockGuard`, `RollbackGuard` |
| `writeByOthers` | another client of the same database |

| State | In the code |
|---|---|
| `staging` | `Staging` in `src/domain/staging.rs` |
| `docs` | the documents in the backend |
| `open` | whether the backend has a transaction that is neither committed nor rolled back |
| `clock` | the number of commits that contain a `server_timestamp()` |
| `snapshot` | what `get` reads inside a transaction |
| `lastRead`, `lastAction`, `ok` | the last step, its result, and whether it succeeded |
| `expected`, `applied`, `expectedApplied`, `readOutsideSnapshot`, `rollbackFailed` | only for the invariants |

| Invariant | Broken by |
|---|---|
| `I_visible`: the backend has exactly the writes that were committed, with one time for each commit | `staged_applied_at_once`, `partial_batch`, `stamp_per_write`, `empty_commit_reverts` |
| `I_open_is_known`: flare knows when a transaction is open in the backend | `failed_rollback_closes_server` |
| `I_rollback_attempted`: a transaction stays open only if its rollback failed | `refused_commit_skips_rollback` |
| `I_no_get_after_write`: no `get` in a batch or after the first write of a transaction | `get_after_write` |
| `I_snapshot_reads`: a transaction reads the state from its beginning | `read_live_store` |
| `I_applied_once`: a commit without an answer is not sent again | `unknown_retries` |

What the model leaves out:

- There are two documents with one field, and two values.
- `Refused` stands for everything that ends a block without a commit: an error of
  the script, a limit, a panic, or a refusal by the backend. An `update` of a
  missing document is always refused.
- Other clients write only between two steps. That Firestore refuses a commit
  because of them is again `Refused`.
- Queries, Storage and time limits are missing.
