# flare

A Rust implementation of an **mruby-inspired scripting language runtime** for working with Firestore and Cloud Storage.

```ruby
set("users/1", {name: "alice", age: 20})
rows = col("users").where("age", ">=", 20).limit(10).get()
puts "found #{rows}"

payload = bytes([0, 255, 128])
storage_upload("avatars/alice.bin", payload, content_type: "application/octet-stream")
content = storage_download("avatars/alice.bin")
```

The runtime also provides Auth and Storage APIs for local Firebase emulators. Scripts can use the original global functions or the `Firestore`, `Auth`, and `Storage` module namespaces.

The complete language and API contract—including integer-only numbers, immutable variables, and atomic `batch` / `transaction` operations—is documented in the **[Language Specification / API Reference](docs/spec.md)**, the repository's sole authoritative specification.

## Documentation

- [Language Specification / API Reference](docs/spec.md): language, Firestore and Storage APIs, batch/transaction semantics, and Auth API
- [examples/scripts/](examples/scripts/): runnable example scripts
- [Firebase rules separation and deployment safeguards](docs/firebase-security.md)
- [Release checklist](docs/release-checklist.md)

## Reproducible builds

Rust is pinned to **1.98.1** in [`rust-toolchain.toml`](rust-toolchain.toml).
Unless you are updating dependencies, pass `--locked` to Cargo commands that resolve dependencies. CI and CD use the same toolchain and `Cargo.lock`, and pin the runner image to `ubuntu-24.04`.

Firestore emulator CI uses Node **24.11.0**, Temurin Java **21.0.8**, and Firebase CLI **15.31.0**. The job logs each version. To use the same Firebase CLI locally, install it explicitly and check it with `firebase --version`:

```bash
npm install --global firebase-tools@15.31.0
firebase --version  # should print 15.31.0
```

