use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{IsTerminal, Read, Write};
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

type LimitOverride = Box<dyn FnOnce(&mut RuntimeLimits)>;

#[cfg(not(feature = "emulator"))]
const EMULATOR_FEATURE_ERROR: &str =
    "emulator backend requires the `emulator` Cargo feature; rebuild with --features emulator";

fn main() {
    match run() {
        Ok(()) => {}
        Err(e) => {
            if let Some(io) = e.downcast_ref::<std::io::Error>() {
                if io.kind() == std::io::ErrorKind::BrokenPipe {
                    std::process::exit(0);
                }
            }
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<OsString> = env::args_os().skip(1).collect();

    let mut backend = "in-memory";
    let mut storage_backend = "auto";
    let mut auth_backend = "in-memory".to_string();
    #[cfg(feature = "emulator")]
    let mut emulator_timeout: Option<Duration> = None;
    #[cfg(feature = "emulator")]
    let mut emulator_timeout_flag: Option<String> = None;
    let mut paths: Vec<PathBuf> = vec![];
    let mut inline: Vec<String> = vec![];
    let mut use_stdin = false;
    let mut repl = false;
    let mut quiet = false;
    let mut no_history = false;
    let mut history_file: Option<PathBuf> = None;
    // Every budget is finite by default: `fl` accepts arbitrary scripts, so an
    // unbounded recursion, loop, or nested value must be a reported error
    // rather than a hang or a stack overflow. `--unlimited` is recorded as a
    // flag and the base limits are chosen after the full argv is parsed, so an
    // explicit `--max-*` always wins regardless of where it appears.
    let mut unlimited = false;
    let mut explicit_limits: Vec<LimitOverride> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--help" | "-h") => {
                print_usage()?;
                return Ok(());
            }
            Some("--version" | "-V") => {
                print_version()?;
                return Ok(());
            }
            Some("--repl" | "-i") => {
                repl = true;
                i += 1;
            }
            Some("--quiet" | "-q") => {
                quiet = true;
                i += 1;
            }
            Some("--no-history") => {
                no_history = true;
                i += 1;
            }
            Some("--history-file") => {
                let b = args.get(i + 1).ok_or("--history-file requires a path")?;
                let path = b
                    .to_str()
                    .ok_or("--history-file value must be valid UTF-8")?;
                history_file = Some(PathBuf::from(path));
                i += 2;
            }
            Some("--backend") => {
                let b = args
                    .get(i + 1)
                    .ok_or("--backend requires in-memory or emulator")?;
                backend = b.to_str().ok_or("--backend value must be valid UTF-8")?;
                i += 2;
            }

            Some("--storage-backend") => {
                let b = args
                    .get(i + 1)
                    .ok_or("--storage-backend requires auto, in-memory, or emulator")?;
                storage_backend = b
                    .to_str()
                    .ok_or("--storage-backend value must be valid UTF-8")?;
                i += 2;
            }
            #[cfg(feature = "emulator")]
            Some("--emulator-timeout-ms") | Some("--timeout-ms") => {
                let flag = args[i]
                    .to_str()
                    .unwrap_or("--emulator-timeout-ms")
                    .to_string();
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| format!("{flag} requires a value in milliseconds"))?;
                let value = value
                    .to_str()
                    .ok_or_else(|| format!("{flag} value must be valid UTF-8"))?;
                emulator_timeout = Some(parse_timeout_ms(value)?);
                emulator_timeout_flag = Some(flag);
                i += 2;
            }
            Some("--auth-backend") => {
                let b = args
                    .get(i + 1)
                    .ok_or("--auth-backend requires in-memory or emulator")?;
                let value = b
                    .to_str()
                    .ok_or("--auth-backend value must be valid UTF-8")?;
                if value != "in-memory" && value != "emulator" {
                    return Err(format!(
                        "unknown auth backend: {value} (use in-memory or emulator)"
                    )
                    .into());
                }
                auth_backend = value.to_string();
                i += 2;
            }
            Some("--max-call-depth") => {
                let v = parse_u64(&args, i, "--max-call-depth")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_call_depth = Some(v)));
                i += 2;
            }
            Some("--max-eval-depth") => {
                let v = parse_u64(&args, i, "--max-eval-depth")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_eval_depth = Some(v)));
                i += 2;
            }
            Some("--max-steps") => {
                let v = parse_u64(&args, i, "--max-steps")?;
                explicit_limits.push(Box::new(move |l| l.max_steps = Some(v)));
                i += 2;
            }
            Some("--max-loop-iterations") => {
                let v = parse_u64(&args, i, "--max-loop-iterations")?;
                explicit_limits.push(Box::new(move |l| l.max_loop_iterations = Some(v)));
                i += 2;
            }
            Some("--max-wall-clock-ms") => {
                let ms = parse_u64(&args, i, "--max-wall-clock-ms")?;
                explicit_limits.push(Box::new(move |l| {
                    l.max_wall_clock = Some(Duration::from_millis(ms))
                }));
                i += 2;
            }
            Some("--max-parser-depth") => {
                let v = parse_u64(&args, i, "--max-parser-depth")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_parser_depth = Some(v)));
                i += 2;
            }
            Some("--max-source-bytes") => {
                let v = parse_u64(&args, i, "--max-source-bytes")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_source_bytes = Some(v)));
                i += 2;
            }
            Some("--max-tokens") => {
                let v = parse_u64(&args, i, "--max-tokens")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_tokens = Some(v)));
                i += 2;
            }
            Some("--max-value-nodes") => {
                let v = parse_u64(&args, i, "--max-value-nodes")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_value_nodes = Some(v)));
                i += 2;
            }
            Some("--max-interpolation-depth") => {
                let v = parse_u64(&args, i, "--max-interpolation-depth")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_interpolation_depth = Some(v)));
                i += 2;
            }
            Some("--max-value-depth") => {
                let v = parse_u64(&args, i, "--max-value-depth")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_value_depth = Some(v)));
                i += 2;
            }
            Some("--max-query-results") => {
                let v = parse_u64(&args, i, "--max-query-results")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_query_results = Some(v)));
                i += 2;
            }
            Some("--max-value-bytes") => {
                let v = parse_u64(&args, i, "--max-value-bytes")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_value_bytes = Some(v)));
                i += 2;
            }
            Some("--max-string-bytes") => {
                let v = parse_u64(&args, i, "--max-string-bytes")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_string_bytes = Some(v)));
                i += 2;
            }
            Some("--max-bytes-size") => {
                let v = parse_u64(&args, i, "--max-bytes-size")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_bytes_size = Some(v)));
                i += 2;
            }
            Some("--max-live-binding-bytes") => {
                let v = parse_u64(&args, i, "--max-live-binding-bytes")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_live_binding_bytes = Some(v)));
                i += 2;
            }
            Some("--max-live-binding-nodes") => {
                let v = parse_u64(&args, i, "--max-live-binding-nodes")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_live_binding_nodes = Some(v)));
                i += 2;
            }
            Some("--max-file-io-bytes") => {
                let v = parse_u64(&args, i, "--max-file-io-bytes")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_file_io_bytes = Some(v)));
                i += 2;
            }
            Some("--max-in-memory-backend-bytes") => {
                let v = parse_u64(&args, i, "--max-in-memory-backend-bytes")? as usize;
                explicit_limits.push(Box::new(move |l| l.max_in_memory_backend_bytes = Some(v)));
                i += 2;
            }
            Some("--unlimited") => {
                unlimited = true;
                i += 1;
            }
            Some("--") => {
                // End option parsing: every remaining word is a script
                // operand, so dash-prefixed file names no longer need a
                // `./` prefix. `-` keeps its stdin meaning even after `--`,
                // matching the convention that `--` terminates options but
                // does not reinterpret operands.
                for arg in &args[i + 1..] {
                    if arg.to_str() == Some("-") {
                        if use_stdin {
                            return Err("stdin script given more than once".into());
                        }
                        use_stdin = true;
                    } else {
                        paths.push(PathBuf::from(arg));
                    }
                }
                break;
            }

            Some("-e") => {
                let script = args.get(i + 1).ok_or("-e requires a script argument")?;
                inline.push(
                    script
                        .to_str()
                        .ok_or("-e value must be valid UTF-8")?
                        .to_string(),
                );
                i += 2;
            }
            Some("-") => {
                if use_stdin {
                    return Err("stdin script given more than once".into());
                }
                use_stdin = true;
                i += 1;
            }
            Some(s) if s.starts_with('-') => {
                return Err(format!("unknown option: {s}").into());
            }
            // Anything that is not a recognised option is a script path. This
            // deliberately includes a non-UTF-8 argument (`to_str()` is
            // `None`), because such an argument is exactly the path this CLI
            // must accept rather than reject.
            Some(_) | None => {
                paths.push(PathBuf::from(&args[i]));
                i += 1;
            }
        }
    }

    let mut limits = if unlimited {
        RuntimeLimits::unlimited()
    } else {
        RuntimeLimits::default()
    };
    for apply in explicit_limits {
        apply(&mut limits);
    }

    let project = resolve_project_config(|key| env::var(key).ok())?;

    #[cfg(feature = "emulator")]
    if emulator_timeout.is_some() && backend != "emulator" {
        let flag = emulator_timeout_flag
            .as_deref()
            .unwrap_or("--emulator-timeout-ms");
        return Err(format!("{flag} requires --backend emulator").into());
    }

    // Validate the backend configuration before reading the script, so a
    // misconfiguration fails immediately. Only parsing and validation happen
    // here: connecting opens a socket and can block on the OS connect timeout,
    // which would stall stdin, so it is deferred until after the script is
    // read. Without the `emulator` feature there is nothing to configure, so
    // that arm reports how to enable it instead.
    #[cfg(feature = "emulator")]
    let backend_config: Option<EmulatorConfig> = match backend {
        "in-memory" => None,
        "emulator" => {
            let host = env::var("FIRESTORE_EMULATOR_HOST")
                .map_err(|_| "FIRESTORE_EMULATOR_HOST must be set when using --backend emulator")?;
            validate_emulator_host(&host)?;
            Some(EmulatorConfig {
                host,
                project_id: project.project_id.clone().unwrap(),
                operation_timeout: match emulator_timeout {
                    Some(timeout) => timeout,
                    None => timeout_from_env()?,
                },
            })
        }

        other => {
            return Err(format!("unknown backend: {other} (use in-memory or emulator)").into());
        }
    };
    #[cfg(not(feature = "emulator"))]
    let _backend_config: Option<()> = match backend {
        "in-memory" => None,
        "emulator" => return Err(EMULATOR_FEATURE_ERROR.into()),
        other => {
            return Err(format!("unknown backend: {other} (use in-memory or emulator)").into());
        }
    };

    // `Runtime::from_services_with_limits` applies the runtime budgets after
    // `FirestoreEmulator::new_with_timeout` has already been given a deadline.
    // Mirror the resolved flag > env > default value into the Firestore-only
    // timeout so the requested deadline is the one the emulator client
    // enforces: changing the shared `backend_timeout` here would also retime
    // the Auth and Storage backends, whose timeouts this flag does not govern.
    // `--unlimited` normally leaves the timeout `None`; an explicit
    // `--emulator-timeout-ms` is more specific and wins regardless of flag
    // order, so the explicit value is always propagated to the Firestore
    // client. The env fallback honours `--unlimited`.
    #[cfg(feature = "emulator")]
    let emulator_operation_timeout = backend_config
        .as_ref()
        .map(|config| config.operation_timeout);
    #[cfg(feature = "emulator")]
    if let Some(timeout) = emulator_operation_timeout {
        if emulator_timeout.is_some() || limits.backend_timeout.is_some() {
            limits.firestore_timeout = Some(timeout);
        }
    }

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
    let pending_storage = match storage_backend {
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

    let is_repl = if repl {
        if !inline.is_empty() || !paths.is_empty() || use_stdin {
            eprintln!("error: --repl cannot be combined with a script file, stdin, or -e");
            print_usage_to_stderr();
            std::process::exit(1);
        }
        true
    } else {
        paths.is_empty() && inline.is_empty() && !use_stdin && std::io::stdin().is_terminal()
    };

    let src = if is_repl {
        None
    } else if !inline.is_empty() {
        if !paths.is_empty() || use_stdin {
            eprintln!("error: -e cannot be combined with a script file or stdin");
            print_usage_to_stderr();
            std::process::exit(1);
        }
        // 複数の -e は改行で連結する(Ruby 互換)。
        Some(inline.join("\n"))
    } else if use_stdin {
        if !paths.is_empty() {
            eprintln!("error: cannot read from both a script file and stdin");
            print_usage_to_stderr();
            std::process::exit(1);
        }
        Some(read_stdin(limits.max_source_bytes)?)
    } else if paths.len() == 1 {
        Some(read_script_file(&paths[0], limits.max_source_bytes)?)
    } else if paths.is_empty() && !std::io::stdin().is_terminal() {
        // 引数なし + パイプ時は stdin から読む。
        Some(read_stdin(limits.max_source_bytes)?)
    } else {
        if paths.is_empty() {
            print_usage_to_stderr();
        } else {
            eprintln!("error: expected exactly one script file");
            print_usage_to_stderr();
        }
        std::process::exit(1);
    };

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
        firestore = Box::new(FirestoreEmulator::new_with_timeout(
            config.host,
            config.project_id,
            emulator_operation_timeout,
        )?);
    }
    let services = Services::in_memory()
        .with_firestore(firestore)
        .with_storage(storage)
        .with_auth(selected_auth)
        .with_project(project);

    let mut rt = flare::Runtime::from_services_with_limits(services, limits);

    if is_repl {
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
    }

    let src = src.expect("source script is present when not in repl mode");
    let out = rt.run(&src)?;

    if !quiet {
        let max_bytes = rt.limits().max_string_bytes.unwrap_or(usize::MAX);
        let rendered = out
            .inspect_bounded(usize::MAX, max_bytes)
            .map_err(|limit| {
                flare::BudgetError::new(format!("string size limit exceeded (max {limit})"))
                    .with_span(flare::Span::new(1, 1))
            })?;
        let stdout = std::io::stdout();
        writeln!(stdout.lock(), "=> {rendered}")?;
    }
    Ok(())
}

