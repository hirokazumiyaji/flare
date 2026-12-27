use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::num::ParseIntError;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(feature = "emulator")]
use flare::AuthEmulatorOptions;
#[cfg(feature = "emulator")]
use flare::{
    parse_timeout_ms as parse_library_timeout_ms, AuthEmulator, EmulatorConfig, FirestoreEmulator,
};
use flare::{
    validate_emulator_host, Auth, Firestore, InMemoryAuth, InMemoryFirestore, InMemoryStorage,
    ProjectConfig, RuntimeLimits, Services, Storage, StorageEmulator,
};

#[cfg(not(feature = "emulator"))]
const EMULATOR_FEATURE_ERROR: &str =
    "emulator backend requires the `emulator` Cargo feature; rebuild with --features emulator";

fn main() {
    let Err(error) = run() else {
        return;
    };
    if !flare::error::is_output_closed(&*error) {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut backend = "in-memory".to_string();
    let mut storage_backend = "auto".to_string();
    let mut auth_backend = "in-memory".to_string();
    #[cfg(feature = "emulator")]
    let mut emulator_timeout: Option<(String, Duration)> = None;
    let mut paths: Vec<PathBuf> = vec![];
    let mut inline: Vec<String> = vec![];
    let mut script_args = vec![];
    let mut use_stdin = false;
    let mut repl = false;
    let mut check = false;
    let mut stats = false;
    let mut quiet = false;
    let mut no_history = false;
    let mut history_file: Option<PathBuf> = None;
    // `--unlimited` may follow an explicit `--max-*`, which has to win.
    let mut unlimited = false;
    let mut default_limits = RuntimeLimits::default();
    let mut no_limits = RuntimeLimits::unlimited();

    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let mut value = |what: &str| {
            let option = arg.display();
            let value = args.next();
            let value = value.ok_or_else(|| format!("{option} requires {what}"))?;
            let value = value.into_string();
            value.map_err(|_| format!("{option} value must be valid UTF-8"))
        };
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(print_usage()?),
            Some("--version" | "-V") => return Ok(print_version()?),
            Some("--repl" | "-i") => repl = true,
            Some("--check") => check = true,
            Some("--stats") => stats = true,
            Some("--quiet" | "-q") => quiet = true,
            Some("--no-history") => no_history = true,
            Some("--history-file") => history_file = Some(value("a path")?.into()),
            Some("--backend") => backend = value("in-memory or emulator")?,
            Some("--storage-backend") => storage_backend = value("auto, in-memory, or emulator")?,
            Some("--auth-backend") => auth_backend = value("in-memory or emulator")?,
            #[cfg(feature = "emulator")]
            Some(option @ ("--emulator-timeout-ms" | "--timeout-ms")) => {
                let timeout = parse_timeout_ms(&value("a value in milliseconds")?)?;
                emulator_timeout = Some((option.to_string(), timeout));
            }
            Some("--unlimited") => unlimited = true,
            Some("-e") => inline.push(value("a script argument")?),
            Some("--arg") => script_args.push(value("a string argument")?),
            // Every remaining word is a script, so that a file name may start
            // with a dash. `-` still means stdin.
            Some("--") => {
                for arg in args.by_ref() {
                    add_script(arg, &mut use_stdin, &mut paths)?;
                }
            }
            Some(option) if option.starts_with('-') && option != "-" => {
                let set = limit(option).ok_or_else(|| format!("unknown option: {option}"))?;
                let number = value("a number")?;
                for limits in [&mut default_limits, &mut no_limits] {
                    set(limits, &number)
                        .map_err(|_| format!("{option} requires a non-negative integer"))?;
                }
            }
            // Also a path that is not valid UTF-8.
            _ => add_script(arg, &mut use_stdin, &mut paths)?,
        }
    }

    let source = script_source(repl, &inline, use_stdin, &paths).unwrap_or_else(|message| {
        eprintln!("error: {message}");
        print_usage_to_stderr();
        std::process::exit(1);
    });

    let limits = if unlimited { no_limits } else { default_limits };

    if stats && (check || matches!(source, ScriptSource::Repl)) {
        return Err("--stats cannot be combined with --check or REPL".into());
    }

    if check {
        let src = source
            .read(limits.max_source_bytes)?
            .ok_or("--check cannot be combined with REPL")?;
        let parser_limits = limits.parser_limits();
        let tokens = flare::lexer::lex_spanned_with_limits(&src, parser_limits)?;
        flare::parser::Parser::from_spanned_with_limits(tokens, parser_limits).parse_program()?;
        return Ok(());
    }

    let project = resolve_project_config(|key| env::var(key).ok())?;

    #[cfg(feature = "emulator")]
    let emulator_timeout = match emulator_timeout {
        Some((option, _)) if backend != "emulator" => {
            return Err(format!("{option} requires --backend emulator").into());
        }
        timeout => timeout.map(|(_, timeout)| timeout),
    };

    // Validate the backend configuration before reading the script, so a
    // misconfiguration fails immediately. Only parsing and validation happen
    // here: connecting opens a socket and can block on the OS connect timeout,
    // which would stall stdin, so it is deferred until after the script is
    // read. Without the `emulator` feature there is nothing to configure, so
    // that arm reports how to enable it instead.
    #[cfg(feature = "emulator")]
    let backend_config: Option<EmulatorConfig> = match backend.as_str() {
        "in-memory" => None,
        "emulator" => {
            let host = env::var("FIRESTORE_EMULATOR_HOST")
                .map_err(|_| "FIRESTORE_EMULATOR_HOST must be set when using --backend emulator")?;
            validate_emulator_host(&host)?;
            let mut config = EmulatorConfig::new(host, project.project_id.clone().unwrap());
            config.operation_timeout = Some(match emulator_timeout {
                Some(timeout) => timeout,
                None => timeout_from_env()?,
            });
            Some(config)
        }

        other => {
            return Err(format!("unknown backend: {other} (use in-memory or emulator)").into());
        }
    };
    #[cfg(not(feature = "emulator"))]
    let _backend_config: Option<()> = match backend.as_str() {
        "in-memory" => None,
        "emulator" => return Err(EMULATOR_FEATURE_ERROR.into()),
        other => {
            return Err(format!("unknown backend: {other} (use in-memory or emulator)").into());
        }
    };

    // `Runtime::from_services_with_limits` applies the runtime budgets after
    // `FirestoreEmulator::connect` has already been given a deadline.
    // Mirror the resolved flag > env > default value into the Firestore-only
    // timeout so the requested deadline is the one the emulator client
    // enforces: changing the shared `backend_timeout` here would also retime
    // the Auth and Storage backends, whose timeouts this flag does not govern.
    // `--unlimited` leaves the timeout `None` unless `--emulator-timeout-ms`
    // asks for one explicitly, like every other explicit limit.
    #[cfg(feature = "emulator")]
    let emulator_operation_timeout = backend_config
        .as_ref()
        .and_then(|config| config.operation_timeout);
    #[cfg(feature = "emulator")]
    let limits = match emulator_operation_timeout {
        Some(timeout) if emulator_timeout.is_some() || limits.backend_timeout.is_some() => {
            limits.with_firestore_timeout(timeout)
        }
        _ => limits,
    };

    // `auto` keeps the existing Firestore-only emulator workflow backward
    // compatible: when Firebase CLI also starts Storage, its host is picked
    // up; otherwise Storage remains in-memory. An explicit flag makes the
    // choice visible for Storage-only scripts.
    //
    // Only pure validation happens here: constructing the client checks the
    // host shape, project ID, bucket, and auth token without opening a socket.
    // The TCP probe is deferred until after the script is read, so a
    // syntactically valid but unreachable emulator cannot hold stdin open. A
    // misconfiguration still fails before any input is consumed.
    let pending_storage = match storage_backend.as_str() {
        // Auto mode is deliberately best-effort. A stale host variable (or
        // a non-UTF-8 value) must not make Firestore-only scripts fail before
        // they ever use Storage. It must not be silent either: silently
        // ignoring a typo would run the script against in-memory Storage while
        // the developer believes it is using the emulator, so any host that is
        // set but unusable warns before falling back.
        "auto" => match env::var("FIREBASE_STORAGE_EMULATOR_HOST") {
            Ok(host) => match validate_emulator_host(&host) {
                Ok(()) => match make_storage_unconnected(
                    host,
                    project.project_id.clone().unwrap(),
                    project.storage_bucket.clone(),
                ) {
                    Ok(storage) => Some(storage),
                    Err(error) => {
                        eprintln!(
                            "warning: storage emulator unavailable ({error}); using in-memory"
                        );
                        None
                    }
                },
                Err(error) => {
                    eprintln!(
                        "warning: storage emulator host is invalid ({error}); using in-memory"
                    );
                    None
                }
            },
            Err(env::VarError::NotUnicode(_)) => {
                eprintln!("warning: storage emulator host is invalid (FIREBASE_STORAGE_EMULATOR_HOST is not valid UTF-8); using in-memory");
                None
            }
            Err(env::VarError::NotPresent) => None,
        },
        "in-memory" => None,
        "emulator" => {
            let host = match env::var("FIREBASE_STORAGE_EMULATOR_HOST") {
                Ok(host) => host,
                Err(env::VarError::NotPresent) => {
                    return Err(
                        "FIREBASE_STORAGE_EMULATOR_HOST must be set when using --storage-backend emulator"
                            .into(),
                    );
                }
                Err(env::VarError::NotUnicode(_)) => {
                    return Err("FIREBASE_STORAGE_EMULATOR_HOST must be valid UTF-8".into());
                }
            };
            validate_emulator_host(&host)?;
            Some(make_storage_unconnected(
                host,
                project.project_id.clone().unwrap(),
                project.storage_bucket.clone(),
            )?)
        }
        other => {
            return Err(format!(
                "unknown storage backend: {other} (use auto, in-memory, or emulator)"
            )
            .into());
        }
    };

    // Auth backend settings are validated before reading a script file or
    // stdin, matching Firestore and Storage. AuthEmulator construction does
    // not open a socket, so resolving the backend here is safe and keeps the
    // required-host check from waiting on input.
    let selected_auth = select_auth(&auth_backend, project.project_id.as_deref().unwrap())?;

    let src = source.read(limits.max_source_bytes)?;

    // The script has been read, so the Storage emulator may now be probed.
    // `auto` keeps its best-effort fallback; an explicit backend reports the
    // connection failure. The probe is deliberately last: doing it before the
    // read could block on an unreachable host while stdin waits.
    let storage: Box<dyn Storage> = match pending_storage {
        None => Box::new(InMemoryStorage::default()),
        Some(mut storage) => match storage.probe() {
            Ok(()) => {
                storage.set_max_bytes_size(limits.max_bytes_size);
                Box::new(storage)
            }
            Err(error) if storage_backend == "auto" => {
                eprintln!("warning: storage emulator unavailable ({error}); using in-memory");
                Box::new(InMemoryStorage::default())
            }
            Err(error) => return Err(error.into()),
        },
    };
    #[cfg(feature = "emulator")]
    let mut firestore: Box<dyn Firestore> = Box::new(InMemoryFirestore::default());
    #[cfg(not(feature = "emulator"))]
    let firestore: Box<dyn Firestore> = Box::new(InMemoryFirestore::default());
    #[cfg(feature = "emulator")]
    if let Some(config) = backend_config {
        firestore = Box::new(FirestoreEmulator::connect(config)?);
    }
    let services = Services::in_memory()
        .with_firestore(firestore)
        .with_storage(storage)
        .with_auth(selected_auth)
        .with_project(project);

    let mut rt = flare::Runtime::from_services_with_limits(services, limits);
    rt.set_args(script_args);

    let Some(src) = src else {
        let mut repl_options = flare::repl::ReplOptions::resolve().with_quiet(quiet);
        if no_history {
            repl_options = repl_options.with_no_history(true);
        } else if let Some(hf) = history_file {
            repl_options = repl_options.with_history_file(Some(hf));
        }

        if std::io::stdin().is_terminal() {
            flare::repl::run_interactive_with_options(&mut rt, repl_options)?;
        } else {
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            let stderr = std::io::stderr();
            flare::repl::run_stream(&mut rt, stdin.lock(), stdout.lock(), stderr.lock(), quiet)?;
        }
        return Ok(());
    };

    let result = rt.run(&src);
    if stats {
        let usage = rt.usage();
        eprintln!(
            "stats steps={} loop_iterations={} max_call_depth={} max_eval_depth={} \
             query_results={} max_query_results={} max_value_depth={} elapsed_us={}",
            usage.steps,
            usage.loop_iterations,
            usage.max_call_depth,
            usage.max_eval_depth,
            usage.query_results,
            usage.max_query_results,
            usage.max_value_depth,
            usage.elapsed.as_micros(),
        );
    }
    let out = result?;

    if !quiet {
        let rendered = out
            .inspect_within(rt.limits().max_string_bytes)
            .map_err(|error| {
                flare::FlareError::budget(error.message).with_span(flare::Span::new(1, 1))
            })?;
        let stdout = std::io::stdout();
        writeln!(stdout.lock(), "=> {rendered}")?;
    }
    Ok(())
}

