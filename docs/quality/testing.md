# Which test for what

| Kind | Finds | Where |
|---|---|---|
| Example | a case that does not do what the specification says | `tests/*.rs`, `mod tests` |
| Property | any input that does not do what the specification says | `tests/property.rs`, `src/domain/`, `src/value/` |
| Trace of a model | an order of events after which flare is not in the state of [a model](../../specs/README.md) | `specs/`, `tests/mbt/` |
| Emulator | a difference between the in-memory backends and the Firebase emulators | `tests/*_emulator.rs`, `tests/cli.rs` |
| Fuzzing | an input that crashes the interpreter or gets around a limit | `fuzz/`, `.github/workflows/fuzz.yml` |
| Mutation | a change in the code that no test notices | `.cargo/mutants.toml`, [the baseline](mutation-baseline.md) |

A property knows the right result, so its input is generated and small. A fuzz
target only knows that nothing may crash, so it takes any bytes and runs for
hours. A rule of the language belongs in a property, a hostile input in a fuzz
target.

## Models

Most properties compare the crate with a model of [the specification](../spec.md):

| Model | Says |
|---|---|
| `tests/common/query_model.rs` | which documents a query returns, in which order, and when it exceeds the limit. The same cases run against the emulator. |
| `tests/common/script_model.rs` | the result of a script with variables, functions, blocks, `rescue`, `batch` and `transaction`, and how many steps and loop iterations it uses |
| `tests/common/value_model.rs` | the result of the methods of arrays, Maps, strings and bytes, and how much it counts towards the limits |
| `src/firestore/memory/properties.rs` | which documents a commit leaves behind: all of its writes or none of them |

- Write a model from the specification and not from the code. It shares no code
  with the crate, or both would make the same mistake.
- Count steps, nodes and bytes. A property that measures time fails on a busy
  machine.
- Before you trust a new property, break the code in the way that it should
  notice and run it. If it fixes a known bug, run it on the code before the fix.

## When a property fails

proptest prints the smallest input that it can find and adds its seed to
`tests/property.proptest-regressions`, or to a file in `proptest-regressions/`
if the property is in `src/`. Commit that file with the fix, so that the case
runs first from then on. The seed means another input once the generator
changes: a case that must stay needs an example.

A property runs 256 random cases by default. For more:

```sh
PROPTEST_CASES=100000 cargo test --test property scripts_agree
```