/// Parse a non-negative budget value for `--<name> <n>`.
fn parse_u64(args: &[OsString], i: usize, name: &str) -> Result<u64, Box<dyn Error>> {
    let raw = args
        .get(i + 1)
        .ok_or_else(|| format!("{name} requires a number"))?;
    raw.to_str()
        .ok_or_else(|| format!("{name} value must be valid UTF-8"))?
        .parse::<u64>()
        .map_err(|_| format!("{name} requires a non-negative integer").into())
}

#[cfg(feature = "emulator")]
fn parse_timeout_ms(value: &str) -> Result<Duration, Box<dyn Error>> {
    // Reuse the library parser so the CLI and FirestoreEmulator::from_env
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
        "usage: fl [--backend in-memory|emulator] [--storage-backend auto|in-memory|emulator] [--auth-backend in-memory|emulator]{} [budget options] [--quiet|-q] [--repl|-i] [--no-history] [--history-file <path>] [-e <script>]... [--] [<script-file> | -]",
        emulator_timeout_usage
    );
    line!();
    line!("  Script source:");
    line!("    <script-file>  run a script file");
    line!("    -             read a script from stdin");
    line!("    -e <script>   run an inline script (repeatable, joined by newlines)");
    line!("    --            end option parsing; remaining script operands (- still reads stdin)");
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
        "    --max-in-memory-backend-bytes <n>  aggregate in-memory Firestore+Storage bytes (default {})",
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