enum ScriptSource {
    Repl,
    Inline(String),
    Stdin,
    File(PathBuf),
}

impl ScriptSource {
    fn read(self, max_source_bytes: Option<usize>) -> Result<Option<String>, Box<dyn Error>> {
        Ok(match self {
            Self::Repl => None,
            Self::Inline(script) => Some(script),
            Self::Stdin => Some(read_stdin(max_source_bytes)?),
            Self::File(path) => Some(read_script_file(&path, max_source_bytes)?),
        })
    }
}

/// Decide what to run, or explain why the arguments contradict each other.
fn script_source(
    repl: bool,
    inline: &[String],
    use_stdin: bool,
    paths: &[PathBuf],
) -> Result<ScriptSource, &'static str> {
    match (repl, inline, use_stdin, paths) {
        (true, [], false, []) => Ok(ScriptSource::Repl),
        (true, ..) => Err("--repl cannot be combined with a script file, stdin, or -e"),
        (false, [], false, []) if std::io::stdin().is_terminal() => Ok(ScriptSource::Repl),
        (false, [], _, []) => Ok(ScriptSource::Stdin),
        (false, [], true, _) => Err("cannot read from both a script file and stdin"),
        (false, [], false, [path]) => Ok(ScriptSource::File(path.clone())),
        (false, [], false, _) => Err("expected exactly one script file"),
        // Several -e are joined by newlines, as in Ruby.
        (false, _, false, []) => Ok(ScriptSource::Inline(inline.join("\n"))),
        (false, ..) => Err("-e cannot be combined with a script file or stdin"),
    }
}

