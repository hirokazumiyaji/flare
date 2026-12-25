//! README.md and docs/spec.md quote defaults that live in the code.

use std::time::Duration;

const DOCUMENTS: [(&str, &str); 2] = [
    ("README.md", include_str!("../README.md")),
    ("docs/spec.md", include_str!("../docs/spec.md")),
];

/// The default of a budget in the table of a document, such as `10 MiB`.
fn documented(text: &str, budget: &str) -> Option<u64> {
    let start = format!("| {budget} |");
    let row = text.lines().find_map(|line| line.strip_prefix(&start))?;
    let (default, _) = row.split_once('|')?;
    let (number, unit) = default.trim().split_once(' ').unwrap_or((default, ""));
    let number: u64 = number.trim().replace(',', "").parse().ok()?;
    match unit {
        "MiB" => Some(number << 20),
        "KiB" => Some(number << 10),
        "ms" | "" => Some(number),
        _ => None,
    }
}

#[test]
fn docs_list_the_default_budgets() {
    let limits = flare::RuntimeLimits::default();
    let ms = |limit: Duration| limit.as_millis() as u64;
    let size = |limit: usize| limit as u64;
    let budgets = [
        ("Call depth", limits.max_call_depth.map(size)),
        ("Evaluation nesting depth", limits.max_eval_depth.map(size)),
        (
            "Native stack reserve",
            Some(size(flare::NATIVE_STACK_RED_ZONE_BYTES)),
        ),
        ("Steps", limits.max_steps),
        ("Loop iterations", limits.max_loop_iterations),
        ("Wall-clock time", limits.max_wall_clock.map(ms)),
        ("Parser depth", limits.max_parser_depth.map(size)),
        (
            "Interpolation depth",
            limits.max_interpolation_depth.map(size),
        ),
        ("Value nesting depth", limits.max_value_depth.map(size)),
        ("Value nodes", limits.max_value_nodes.map(size)),
        ("Value bytes", limits.max_value_bytes.map(size)),
        (
            "Live binding bytes",
            limits.max_live_binding_bytes.map(size),
        ),
        (
            "Live binding nodes",
            limits.max_live_binding_nodes.map(size),
        ),
        ("String size", limits.max_string_bytes.map(size)),
        ("Bytes size", limits.max_bytes_size.map(size)),
        ("File I/O", limits.max_file_io_bytes.map(size)),
        ("Query results", limits.max_query_results.map(size)),
        (
            "In-memory backend bytes",
            limits.max_in_memory_backend_bytes.map(size),
        ),
        ("Source length", limits.max_source_bytes.map(size)),
        ("Tokens", limits.max_tokens.map(size)),
        ("Backend timeout", limits.backend_timeout.map(ms)),
    ];
    for (name, text) in DOCUMENTS {
        for (budget, default) in budgets {
            assert_eq!(documented(text, budget), default, "{budget} in {name}");
        }
    }
}

#[cfg(feature = "emulator")]
#[test]
fn docs_quote_the_default_firestore_emulator_timeout() {
    let seconds = flare::DEFAULT_OPERATION_TIMEOUT.as_secs();
    for (name, text) in DOCUMENTS {
        let quoted = format!("{seconds},000 ms");
        assert!(text.contains(&quoted), "{name} does not mention {quoted}");
    }
}
