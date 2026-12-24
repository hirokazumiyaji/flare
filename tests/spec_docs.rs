//! Guards against docs drift between `docs/spec.md` and the real runtime.
//!
//! The spec is the authoritative source of behaviour, so any `Module.method`
//! identifier it names must resolve through the runtime's module-method
//! dispatch. The checks below are deliberately narrow: they catch references
//! to module methods that do not exist (for example, the historical
//! `JSON.stringify`) without committing the test to a specific prose format.

use std::collections::BTreeSet;

use flare::{run_script, ErrorKind, FlareError};

const MODULE_NAMES: &[&str] = &[
    "Firestore",
    "Auth",
    "Storage",
    "IO",
    "File",
    "JSON",
    "CSV",
    "YAML",
];

fn load_spec() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/spec.md");
    std::fs::read_to_string(path).expect("docs/spec.md is readable from the test binary")
}

/// Extract `Module.method` pairs anywhere in the spec. Ignores comment noise
/// like `.e.g.` because the leading token is constrained to the small set of
/// known module names.
fn extract_module_methods(spec: &str) -> BTreeSet<(String, String)> {
    let mut found = BTreeSet::new();
    for module in MODULE_NAMES {
        let mut cursor = 0;
        while let Some(idx) = spec[cursor..].find(module) {
            let start = cursor + idx;
            cursor = start + module.len();
            let after = &spec[cursor..];
            if !after.starts_with('.') {
                continue;
            }
            let method_slice = &after[1..];
            let method: String = method_slice
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if method.is_empty() || method.ends_with('_') {
                // `Auth.sign_*` and similar glob prose: the trailing `_`
                // belongs to a wildcard, not to a real method name.
                continue;
            }
            // Treat an identifier immediately before `Module` as a false
            // positive (e.g., `SomeAuth.method` or qualified Rust paths):
            // the spec only uses the bare module name.
            let preceding = spec[..start].chars().next_back();
            if let Some(c) = preceding {
                if c.is_ascii_alphanumeric() || c == '_' || c == ':' {
                    continue;
                }
            }
            found.insert(((*module).to_string(), method));
        }
    }
    found
}

/// Module methods that don't dispatch as `Module.method(...)` but are referred
/// to in the spec for other reasons. Keep this list empty unless there is a
/// good prose reason to mention the identifier without it being callable.
fn docs_allowed_without_runtime() -> BTreeSet<(&'static str, &'static str)> {
    BTreeSet::new()
}

#[test]
fn docs_spec_module_methods_resolve_against_runtime() {
    let spec = load_spec();
    let referenced = extract_module_methods(&spec);
    assert!(
        !referenced.is_empty(),
        "spec extraction should find module methods"
    );

    let allowed = docs_allowed_without_runtime();
    let mut missing = Vec::new();
    for (module, method) in referenced {
        if allowed.contains(&(module.as_str(), method.as_str())) {
            continue;
        }
        let probe = format!("{module}.{method}()");
        match run_script(&probe) {
            Ok(_) => {}
            Err(err) => {
                let ferr = err
                    .downcast_ref::<FlareError>()
                    .filter(|e| matches!(e.kind, ErrorKind::Runtime));
                let message = match ferr {
                    Some(e) => e.message.clone(),
                    None => err.to_string(),
                };
                if message.contains("unknown module method") {
                    missing.push(format!("{module}.{method}"));
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "docs/spec.md references module methods that the runtime does not implement: {missing:?}"
    );
}
