# Models

State machines in [Quint](https://quint-lang.org) for the parts of flare where a
bug hides in the order of events.

| Model | Describes | All histories of |
|---|---|---|
| `transaction.qnt` | `batch` and `transaction` (`docs/spec.md` §8): staged writes, `rescue`, commits without an answer, rollbacks that fail | 3 steps |
| `budget.qnt` | the memory that the in-memory stores and staged writes count together (§13): what a refusal changes, and what a rollback releases | 5 steps |
| `bindings.qnt` | the variables of a script and what their values count together (§13): what the end of a scope and a refusal release | 5 steps |

`docs/spec.md` is right where a model disagrees with it. Whoever changes a rule
there changes the model in the same pull request.

A check covers all histories up to some length, and random ones that are longer.
This is safety within these bounds, not a proof.

## Commands

Both scripts need [mise](https://mise.jdx.dev), which fetches Quint 0.35.0 and
Java 21.

- `scripts/check-specs.sh` checks types, runs the scenarios, and looks for a
  history that violates an invariant: all short ones with Apalache, as many steps
  as the table says, then 10,000 random ones of 10 steps. For every broken variant
  of a model (`module transaction_mut_…`) it has to find one. This takes about 5
  minutes. Apalache does not finish one step more within 8.
- `scripts/gen-traces.sh` writes what happens in the scenarios and in four random
  runs of 20 steps to `specs/traces/`, one state per line. The seeds are fixed,
  so a second run changes nothing. `bindings.qnt` has no traces, because the
  property test in `src/domain/bindings.rs` compares the code with the same model.

## Replaying the traces

`cargo test --test mbt` replays every trace on the runtime with the in-memory
stores, and compares the two after each step. This needs neither Quint nor a
network.

- `transaction.qnt`: the documents, what `get` returned, whether the backend still
  has a transaction, how many commits it has applied, and how a block ended.
  `Refused` is replayed once for each thing that it stands for. With `--features
  emulator` and `FIRESTORE_EMULATOR_HOST`, the traces also run on the Firestore
  emulator, except those in which a write has to wait for the locks of a
  transaction.
- `budget.qnt`: how many bytes are counted, and whether the step was refused. A
  size of 1 is 1,000 bytes. In the end the replay deletes whatever it can, which
  shows whether the stores have what the model has.

When a replay fails, the message has the trace, the step and the action. Either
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

## `budget.qnt`

| Action | In the code |
|---|---|
| `store`, `remove` | a write outside of a block: `apply_writes_in_place` in Firestore, `upload` and `delete` in Storage, `sign_up` in Auth, each through `MemoryShare::resize` |
| `enter` | the start of a `batch` or `transaction` |
| `stage` | `StagedWrites::push` |
| `rescue` | `StagedWrites::truncate` |
| `commit` | `StagedWrites::into_writes`, then `apply_writes_in_place` |
| `abort` | a block that an error ends; `StagedWrites` is dropped |
| `setLimit` | `Runtime::set_limits` between two scripts |

| State | In the code |
|---|---|
| `ledger`, `limit` | `used` and `max` of `SharedByteBudget` |
| `held`, `kinds` | what each record counts, and what it is. Each of the three stores has a `MemoryShare` for its records |
| `staged` | `StagedWrites`: `carried` is what a write counts until the block ends, `stored` what its document counts then |
| `inBlock` | `Staging` |
| `lastAction`, `ok` | the last step, and whether it succeeded |
| `before`, `growth` | only for the invariants: `held` before the last step, and by how much that step wanted to raise the ledger |

| Invariant | Broken by |
|---|---|
| `I_ledger`: the ledger is the sum of what the stores hold and what is staged | `excludes_references`, `excludes_metadata`, `excludes_users`, `excludes_staged`, `abort_keeps_bytes`, `rescue_keeps_bytes` |
| `I_within_limit`: whatever raises the ledger leaves it within the limit | `compare_just_new_item` |
| `I_refusal_changes_nothing`: after a refusal, the stores have what they had before | `refused_commit_keeps_fitted` |
| `I_only_growth_is_refused`: a delete or a smaller value fits even above a lowered limit | `shrink_also_refused` |
| `I_no_underflow`: nothing is released twice. `SharedByteBudget` would not notice, because it stops at 0 | `release_staged_twice` |

What the model leaves out:

- There are two names, four sizes and two limits. A size stands for all that a
  record counts, with what `record_bytes` adds to its content.
- A block writes only documents, and deletes none.
- How a value gets its size: that is a function, and the property tests in
  `src/domain/accounting.rs` compare it with a simpler one.
- Steps, loop iterations and query results: their counters only grow while a
  script runs, so nothing can be released twice or be forgotten.

## `bindings.qnt`

| Action | In the code |
|---|---|
| `enter` | `Bindings::enter_block`, `Bindings::enter_function` |
| `leave` | `Bindings::leave` |
| `bind` | `Bindings::bind` for an assignment, a parameter, or the error of a `rescue` |
| `setLimits` | `Runtime::set_limits` between two scripts |

| State | In the code |
|---|---|
| `scopes` | the scopes of `Bindings`, the global one first |
| `live` | `Bindings::live`, a `ValueCost` |
| `limits` | `max_live_binding_nodes` and `max_live_binding_bytes` |
| `lastAction`, `ok` | the last step, and whether it succeeded |
| `globalBefore`, `growth` | only for the invariants: the global scope before the last step, and what that step wanted to add |

| Invariant | Broken by |
|---|---|
| `I_live`: what is counted is the sum of all variables | `excludes_references`, `leave_releases_one_scope`, `rebind_keeps_previous`, `refused_nodes_keep_bytes` |
| `I_within_limits`: whatever counts more leaves the total within the limits | `compare_just_new_value` |
| `I_refusal_changes_nothing`: after a refusal, the global variables are the same as before | `refused_value_stays_bound` |
| `I_only_growth_is_refused`: a smaller value fits even above lowered limits | `shrink_also_refused` |

What the model leaves out:

- There are two names, three scopes, and three sizes for nodes and for bytes.
- Which variables a function sees.
- How a value gets its size, as in `budget.qnt`.