/// Add an operand: `-` for stdin, or the path of a script.
fn add_script(
    arg: OsString,
    use_stdin: &mut bool,
    paths: &mut Vec<PathBuf>,
) -> Result<(), &'static str> {
    if arg != "-" {
        paths.push(PathBuf::from(arg));
    } else if std::mem::replace(use_stdin, true) {
        return Err("stdin script given more than once");
    }
    Ok(())
}

type SetLimit = fn(&mut RuntimeLimits, &str) -> Result<(), ParseIntError>;

/// How to set the limit that `option` stands for.
fn limit(option: &str) -> Option<SetLimit> {
    Some(match option {
        "--max-call-depth" => |l, n| n.parse().map(|n| l.max_call_depth = Some(n)),
        "--max-eval-depth" => |l, n| n.parse().map(|n| l.max_eval_depth = Some(n)),
        "--max-steps" => |l, n| n.parse().map(|n| l.max_steps = Some(n)),
        "--max-loop-iterations" => |l, n| n.parse().map(|n| l.max_loop_iterations = Some(n)),
        "--max-wall-clock-ms" => |l, n| {
            let limit = n.parse().map(Duration::from_millis)?;
            l.max_wall_clock = Some(limit);
            Ok(())
        },
        "--max-parser-depth" => |l, n| n.parse().map(|n| l.max_parser_depth = Some(n)),
        "--max-source-bytes" => |l, n| n.parse().map(|n| l.max_source_bytes = Some(n)),
        "--max-tokens" => |l, n| n.parse().map(|n| l.max_tokens = Some(n)),
        "--max-interpolation-depth" => {
            |l, n| n.parse().map(|n| l.max_interpolation_depth = Some(n))
        }
        "--max-value-nodes" => |l, n| n.parse().map(|n| l.max_value_nodes = Some(n)),
        "--max-value-depth" => |l, n| n.parse().map(|n| l.max_value_depth = Some(n)),
        "--max-value-bytes" => |l, n| n.parse().map(|n| l.max_value_bytes = Some(n)),
        "--max-query-results" => |l, n| n.parse().map(|n| l.max_query_results = Some(n)),
        "--max-string-bytes" => |l, n| n.parse().map(|n| l.max_string_bytes = Some(n)),
        "--max-bytes-size" => |l, n| n.parse().map(|n| l.max_bytes_size = Some(n)),
        "--max-live-binding-bytes" => |l, n| n.parse().map(|n| l.max_live_binding_bytes = Some(n)),
        "--max-live-binding-nodes" => |l, n| n.parse().map(|n| l.max_live_binding_nodes = Some(n)),
        "--max-file-io-bytes" => |l, n| n.parse().map(|n| l.max_file_io_bytes = Some(n)),
        "--max-in-memory-backend-bytes" => {
            |l, n| n.parse().map(|n| l.max_in_memory_backend_bytes = Some(n))
        }
        _ => return None,
    })
}

