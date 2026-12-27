#![cfg(feature = "cli")]
//! Keeps the generated part of the fuzz dictionary in step with the names the
//! interpreter accepts. The dictionary's header says how to regenerate it.

use std::fmt::Write as _;

use flare::repl::{KEYWORDS, MODULES, REPL_COMMANDS};
use flare::{builtin_module_methods, builtin_names, value_method_names};

const DICT_PATH: &str = "fuzz/dict/flare.dict";
const GENERATED_MARKER: &str = "# BEGIN GENERATED (do not edit by hand; see tests/fuzz_dict.rs)\n";

fn generated_section() -> String {
    let mut globals = builtin_names();
    globals.sort();
    let mut module_methods: Vec<_> = builtin_module_methods()
        .into_iter()
        .map(|(module, method)| format!("{}.{method}", module.name()))
        .collect();
    module_methods.sort();
    let value_methods: Vec<_> = value_method_names()
        .into_iter()
        .map(|method| format!(".{method}"))
        .collect();

    let mut out = GENERATED_MARKER.to_string();
    section(&mut out, "Keywords", "kw", KEYWORDS);
    section(&mut out, "Module / service names", "mod", MODULES);
    section(&mut out, "REPL commands", "repl", REPL_COMMANDS);
    section(&mut out, "Global builtins", "b", &globals);
    section(&mut out, "Module methods", "mm", &module_methods);
    section(&mut out, "Value methods", "m_dot", &value_methods);
    out
}

fn section(out: &mut String, title: &str, prefix: &str, tokens: &[impl AsRef<str>]) {
    write!(out, "\n# {title}\n").unwrap();
    for token in tokens {
        let token = token.as_ref();
        let name = token
            .to_lowercase()
            .replace(['.', ':'], "_")
            .replace('?', "_p");
        writeln!(out, "{prefix}_{}=\"{token}\"", name.trim_matches('_')).unwrap();
    }
}

#[test]
fn generated_dictionary_names_are_unique_identifiers() {
    let generated = generated_section();
    let mut names = std::collections::BTreeSet::new();
    for (name, _) in generated.lines().filter_map(|line| line.split_once('=')) {
        assert!(
            name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "{name}"
        );
        assert!(names.insert(name), "duplicate {name}");
    }
}

#[test]
fn the_dictionary_lists_exactly_the_names_the_interpreter_accepts() {
    let committed = std::fs::read_to_string(DICT_PATH).unwrap();
    let (by_hand, _) = committed.split_once(GENERATED_MARKER).unwrap();
    let current = format!("{by_hand}{}", generated_section());
    if std::env::var_os("FLARE_REGENERATE_FUZZ_DICT").is_some() {
        std::fs::write(DICT_PATH, current).unwrap();
        return;
    }
    assert!(
        committed == current,
        "{DICT_PATH} is out of date; its header says how to regenerate it"
    );
}
