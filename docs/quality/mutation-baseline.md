# Mutation testing baseline

`cargo mutants` changes the code in one place, such as `<` to `<=`, and runs the
tests. If they still pass, the mutant has survived: no test checks what the code
does there, or the change makes no difference.

## How to run it

```sh
cargo install --locked cargo-mutants@27.1.0
PROPTEST_RNG_SEED=42 cargo mutants --jobs 4
```

[`.cargo/mutants.toml`](../../.cargo/mutants.toml) says which files it changes,
why the others are left out, and when a test takes too long. The seed gives the
properties the same input every time.

This took 32 minutes on 12 cores, so it is not a part of `cargo test` or of the
CI. There are two ways to run less of it:

```sh
# Only the lines that a pull request changes.
git diff origin/main > /tmp/change.diff
cargo mutants --in-diff /tmp/change.diff

# Only the mutants with a matching name: a file, a type or a function.
cargo mutants -F src/value/shared.rs
```

`-f` adds a file to those of the configuration. For a file that the
configuration leaves out, use `--no-config -f src/lexer.rs`.

## Results

With Rust 1.98.1, before the work on
[#588](https://github.com/hirokazumiyaji/flare/issues/588) and after it, in
December 2026:

| Files | caught | missed | timeout | unviable |
|---|---|---|---|---|
| `src/domain/` | 283 → 284 | 0 | 2 | 46 |
| `src/value.rs`, `src/value/` | 111 → 112 | 7 → 0 | 1 | 33 |
| `src/limits.rs` | 44 → 58 | 22 → 1 | 0 | 9 → 8 |
| `src/firestore/` | 29 → 32 | 1 → 0 | 0 | 4 → 3 |
| `src/runtime/contract.rs` | 31 → 33 | 2 → 0 | 0 | 5 |
| `src/runtime/evaluator.rs` | 67 → 66 | 24 → 1 | 1 | 44 → 42 |
| `src/runtime/builtins/firestore.rs` | 2 | 0 | 0 | 9 |
| `src/runtime/methods/` | 125 → 127 | 8 → 0 | 1 → 0 | 22 |
| all | 692 → 714 | 64 → 2 | 5 → 4 | 172 → 168 |

- **caught**: a test failed.
- **missed**: no test failed.
- **timeout**: the tests did not end in three times the usual time, or in 30
  seconds if that is longer. This counts as caught.
- **unviable**: the changed code does not compile. This says nothing about the
  tests.

Of the mutants that compile, the tests caught 92% before (697 of 761) and 99.7%
after (718 of 720).

## What had survived

36 of the 64 mutants were in code that is gone now: another place did the same,
or nothing used it. The code of the other 28 is still there. It needed a new
test, or one more case in a test:

| Files | The code is gone | A test was missing | Caught now by, for example |
|---|---|---|---|
| `src/limits.rs` | 12: second names of limits, methods that returned a public field | 10: the default limits, setters | `docs_list_the_default_budgets`, `a_run_applies_the_limits_of_the_lexer`, `firestore_timeout_override_applies_only_to_firestore` |
| `src/value.rs`, `src/value/` | 1: a second check of the nesting | 6: the order of types, `Text`, how a value is printed | `array_extended_methods_issue_182`, `a_host_can_use_it_like_a_string`, `bytes_constructor_comparison_and_interpolation_contract` |
| `src/firestore/` | 0 | 1: the default for timeouts | `the_in_memory_services_do_not_support_a_timeout` |
| `src/runtime/contract.rs` | 0 | 2: the parameters of a program that a host has built | `the_parameters_of_an_external_ast_are_checked` |
| `src/runtime/evaluator.rs` | 22: five rules for when to look at the clock, second checks of strings, fields, blocks and passwords | 2: the clock before the first statement, the native stack with only one of the depth limits | `wall_clock_limit_is_checked_before_parsing_or_evaluation`, `block_builtin_recursion_hits_the_native_stack_budget_on_a_small_stack` |
| `src/runtime/methods/` | 1: another rule for the clock, in `sort` | 7: the names in errors about methods | `unknown_method_is_reported_before_block_or_kwarg_error`, `a_module_function_without_parentheses_is_called_without_arguments` |

## What still survives

No test is missing for these two:

- `<` to `<=` in `WallClock::check` makes a difference only if the time that has
  passed is the limit to the nanosecond.
- `Evaluator::eval_expr` does not check the value of a variable, because it was
  checked before it was bound. A second check would find nothing, but a script
  that only reads variables would take 25% longer.

Four mutants run out of time. Three of them contain a loop that does not end any
more: `Measure::of_new`, `Shared::measure` and
`Evaluator::consume_loop_iteration`. The fourth, `Measure::known`, makes tests
fail at once, but two properties look for the smallest failing input for longer
than the time allows.

## What to test next

The files that the configuration leaves out were measured once, without the
clients of the emulators. This took another 42 minutes. Of 948 mutants that
compile, 76 survived. For 34 of them, there is a new test now or the code is
gone. One had hidden a bug: `fl ... | head -1` ended with an error. These 42 are
left:

| Mutants | Where | Why they survive |
|---|---|---|
| 20 | `src/*/unavailable.rs` | The runtime does not call a service that is not available, and the call would fail too. |
| 10 | several files | The change makes no difference that anybody could see, for example how a buffer grows. |
| 5 | `Display` of `ErrorKind` and `StorageErrorKind`, `Runtime::project_config`, `Runtime::backend_timeout_supported`, `run_interactive` | Only a host uses them. |
| 4 | `src/auth/mod.rs`, `src/main.rs` | They need the Auth emulator. With one, `tests/auth_emulator.rs` catches three of them. |
| 3 | `src/io/fs.rs`, `src/repl.rs` | The code is for systems other than Unix. |

The five that only a host uses come next. The clients of the emulators have not
been measured, because their tests need a server.