#[cfg(feature = "emulator")]
fn parse_timeout_ms(value: &str) -> Result<Duration, Box<dyn Error>> {
    // Reuse the library parser so the CLI and EmulatorConfig::from_env
    // cannot disagree about what a valid timeout is.
    parse_library_timeout_ms(value)
}

#[cfg(feature = "emulator")]
fn timeout_from_env() -> Result<Duration, Box<dyn Error>> {
    match env::var("FIRESTORE_EMULATOR_TIMEOUT_MS") {
        Ok(value) => parse_timeout_ms(&value),
        Err(env::VarError::NotPresent) => Ok(flare::DEFAULT_OPERATION_TIMEOUT),
        Err(env::VarError::NotUnicode(_)) => {
            Err("FIRESTORE_EMULATOR_TIMEOUT_MS must be valid UTF-8".into())
        }
    }
}

#[cfg(all(test, feature = "emulator"))]
mod timeout_helper_tests {
    use super::*;

    #[test]
    fn timeout_parser_rejects_zero_and_accepts_positive_values() {
        assert_eq!(parse_timeout_ms("25").unwrap(), Duration::from_millis(25));
        assert!(parse_timeout_ms("0").is_err());
        assert!(parse_timeout_ms("-1").is_err());
        assert!(parse_timeout_ms("nope").is_err());
    }
}