GitHub Actions are pinned to full commit SHAs. [Dependabot](https://github.com/hirokazumiyaji/flare/blob/main/.github/dependabot.yml) proposes Rust dependency updates and Action updates in separate pull requests.

The Firestore client in `src/firestore/emulator/proto` is generated from the definitions in [googleapis](https://github.com/googleapis/googleapis). To update it, change the commit in `scripts/gen-firestore-proto.sh` and run the script.

## Install

The crates.io name `flare` is already taken by an unrelated astronomy library, so this crate is not published there. Install one of these ways instead.

Download a prebuilt release archive from the [GitHub Releases](https://github.com/hirokazumiyaji/flare/releases) page (`flare-<version>-linux-x86_64.tar.gz` or `flare-<version>-aarch64-apple-darwin.tar.gz`), verify the `.sha256` sidecar and `SHA256SUMS` manifest, and put `fl` on your `PATH`:

```bash
sha256sum -c flare-0.1.0-linux-x86_64.tar.gz.sha256
tar -xzf flare-0.1.0-linux-x86_64.tar.gz
install -m 0755 flare-0.1.0-linux-x86_64/fl ~/.local/bin/fl
```

You can also build from source with `cargo install`. Add `--features emulator` for the Firestore and Auth emulators. The Storage emulator client uses the standard library and is available in every build.

```bash
cargo install --git https://github.com/hirokazumiyaji/flare --locked --features emulator
```

## Usage

```bash
# The default build uses in-memory Firestore and Auth.
cargo run --locked --bin fl -- path/to/script.fl
```

Pass strings explicitly with repeated `--arg <text>` flags; `IO.args()` returns them in order and defaults to `[]`. Values remain strings, including empty text and leading hyphens.

```bash
fl --arg users --arg '日本語' -e 'puts(IO.args())'
```

The [sales report](examples/scripts/13_sales_report.fl) reads a CSV with `team`, `amount`, and `status` columns. It totals integer amounts for paid orders and writes one row per team in key order. Run it without arguments to try the built-in sample.

```bash
fl --quiet examples/scripts/13_sales_report.fl
```

```csv
team,total
東,2000
西,700
```

Pass a file as the first argument to use your own data. `--quiet` keeps the CLI's result line out of the CSV.

```bash
fl --quiet --arg orders.csv examples/scripts/13_sales_report.fl > totals.csv
```

See the [Ruby porting notes](docs/spec.md#porting-ruby-scripts) for common expressions and their results in Flare. When [upgrading Flare](docs/spec.md#upgrading-flare), check scripts that rescue calls to previously missing methods.

Check syntax without executing expressions or initializing backends. Successful checks are silent and exit 0. Syntax errors include line and column positions on stderr and exit 1. Parser limits still apply. `--check` rejects the REPL and does not check variable resolution or runtime errors.

```bash
fl --check path/to/script.fl
fl --check -e 'x = 1' -e 'puts(x)'
echo 'puts("hello")' | fl --check -
```

Use `fl --stats script.fl` to see execution counters and elapsed microseconds on stderr, including when a script exceeds a budget. Pair it with `--quiet` to keep only the script's own output on stdout.

Enable the Firestore emulator backend explicitly with the `emulator` feature. `FIRESTORE_EMULATOR_HOST` is required; the default project ID is `flare-test`. The in-memory backend obtains the request time for `server_timestamp()` at most once per commit. Rust callers can inject a deterministic clock with `InMemoryFirestore::with_clock(...)`:

```bash
export FIRESTORE_EMULATOR_HOST=127.0.0.1:8080
export FIRESTORE_PROJECT_ID=flare-test
cargo run --locked --features emulator --bin fl -- --backend emulator path/to/script.fl
```

Start the emulator with the Firebase CLI. Use the explicitly local-only `firebase.emulators.json` config, which allows all rules, and the `demo-flare` project ID:

```bash
firebase emulators:start --config firebase.emulators.json --only firestore --project demo-flare
```

To run the library and CLI integration tests twice against the same emulator, use the following. Fixtures from the first pass remain in place during the second pass, which helps detect interference between tests:

```bash
firebase emulators:exec --config firebase.emulators.json --only firestore --project demo-flare \
  'set -eu
    env | grep -q "^FIRESTORE_EMULATOR_HOST="
    for run in 1 2; do
      FIRESTORE_PROJECT_ID=demo-flare cargo test --features emulator --test firestore_emulator --test cli --test mbt --locked -- --nocapture
    done'
```

`firebase.json` is for deployment and denies Firestore and Storage reads and writes. Do not run `firebase deploy --config firebase.emulators.json`. See [Firebase rules separation and deployment safeguards](docs/firebase-security.md) for details.

When run without the feature, `fl --backend emulator` exits and explains how to enable the `emulator` feature. Consumers that only need in-memory support can use the same API with `cargo build --no-default-features`, which also builds the library without the `cli` feature (and therefore without the `fl` binary or `repl` module).

You can also start the emulator in another terminal (for example, with `firebase emulators:start --config firebase.emulators.json --only firestore --project demo-flare`) and run a one-shot test using the repository's `firebase.emulators.json`:

```bash
firebase emulators:exec --config firebase.emulators.json --only firestore --project demo-flare \
  'FIRESTORE_PROJECT_ID=demo-flare cargo test --features emulator --test firestore_emulator --locked -- --nocapture'
```

Production Firestore and authenticated production Cloud Storage are not supported. See [Backends](docs/spec.md#12-backends) and [Cloud Storage API](docs/spec.md#16-cloud-storage-api) in the specification.

## Cloud Storage

The Storage API provides `Storage.upload`, `Storage.download`, `Storage.metadata`, `Storage.exists`, and `Storage.delete`, each with a global alias. `Storage.exists("avatars/alice.bin")` checks metadata without downloading the object. It returns `false` only for a missing object and propagates other errors. `bytes([0, 255])` is a byte sequence, not a UTF-8 string, and downloads are not converted to text. Unlike Firestore document paths, Storage object paths do not require an even or odd number of segments.

`firebase.emulators.json` configures the local Storage emulator on port 9199 with the allow-all `storage.emulator.rules`. To test Storage by itself:

```bash
export FIREBASE_PROJECT_ID=demo-flare
firebase emulators:exec --config firebase.emulators.json --only storage --project demo-flare \
  'cargo test --features emulator --test storage_emulator --locked -- --nocapture'
```

To use Firestore and Storage together, pass `--only firestore,storage`. `fl --storage-backend emulator` requires `FIREBASE_STORAGE_EMULATOR_HOST`. With the default `auto` setting, `fl` uses the Storage emulator when `FIREBASE_STORAGE_EMULATOR_HOST` is set to a valid host and otherwise uses in-memory storage; a host that is set but invalid, or an emulator that cannot be reached, prints a `warning: storage emulator ...; using in-memory` line to stderr before falling back to in-memory. The CLI resolves one shared project from `FIREBASE_PROJECT_ID`, `GCLOUD_PROJECT`, and `FIRESTORE_PROJECT_ID`; multiple values must match, and the default is `flare-test`. `FIREBASE_STORAGE_BUCKET` overrides the emulator's default bucket. For local rules tests, you may also set `FIREBASE_STORAGE_AUTH_TOKEN` explicitly. Automatic production token acquisition is outside the MVP scope.

To connect to the Auth emulator, set `FIREBASE_AUTH_EMULATOR_HOST`:

```bash
export FIREBASE_AUTH_EMULATOR_HOST=127.0.0.1:9099
export FIREBASE_PROJECT_ID=flare-test
cargo run --locked --features emulator --bin fl -- --auth-backend emulator path/to/script.fl
```

`--backend` and `--auth-backend` are independent. Setting both to `emulator` connects to both emulators. **Tokens are never shown in `inspect`, `puts`, or `fl` output** (`AuthSession(user={...}, id_token=<redacted>, refresh_token=<redacted>, expires_at=...)`).

Start the emulator with the Firebase CLI in another terminal (for example, with `firebase emulators:start --config firebase.emulators.json --project demo-flare`). To run the tests once using the repository's `firebase.emulators.json`:

```bash
firebase emulators:exec --config firebase.emulators.json --only firestore --project demo-flare \
  'FIRESTORE_PROJECT_ID=demo-flare cargo test --features emulator --test firestore_emulator --locked -- --nocapture'

firebase emulators:exec --config firebase.emulators.json --only auth --project demo-flare \
  'FIREBASE_PROJECT_ID=demo-flare cargo test --features emulator --test auth_emulator --locked -- --nocapture'
```

Connections to production Firestore and production Firebase Authentication are not supported. See [Backends](docs/spec.md#12-backends) in the specification.

## Trust boundaries and execution budgets

`fl` accepts arbitrary files as scripts. To prevent infinite recursion, infinite loops, deep nesting, and huge query results from exhausting the stack or running indefinitely, the runtime has **finite execution budgets by default**. Exceeding a budget returns a regular error such as `error: <line>:<col>: ...`; it does not panic or get killed by the OS.

The defaults apply both to library embedding and the `fl` CLI.

| Budget | Default | Applies to |
|--------|---------|------------|
| Call depth | 32 | Nested calls (user functions and built-ins) |
| Evaluation nesting depth | 160 | Nested expression evaluator frames (call arguments, literals, control-flow bodies, operator chains); protects the native stack inside one call |
| Native stack reserve | 512 KiB | Minimum free native stack before another evaluator frame; checked directly where the OS reports stack bounds, and the evaluation-nesting budget is the fallback elsewhere |
| Steps | 1,000,000 | Number of evaluated statements |
| Loop iterations | 100,000 | `while`, `each`, and `map` iterations, shared across the whole run |
| Wall-clock time | 5,000 ms | Time spent lexing, parsing, and evaluating |
| Parser depth | 32 | Nesting of parentheses, literals, method/index chains, binary operators, `else if` chains, and similar constructs |
| Interpolation depth | 32 | Nested `"#{...}"` expressions |
| Value nesting depth | 64 | Nesting of runtime `Value`s (root depth is 0; the limit is inclusive) |
| Value nodes | 100,000 | Total runtime `Value` nodes (the root counts as one node, and queries count their `where` operands and `order_by` entries); charged incrementally for array/map literals, `array`/argument tuples, `map`/`map_with_index` results, `sort_by` temporary keys, and checked before `bytes.to_array()` allocates |
| String size | 10 MiB | Maximum byte size of one `Str`, `Map` key, reference path, or auth user field; also bounds `inspect` output and each `=>` result line (`--quiet` skips final-result formatting) |
| Bytes size | 50 MiB | Maximum byte size of one `Bytes` value |
| Value bytes | 64 MiB | Total bytes of every string and byte sequence in one value tree: `Str` / `Bytes` content, `Map` keys, reference paths, query field names, and auth session fields (`value byte limit exceeded`) |
| Live binding bytes | 256 MiB | Aggregate bytes, counted like value bytes, across every live variable binding; charged when a name is bound and released when its scope ends (`live binding byte limit exceeded`) |
| Live binding nodes | 1,000,000 | Aggregate `Value` nodes across every live variable and parameter binding (the root counts as one, like `max_value_nodes`); charged and released like live binding bytes (`live binding node limit exceeded`) |
| File I/O | 10 MiB | Maximum byte size of one `File.read` / `File.write` payload |
| Query results | 10,000 | Matching candidates scanned by one query (`limit` / `offset` apply afterward) |
| In-memory backend bytes | 256 MiB | Estimated memory of the in-memory Firestore documents, Storage objects, and Auth users together, plus the staged writes of an open `batch` / `transaction`: content, plus 64 bytes per value, name, or string, 128 bytes per array or Map, and 512 bytes per document, Map, object, or user. Rejected writes report `in-memory backend byte limit exceeded (max N)` and roll back. For emulator backends only staged writes count. |
| Source length | 1 MiB | Number of UTF-8 bytes |
| Tokens | 100,000 | Number of tokens, including those inside interpolation |
| Backend timeout | 5,000 ms | Per backend operation (`RuntimeLimits::backend_timeout`); Auth covers its HTTP request, Firestore covers emulator RPCs, Storage applies socket timeouts but reports full-operation support as unavailable because synchronous DNS is not bounded. The `fl` CLI defaults to 30,000 ms **for the Firestore emulator only**; `--emulator-timeout-ms` / `FIRESTORE_EMULATOR_TIMEOUT_MS` change it. Auth and Storage keep 5,000 ms on the CLI too. |

Set budgets through the embedding API:

```rust
use flare::{InMemoryFirestore, Runtime, RuntimeLimits};
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let limits = RuntimeLimits::default()
        .with_max_call_depth(32)
        .with_max_eval_depth(160)
        .with_max_wall_clock(Duration::from_millis(500));

    let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let users = rt.run(r#"col("users").limit(10).get()"#)?;
    println!("{users}");

    // Usage metrics can be inspected in tests.
    let usage = rt.usage();
    println!("steps={} loops={}", usage.steps, usage.loop_iterations);
    Ok(())
}
```

`Runtime::new_unlimited` / `RuntimeLimits::unlimited()` and the CLI's `fl --unlimited` flag are **explicit opt-ins for trusted scripts**. Do not use them for user input or uploaded files. `fl --unlimited` composes order-independently with explicit `--max-*` flags: a `--max-*` value always wins over the `--unlimited` default regardless of flag order (`fl --unlimited --max-steps 1000` and `fl --max-steps 1000 --unlimited` both keep `max_steps = 1000`).

> **File I/O is on by default.** `run_script` and `Services::in_memory()` keep Firestore, Auth, and Storage in memory but give scripts real file I/O through `StdIo`: `File.read` and `File.write` reach any host path the process can, up to `max_file_io_bytes` per call. Run untrusted scripts with `Services::sandboxed()`, which refuses file I/O with a `CapabilityError`. `JSON`, `YAML`, and `CSV` never touch the filesystem and work either way.
>
> ```rust
> use flare::{run_script_with_services, Services};
>
> let err = run_script_with_services(r#"File.write("/tmp/x", "y")"#, Services::sandboxed())
>     .unwrap_err();
> assert!(err.to_string().contains("service unavailable: IO"));
> ```

> **Stack safety:** Three layers protect Rust's native stack. Call depth bounds plain recursion: a shallow user-function call uses about 12 KiB of stack in a debug build, so 32 nested calls use roughly 0.4 MiB. Expression nesting bounds the stack consumed *inside* one call body. In addition, on hosts where the `stacker` crate can query the OS stack limit, every expression, call, and block entry checks the actual remaining native stack and stops with a positioned `native stack limit exceeded` error when less than 512 KiB is left; this covers block-invoking builtins, method dispatch, and contract validation, which consume native frames that a frame count cannot see. Where `stacker` cannot report the limit, the evaluation-nesting budget is the fallback. On a 2 MiB stack (such as a test or Tokio worker thread), the default depth budgets stop every construct measured in a debug build below 1 MiB, so the native-stack check is the backstop for raised limits. Raise `with_max_call_depth` / `with_max_eval_depth` only on hosts with more than 2 MiB of stack, and keep `max_eval_depth` above `max_parser_depth`. `RuntimeLimits::unlimited()` / `fl --unlimited` disable the native-stack guard together with the recursion budgets, as documented for trusted scripts; deep evaluation can then overflow the stack and abort the process. The parser's depth-entry helper runs the same red-zone check, so raising `--max-parser-depth` on a small (2 MiB) thread stack reports `native stack limit exceeded` instead of aborting. `--max-value-depth` governs `Value` nesting, but `Value`'s derived `Clone` / `PartialEq` / `Drop` still recurse: with a 2 MiB stack, raising it beyond roughly 3000 can abort before the budget fires — leave the default on untrusted scripts.

Synchronous custom backends cannot be forcibly interrupted. Firestore and Auth emulator clients enforce operation timeouts; Storage bounds socket I/O but reports full-operation timeout support as false because synchronous DNS lookup is outside its deadline. `Runtime::service_backend_timeout_supported(ServiceId)` reports support for each selected backend. Firestore and Auth clients own a Tokio runtime, so construct and call them outside an active Tokio runtime; async hosts can move that work to a blocking task.

The CLI lets you override the budgets listed by `fl --help`; emulator builds additionally expose `--emulator-timeout-ms` for backend RPC timeouts:

```bash
fl --max-call-depth 32 --max-eval-depth 160 --max-steps 100000 script.fl
fl --max-query-results 100 -e 'col("users").get()'
fl --max-value-bytes 1000000 -e 'array("a", "b")'
fl --max-source-bytes 1048576 --max-tokens 100000 script.fl
```

## Tests

```bash
cargo test --locked --all-targets            # unit and integration tests
cargo test --locked --test budgets           # execution budget tests (issue #82)
cargo test --locked --test example_scripts   # run all example scripts
cargo test --locked --test cli               # CLI smoke tests
cargo test --locked --test release           # release tag/package validation
cargo test --locked --test auth              # in-memory Auth contract tests
cargo test --locked --test firebase_config   # Firebase deployment guard

# Minimal library build without the CLI, REPL, or Firestore and Auth emulator clients
cargo check --locked --no-default-features --all-targets
cargo test --locked --no-default-features --all-targets

# Build with the emulator clients enabled
cargo check --locked --features emulator --all-targets
cargo test --locked --features emulator --all-targets
```

The emulator integration tests (`firestore_emulator`, `storage_emulator`, `auth_emulator`, and one test of `mbt`) return early and skip when their corresponding emulator host variable is not set. To run them, enable the `emulator` feature and use `firebase emulators:exec` as above, or set the environment variables after starting the emulators:

```bash
cargo test --locked --features emulator --test firestore_emulator -- --nocapture
cargo test --locked --features emulator --test mbt -- --nocapture
cargo test --locked --features emulator --test storage_emulator -- --nocapture   # skipped if FIREBASE_STORAGE_EMULATOR_HOST is unset
cargo test --locked --features emulator --test auth_emulator -- --nocapture      # skipped if FIREBASE_AUTH_EMULATOR_HOST is unset
```

When connected to a persistent emulator, rerunning a command or splitting integration test binaries does not cause contention. Each test writes to its own `_flare_tests/<test-name>_<unique-run>/docs` hierarchy. If an environment variable is set but the connection fails, the test fails instead of skipping.

`Firestore`, `InMemoryFirestore`, `StorageEmulator`, and `run_script` are available without features. `FirestoreEmulator`, `AuthEmulator`, and `fl --backend emulator` are available with the `emulator` feature. Consumers that use those emulator backends as a library must specify `features = ["emulator"]` in their dependency declaration.

## CI / CD (GitHub Actions)

- **Required status checks for `main`:** `Dependency check (cargo-deny)`, `Documentation`, `Test (ubuntu-24.04)`, `Test (macos-26)`, `feature-builds (no-default-features, --no-default-features)`, `feature-builds (emulator, --features emulator)`, and `integration-emulator`. A PR cannot be merged until every one of these checks is green.
- **`test` job:** runs `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --all-targets --locked`, and `cargo build --release --bin fl --locked` with the pinned Rust toolchain and `Cargo.lock`; logs tool versions.
- **Feature checks.** The Linux test job runs `python3 scripts/check-features.py` to check the dependencies of the default, minimal, and emulator builds. The `feature-builds` job tests and lints the minimal and emulator builds.
- **`integration-emulator` job:** starts the Firestore, Storage, and Auth emulators with Firebase CLI 15.31.0, logs tool versions, and runs each integration suite. It runs the Firestore emulator suite twice against the same emulator to detect test interference.
- CI uses a reusable workflow. CD for a `v*` tag runs the same jobs, including integration tests. The release job depends on this gate and the tag version check, so a tag cannot be published if branch CI was skipped.
- **CD:** builds and releases the Linux (`linux-x86_64`) and macOS (`aarch64-apple-darwin`) `fl` binaries with `--features emulator` only when the tag without its `v` prefix (for example, `v0.1.0` → `0.1.0`) matches the `flare` package version from `cargo metadata --no-deps`.
- Release assets are `flare-<version>-linux-x86_64.tar.gz` and `flare-<version>-aarch64-apple-darwin.tar.gz` archives with SHA-256 `.sha256` sidecars, not raw binaries. Each archive contains the executable `fl`, `README.md`, `LICENSE`, `rust-toolchain.toml`, `docs/spec.md`, `docs/firebase-security.md`, `docs/release-checklist.md`, `examples/scripts/`, and a per-file `SHA256SUMS` manifest.

After downloading, place the archive and its sidecar in the same directory and verify them as follows:

```bash
sha256sum -c flare-0.1.0-linux-x86_64.tar.gz.sha256
tar -xzf flare-0.1.0-linux-x86_64.tar.gz
(cd flare-0.1.0-linux-x86_64 && sha256sum -c SHA256SUMS)
```

- Each release also includes `tool-versions.txt`, which records the Rust/Cargo versions, `Cargo.lock` SHA-256, runner image, and Firebase CLI version used by CI.
- The `integration-emulator` job also verifies that the deployment `firebase.json` denies writes.

## License

[MIT](LICENSE)