/// Validate the Storage emulator settings and build a client without opening
/// the TCP connection. Callers must call [`StorageEmulator::probe`] once they
/// are ready to report a missing emulator.
fn make_storage_unconnected(
    host: String,
    project_id: String,
    bucket: Option<String>,
) -> Result<StorageEmulator, Box<dyn Error>> {
    let mut storage = StorageEmulator::new_unconnected(host, project_id)?;
    if let Some(bucket) = bucket {
        storage = storage.with_bucket(bucket)?;
    }
    if let Ok(token) = env::var("FIREBASE_STORAGE_AUTH_TOKEN") {
        storage = storage.with_auth_token(token)?;
    }
    Ok(storage)
}

/// Resolve `--auth-backend`. Unlike Storage's best-effort `auto` mode there
/// is no ambient detection: `emulator` requires `FIREBASE_AUTH_EMULATOR_HOST`
/// and fails loudly when it is missing or invalid.
fn select_auth(mode: &str, _project_id: &str) -> Result<Box<dyn Auth>, Box<dyn Error>> {
    match mode {
        "in-memory" => Ok(Box::new(InMemoryAuth::default())),
        #[cfg(not(feature = "emulator"))]
        "emulator" => Err(EMULATOR_FEATURE_ERROR.into()),
        #[cfg(feature = "emulator")]
        "emulator" => {
            let host = match env::var("FIREBASE_AUTH_EMULATOR_HOST") {
                Ok(host) => host,
                Err(env::VarError::NotPresent) => {
                    return Err(
                        "FIREBASE_AUTH_EMULATOR_HOST must be set when using --auth-backend emulator"
                            .into(),
                    );
                }
                Err(env::VarError::NotUnicode(_)) => {
                    return Err("FIREBASE_AUTH_EMULATOR_HOST must be valid UTF-8".into());
                }
            };
            validate_emulator_host(&host)?;
            Ok(Box::new(AuthEmulator::new_with_options(
                host,
                _project_id,
                AuthEmulatorOptions {
                    api_key: env::var("FIREBASE_API_KEY").unwrap_or_else(|_| "fake-api-key".into()),
                    ..AuthEmulatorOptions::default()
                },
            )?))
        }
        other => Err(format!("unknown auth backend: {other} (use in-memory or emulator)").into()),
    }
}

fn resolve_project_config(
    mut lookup: impl FnMut(&str) -> Option<String>,
) -> Result<ProjectConfig, Box<dyn Error>> {
    let mut values = Vec::new();
    for key in [
        "FIREBASE_PROJECT_ID",
        "GCLOUD_PROJECT",
        "FIRESTORE_PROJECT_ID",
    ] {
        if let Some(value) = lookup(key) {
            if value.trim().is_empty() {
                return Err(format!("{key} must not be empty").into());
            }
            values.push((key, value));
        }
    }
    if let Some((_, first)) = values.first() {
        if values.iter().any(|(_, value)| value != first) {
            return Err("Firebase project environment variables have conflicting values".into());
        }
    }
    let project_id = values
        .first()
        .map(|(_, value)| value.clone())
        .unwrap_or_else(|| "flare-test".into());
    let storage_bucket = lookup("FIREBASE_STORAGE_BUCKET");
    Ok(ProjectConfig {
        project_id: Some(project_id),
        storage_bucket,
    })
}

/// Usage text shared by `--help` (stdout) and error paths (stderr).
fn usage_text() -> String {
    use std::fmt::Write;
    let mut out = String::new();
    macro_rules! line {
        () => {
            out.push('\n')
        };
        ($($arg:tt)*) => {{
            let _ = writeln!(out, $($arg)*);
        }};
    }
    #[cfg(feature = "emulator")]
    let emulator_timeout_usage = " [--emulator-timeout-ms <ms>]";
    #[cfg(not(feature = "emulator"))]
    let emulator_timeout_usage = "";
    line!(
        "usage: fl [--backend in-memory|emulator] [--storage-backend auto|in-memory|emulator] [--auth-backend in-memory|emulator]{} [budget options] [--check] [--stats] [--quiet|-q] [--repl|-i] [--no-history] [--history-file <path>] [--arg <text>]... [-e <script>]... [--] [<script-file> | -]",
        emulator_timeout_usage
    );
    line!();
    line!("  Script source:");
    line!("    <script-file>  run a script file");
    line!("    -             read a script from stdin");
    line!("    -e <script>   run an inline script (repeatable, joined by newlines)");
    line!("    --arg <text>  append a string to IO.args() (repeatable; default [])");
    line!(
        "    --check       check script syntax without execution or backends (silent on success)"
    );
    line!("    --            end option parsing; remaining script operands (- still reads stdin)");
    line!("    --stats       print execution counters and elapsed microseconds to stderr");
    line!("    --repl, -i    start interactive REPL");
    line!("    (no args)     start REPL when interactive (TTY), or read from stdin when piped");
    line!("    --help, -h    print this help message");
    line!("    --version, -V print \"fl <version>\" (with \" (emulator)\" when built with that feature)");
    line!(
        "    --quiet, -q   suppress \"=> ...\" result lines, including in --repl (puts, errors, and the prompt unchanged)"
    );
    line!();
    line!("  Firestore backend:");
    line!("    in-memory   (default) use the in-memory Firestore stub");
    // Keep the help honest about this build's own capabilities: a binary
    // compiled with the feature enabled does accept --backend emulator, and
    // telling its users otherwise makes --help contradict the artifact.
    #[cfg(feature = "emulator")]
    line!("    emulator    use FIRESTORE_EMULATOR_HOST and shared Firebase project settings");
    #[cfg(not(feature = "emulator"))]
    line!(
        "    emulator    ({EMULATOR_FEATURE_ERROR}) use FIRESTORE_EMULATOR_HOST and shared Firebase project settings"
    );
    #[cfg(feature = "emulator")]
    line!();
    #[cfg(feature = "emulator")]
    line!("  Emulator timeout:");
    #[cfg(feature = "emulator")]
    line!(
        "    --emulator-timeout-ms <ms>  per-RPC timeout (default: {}ms)",
        flare::DEFAULT_OPERATION_TIMEOUT.as_millis()
    );
    #[cfg(feature = "emulator")]
    line!("    --timeout-ms <ms>          alias for --emulator-timeout-ms");
    #[cfg(feature = "emulator")]
    line!("    FIRESTORE_EMULATOR_TIMEOUT_MS  environment override for the default");
    line!();
    line!("  Budgets (all optional; finite defaults protect untrusted input):");
    line!(
        "    --max-call-depth <n>        nested call depth (default {})",
        flare::DEFAULT_MAX_CALL_DEPTH
    );
    line!(
        "    --max-eval-depth <n>        nested expression evaluation (default {})",
        flare::DEFAULT_MAX_EVAL_DEPTH
    );
    line!(
        "    --max-steps <n>             evaluated statements (default {})",
        flare::DEFAULT_MAX_STEPS
    );
    line!(
        "    --max-loop-iterations <n>   while/each/map iterations (default {})",
        flare::DEFAULT_MAX_LOOP_ITERATIONS
    );
    line!(
        "    --max-wall-clock-ms <n>     wall-clock budget in ms (default {})",
        flare::DEFAULT_MAX_WALL_CLOCK_MS
    );
    line!(
        "    --max-parser-depth <n>      parser/AST nesting (default {}; raising it on",
        flare::DEFAULT_MAX_PARSER_DEPTH
    );
    line!("                                a small (2 MiB) thread stack can abort the");
    line!("                                process before the budget fires)");
    line!(
        "    --max-source-bytes <n>      script source size in bytes (default {})",
        flare::DEFAULT_MAX_SOURCE_BYTES
    );
    line!(
        "    --max-tokens <n>            lexical token count (default {})",
        flare::DEFAULT_MAX_TOKENS
    );
    line!(
        "    --max-interpolation-depth <n>  nested interpolation (default {})",
        flare::DEFAULT_MAX_INTERPOLATION_DEPTH
    );
    line!(
        "    --max-value-nodes <n>       total runtime Value nodes (default {})",
        flare::DEFAULT_MAX_VALUE_NODES
    );
    line!(
        "    --max-value-depth <n>       runtime Value nesting (default {}; deep Value",
        flare::DEFAULT_MAX_VALUE_DEPTH
    );
    line!("                                clone/drop/compare is recursive, so raising it");
    line!("                                beyond ~3000 on a 2 MiB stack can abort)");
    line!(
        "    --max-query-results <n>     query candidates materialized (default {})",
        flare::DEFAULT_MAX_QUERY_RESULTS
    );
    line!(
        "    --max-value-bytes <n>       total str/bytes/map-key bytes (default {})",
        flare::DEFAULT_MAX_VALUE_BYTES
    );
    line!(
        "    --max-string-bytes <n>      maximum string size in bytes (default {})",
        flare::DEFAULT_MAX_STRING_BYTES
    );
    line!(
        "    --max-bytes-size <n>        maximum bytes size in bytes (default {})",
        flare::DEFAULT_MAX_BYTES_SIZE
    );
    line!(
        "    --max-live-binding-bytes <n> total live variable content bytes (default {})",
        flare::DEFAULT_MAX_LIVE_BINDING_BYTES
    );
    line!(
        "    --max-live-binding-nodes <n> total live variable/parameter Value nodes (default {})",
        flare::DEFAULT_MAX_LIVE_BINDING_NODES
    );
    line!(
        "    --max-file-io-bytes <n>     file read/write size in bytes (default {})",
        flare::DEFAULT_MAX_FILE_IO_BYTES
    );
    line!(
        "    --max-in-memory-backend-bytes <n>  estimated memory of in-memory backends and staged writes (default {})",
        flare::DEFAULT_MAX_IN_MEMORY_BACKEND_BYTES
    );
    line!("    --unlimited                 disable every budget (trusted scripts only;");
    line!("                                recursion can then overflow the native stack).");
    line!("                                Order-independent: an explicit --max-* always wins,");
    line!(
        "                                regardless of whether it precedes or follows --unlimited."
    );
    #[cfg(feature = "emulator")]
    line!(
        "                                An explicit --emulator-timeout-ms also wins over --unlimited\n                                in either order; the FIRESTORE_EMULATOR_TIMEOUT_MS env fallback does not."
    );
    line!();
    line!("  Storage backends:");
    line!("    auto       use the Storage emulator when FIREBASE_STORAGE_EMULATOR_HOST is set");
    line!("    in-memory  (default when auto has no host) use the in-memory Storage stub");
    line!("    emulator   require FIREBASE_STORAGE_EMULATOR_HOST");
    line!();
    line!("  Auth backend:");
    line!("    in-memory   (default) use the in-memory Auth stub");
    #[cfg(feature = "emulator")]
    line!("    emulator    use FIREBASE_AUTH_EMULATOR_HOST and shared Firebase project settings");
    #[cfg(not(feature = "emulator"))]
    line!(
        "    emulator    ({EMULATOR_FEATURE_ERROR}) use FIREBASE_AUTH_EMULATOR_HOST and shared Firebase project settings"
    );
    line!();
    line!("  REPL options:");
    line!("    --no-history                disable persistent REPL history");
    line!("    --history-file <path>       custom path for REPL history file");
    line!("    FL_HISTORY_FILE             environment override for history file");
    line!("    FL_NO_HISTORY               set to 1/true/yes to disable history persistence");
    out
}

fn print_usage() -> std::io::Result<()> {
    let stdout = std::io::stdout();
    write!(stdout.lock(), "{}", usage_text())
}

fn print_usage_to_stderr() {
    eprint!("{}", usage_text());
}

fn version_text() -> String {
    #[cfg(feature = "emulator")]
    let suffix = " (emulator)";
    #[cfg(not(feature = "emulator"))]
    let suffix = "";
    format!("fl {}{}", env!("CARGO_PKG_VERSION"), suffix)
}

fn print_version() -> std::io::Result<()> {
    let stdout = std::io::stdout();
    writeln!(stdout.lock(), "{}", version_text())
}

/// Read a script source under the same byte budget the lexer enforces.
///
/// The reader is capped at `max_source_bytes + 1` bytes: enough to detect an
/// oversized file or stdin stream without buffering the rest of it.  The byte
/// count is checked before UTF-8 validation so an endless stream of invalid
/// bytes is rejected by the size budget rather than a decode error (issue
/// #324).  `None` keeps the historical unlimited read for `--unlimited`.
fn read_source(
    mut reader: impl Read,
    max_source_bytes: Option<usize>,
) -> Result<String, Box<dyn Error>> {
    let mut bytes = Vec::new();
    match max_source_bytes {
        Some(max) => {
            // One byte past the budget distinguishes "exactly at the limit"
            // from "over it" while keeping allocation bounded.
            let cap = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
            reader.take(cap).read_to_end(&mut bytes)?;
            if bytes.len() > max {
                return Err(flare::lexer::source_size_error(max).into());
            }
        }
        None => {
            reader.read_to_end(&mut bytes)?;
        }
    }
    // Keep the message `read_to_string` used for invalid UTF-8 within the
    // budget; only the oversized-input behaviour is meant to change here.
    let text = String::from_utf8(bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )
    })?;
    // Leave a leading BOM for the shared lexer so every entry point strips
    // exactly one, after the raw source-byte budget above was checked.
    Ok(text)
}

fn read_stdin(max_source_bytes: Option<usize>) -> Result<String, Box<dyn Error>> {
    read_source(std::io::stdin().lock(), max_source_bytes)
}

fn read_script_file(
    path: &Path,
    max_source_bytes: Option<usize>,
) -> Result<String, Box<dyn Error>> {
    let file = fs::File::open(path).map_err(|e| script_read_error(path, e))?;
    read_source(file, max_source_bytes).map_err(|e| match e.downcast::<std::io::Error>() {
        Ok(io) => script_read_error(path, io),
        Err(other) => other,
    })
}

fn script_read_error(path: &Path, source: impl std::fmt::Display) -> Box<dyn Error> {
    format!("cannot read script {}: {source}", path.display()).into()
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn every_limit_has_an_option_that_the_help_describes() {
        let fields = format!("{:?}", RuntimeLimits::unlimited());
        let fields = fields.split(' ').filter_map(|word| word.strip_suffix(':'));
        let fields: Vec<_> = fields.filter(|name| name.starts_with("max_")).collect();
        assert!(fields.len() > 15, "{fields:?}");
        for field in fields {
            let unit = if field == "max_wall_clock" { "-ms" } else { "" };
            let option = format!("--{}{unit}", field.replace('_', "-"));
            assert!(usage_text().contains(&format!("{option} <n>")), "{option}");
            let set = limit(&option).expect(&option);
            let mut limits = RuntimeLimits::unlimited();
            set(&mut limits, "7").unwrap();
            let limits = format!("{limits:?}");
            assert!(limits.contains(&format!("{field}: Some(7")), "{limits}");
        }
    }
}

#[cfg(test)]
mod project_config_tests {
    use super::*;

    #[test]
    fn project_variables_must_agree_and_default_to_flare_test() {
        let empty = resolve_project_config(|_| None).unwrap();
        assert_eq!(empty.project_id.as_deref(), Some("flare-test"));
        for variable in [
            "FIREBASE_PROJECT_ID",
            "GCLOUD_PROJECT",
            "FIRESTORE_PROJECT_ID",
        ] {
            let config =
                resolve_project_config(|key| (key == variable).then(|| "demo".into())).unwrap();
            assert_eq!(config.project_id.as_deref(), Some("demo"), "{variable}");
        }
        let same = resolve_project_config(|key| match key {
            "FIREBASE_PROJECT_ID" | "GCLOUD_PROJECT" => Some("demo".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(same.project_id.as_deref(), Some("demo"));
        assert!(resolve_project_config(|key| match key {
            "FIREBASE_PROJECT_ID" => Some("one".into()),
            "FIRESTORE_PROJECT_ID" => Some("two".into()),
            _ => None,
        })
        .is_err());
    }

    #[test]
    fn explicit_storage_bucket_is_kept_in_project_config() {
        let config = resolve_project_config(|key| match key {
            "FIREBASE_STORAGE_BUCKET" => Some("custom-bucket".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(config.storage_bucket.as_deref(), Some("custom-bucket"));
    }
}

#[cfg(test)]
mod source_read_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn bounded_read_accepts_exactly_the_budget() {
        let source = "a = 1";
        let out = read_source(Cursor::new(source.as_bytes()), Some(source.len())).unwrap();
        assert_eq!(out, source);
    }

    #[test]
    fn bounded_read_rejects_oversized_invalid_utf8_by_byte_count() {
        // The invalid tail is past the budget: the byte count must win over
        // UTF-8 validation, which would otherwise report a decode error.
        let mut bytes = vec![b' '; 16];
        bytes.extend_from_slice(&[0xff, 0xfe, 0xfd]);
        let err = read_source(Cursor::new(bytes), Some(16)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "1:1: source exceeds maximum size of 16 bytes"
        );
    }

    #[test]
    fn invalid_utf8_within_the_budget_keeps_the_previous_error() {
        let err = read_source(Cursor::new(vec![b'a', 0xff]), Some(16)).unwrap_err();
        assert_eq!(err.to_string(), "stream did not contain valid UTF-8");
    }

    #[test]
    fn disabled_budget_reads_the_whole_source() {
        let source = " ".repeat(64);
        let out = read_source(Cursor::new(source.as_bytes()), None).unwrap();
        assert_eq!(out, source);
    }

    #[test]
    fn bounded_read_stops_one_byte_past_the_budget() {
        /// Reader that fails loudly if the bounded read asks for more than the
        /// budget plus the one lookahead byte.
        struct Probe {
            remaining: usize,
        }

        impl Read for Probe {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                assert!(self.remaining > 0, "read past the source budget");
                let n = buf.len().min(self.remaining);
                buf[..n].fill(b' ');
                self.remaining -= n;
                Ok(n)
            }
        }

        let err = read_source(Probe { remaining: 33 }, Some(32)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "1:1: source exceeds maximum size of 32 bytes"
        );
    }

    #[test]
    fn read_source_keeps_a_leading_bom_for_the_shared_lexer() {
        let mut bytes = Vec::from(b"\xef\xbb\xbf" as &[u8]);
        bytes.extend_from_slice(b"puts 1\n");
        let out = read_source(Cursor::new(bytes), Some(64)).unwrap();
        assert_eq!(out, "\u{feff}puts 1\n");
    }

    #[test]
    fn raw_source_budget_counts_a_leading_bom_before_stripping() {
        let bytes = b"\xef\xbb\xbf1";
        let err = read_source(Cursor::new(&bytes[..]), Some(3)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "1:1: source exceeds maximum size of 3 bytes"
        );
        let out = read_source(Cursor::new(&bytes[..]), Some(4)).unwrap();
        assert_eq!(out, "\u{feff}1");
    }
}
