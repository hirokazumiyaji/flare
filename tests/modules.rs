use flare::{
    run_script_with_services, BuiltinModule, CapabilityError, InMemoryAuth, InMemoryFirestore,
    InMemoryStorage, ProjectConfig, Runtime, ServiceId, Services, Value,
};

#[test]
fn io_args_is_module_only_and_defaults_to_empty_without_services() {
    assert!(flare::builtin_module_methods().contains(&(BuiltinModule::IO, "args")));
    for name in ["args", "io_args"] {
        assert!(!flare::builtin_names().contains(&name));
    }
    assert_eq!(
        run_script_with_services(
            "fn args() { 1 }\nfn io_args() { 2 }\n[args(), io_args(), IO.args()]",
            Services::empty(ProjectConfig::default()),
        )
        .unwrap(),
        Value::from(vec![Value::Int(1), Value::Int(2), Value::from(vec![])])
    );
    for (source, error) in [
        ("IO.args(missing())", "expected 0"),
        (
            "IO.args(nope: missing())",
            "unknown keyword arguments: nope",
        ),
        ("IO.args() { 1 }", "does not take a block"),
    ] {
        let err = run_script_with_services(source, Services::in_memory()).unwrap_err();
        assert!(err.to_string().contains(error), "{err}");
    }
}

#[test]
fn io_args_only_exposes_explicit_runtime_arguments_and_persists_across_runs() {
    let mut rt = Runtime::from_services(Services::empty(ProjectConfig::default()));
    let expected = Value::from(vec![Value::from("007"), Value::from("日本語")]);
    rt.set_args(vec!["007".into(), "日本語".into()]);
    assert_eq!(rt.run("IO.args()").unwrap(), expected);
    assert_eq!(
        rt.run("m = IO\nfn supplied() { m.args() }\nsupplied()")
            .unwrap(),
        expected
    );
    rt.set_repl_mode(true);
    rt.run("saved = IO.args()").unwrap();
    rt.set_args(vec!["replacement".into()]);
    assert_eq!(rt.run("saved").unwrap(), expected);
    assert_eq!(
        rt.run("IO.args()").unwrap(),
        Value::from(vec![Value::from("replacement")])
    );
    rt.set_args(vec![]);
    assert_eq!(rt.run("IO.args()").unwrap(), Value::from(vec![]));
}

#[test]
fn io_print_is_module_only_and_available_without_file_io() {
    assert!(flare::builtin_module_methods().contains(&(BuiltinModule::IO, "print")));
    for name in ["print", "io_print"] {
        assert!(!flare::builtin_names().contains(&name));
    }
    assert_eq!(
        run_script_with_services(
            "fn print() { 1 }\nfn io_print() { 2 }\n[print(), io_print(), IO.print(), IO.print(\"\")]",
            Services::empty(ProjectConfig::default()),
        )
        .unwrap(),
        Value::from(vec![Value::Int(1), Value::Int(2), Value::Nil, Value::Nil])
    );
    for (source, error) in [
        (
            "IO.print(nope: missing())",
            "unknown keyword arguments: nope",
        ),
        ("IO.print(missing()) { 1 }", "does not take a block"),
    ] {
        let err = run_script_with_services(source, Services::in_memory()).unwrap_err();
        assert!(err.to_string().contains(error), "{err}");
    }
}

#[test]
fn io_warn_is_module_only_and_available_without_file_io() {
    assert!(flare::builtin_module_methods().contains(&(BuiltinModule::IO, "warn")));
    for name in ["warn", "io_warn"] {
        assert!(!flare::builtin_names().contains(&name));
    }
    assert_eq!(
        run_script_with_services(
            "fn warn() { 1 }\nfn io_warn() { 2 }\n[warn(), io_warn(), IO.warn()]",
            Services::empty(ProjectConfig::default()),
        )
        .unwrap(),
        Value::from(vec![Value::Int(1), Value::Int(2), Value::Nil])
    );
    for (source, error) in [
        (
            "IO.warn(nope: missing())",
            "unknown keyword arguments: nope",
        ),
        ("IO.warn(missing()) { 1 }", "does not take a block"),
    ] {
        let err = run_script_with_services(source, Services::in_memory()).unwrap_err();
        assert!(err.to_string().contains(error), "{err}");
    }
}

#[test]
fn firestore_auth_and_storage_modules_share_one_script_runtime() {
    let result = run_script_with_services(
        r#"
session = Auth.sign_up("alice@example.com", "secret1")
Firestore.set("users/alice", {email: session.user.email}, merge: true)
Storage.upload("avatars/alice", bytes([1, 2]), content_type: "application/octet-stream")
[
  Auth.current_user().email,
  Firestore.get("users/alice").email,
  Firestore.col("users").where("email", "==", "alice@example.com").get().len(),
  Storage.download("avatars/alice"),
  Storage.metadata("avatars/alice")["content_type"],
  Auth.sign_out()
]
"#,
        Services::in_memory(),
    )
    .unwrap();

    assert_eq!(
        result,
        Value::from(vec![
            Value::Str("alice@example.com".into()),
            Value::Str("alice@example.com".into()),
            Value::Int(1),
            Value::Bytes(vec![1, 2].into()),
            Value::Str("application/octet-stream".into()),
            Value::Nil,
        ])
    );
}

#[test]
fn module_aliases_shadowing_and_function_calls_follow_name_resolution_rules() {
    let result = run_script_with_services(
        r#"
a = Auth
fn signed_in_email() { a.current_user().email }
Auth.sign_up("alice@example.com", "secret1")
signed_in_email()
"#,
        Services::in_memory(),
    )
    .unwrap();
    assert_eq!(result, Value::Str("alice@example.com".into()));

    assert_eq!(
        run_script_with_services("Auth = 3\nAuth", Services::in_memory()).unwrap(),
        Value::Int(3)
    );
    for m in [
        BuiltinModule::Firestore,
        BuiltinModule::Auth,
        BuiltinModule::Storage,
        BuiltinModule::IO,
        BuiltinModule::File,
        BuiltinModule::JSON,
        BuiltinModule::CSV,
        BuiltinModule::YAML,
    ] {
        assert_eq!(Value::Module(m).to_string(), m.name());
        assert_eq!(Value::Module(m).inspect(), m.name());
        assert!(Value::Module(m).truthy());
        assert_eq!(Value::Module(m), Value::Module(m));
    }
}

#[test]
fn module_global_names_share_handlers_and_call_contracts() {
    for (module_call, global_call, expected) in [
        (
            "Firestore.set(\"users/a\", {n: 1}, merge: true)\nFirestore.get(\"users/a\")[\"n\"]",
            "set(\"users/a\", {n: 1}, merge: true)\nget(\"users/a\")[\"n\"]",
            Value::Int(1),
        ),
        (
            "Storage.upload(\"x\", bytes([1]), content_type: \"application/octet-stream\")\nStorage.download(\"x\")",
            "storage_upload(\"x\", bytes([1]), content_type: \"application/octet-stream\")\nstorage_download(\"x\")",
            Value::Bytes(vec![1].into()),
        ),
        (
            "Firestore.batch { Firestore.set(\"users/a\", {n: 1}) }\nFirestore.get(\"users/a\")[\"n\"]",
            "batch { set(\"users/a\", {n: 1}) }\nget(\"users/a\")[\"n\"]",
            Value::Int(1),
        ),
    ] {
        assert_eq!(
            run_script_with_services(module_call, Services::in_memory()).unwrap(),
            expected
        );
        assert_eq!(
            run_script_with_services(global_call, Services::in_memory()).unwrap(),
            expected
        );
    }

    let module_error = run_script_with_services(
        "Storage.upload(\"x\", bytes([1]), unknown: true)",
        Services::in_memory(),
    )
    .unwrap_err();
    let global_error = run_script_with_services(
        "storage_upload(\"x\", bytes([1]), unknown: true)",
        Services::in_memory(),
    )
    .unwrap_err();
    assert_eq!(module_error.to_string(), global_error.to_string());
}

#[test]
fn module_universal_methods_match_global_and_method_forms() {
    let modules = [
        "Firestore",
        "Auth",
        "Storage",
        "IO",
        "File",
        "JSON",
        "CSV",
        "YAML",
    ];
    for module in modules {
        for method in ["to_s", "inspect", "type_of"] {
            let method_form = format!("{module}.{method}()");
            let global_form = format!("{method}({module})");
            let method_result =
                run_script_with_services(&method_form, Services::in_memory()).unwrap();
            let global_result =
                run_script_with_services(&global_form, Services::in_memory()).unwrap();
            assert_eq!(
                method_result, global_result,
                "{method_form} and {global_form} must agree"
            );
        }
        assert_eq!(
            run_script_with_services(&format!("{module}.type_of()"), Services::in_memory())
                .unwrap(),
            Value::Str("Module".into())
        );
        assert_eq!(
            run_script_with_services(&format!("{module}.to_s()"), Services::in_memory()).unwrap(),
            Value::Str(module.into())
        );
        assert_eq!(
            run_script_with_services(&format!("{module}.inspect()"), Services::in_memory())
                .unwrap(),
            Value::Str(module.into())
        );
    }
}

#[test]
fn modules_report_unknown_methods_and_reject_modules_in_stored_values() {
    let err = run_script_with_services("Auth.unknown()", Services::in_memory()).unwrap_err();
    assert!(err
        .to_string()
        .contains("unknown module method: Auth.unknown"));

    let err = run_script_with_services("JSON.nope()", Services::in_memory()).unwrap_err();
    assert!(
        err.to_string().contains("unknown module method: JSON.nope"),
        "{err}"
    );

    for source in [
        "Firestore.set(\"users/a\", {m: Auth})",
        "Firestore.set(\"users/a\", {items: [Auth]})",
        "Firestore.set(\"users/a\", {m: Auth}, merge: true)",
        "Firestore.update(\"users/a\", {items: array_union([Auth])})",
        "Firestore.col(\"users\").where(\"x\", \"==\", Auth).get()",
    ] {
        assert!(
            run_script_with_services(source, Services::in_memory()).is_err(),
            "module value should not be persisted or used as a query operand: {source}"
        );
    }
}

#[test]
fn a_module_function_without_parentheses_is_called_without_arguments() {
    let run = |source: &str| {
        run_script_with_services(source, Services::in_memory()).map_err(|error| error.to_string())
    };
    for function in [
        "Auth.current_user",
        "Firestore.server_timestamp",
        "IO.File",
        "JSON.type_of",
        "Firestore.batch",
        "Auth.nope",
    ] {
        assert_eq!(run(function), run(&format!("{function}()")));
    }
    assert_eq!(
        run("Firestore.doc").unwrap_err(),
        "1:1: Firestore.doc is missing positional arguments: expected 1, got 0"
    );
}

#[test]
fn unavailable_module_service_is_typed_and_checked_before_arguments() {
    let err = run_script_with_services(
        "Auth.sign_up(Firestore.set(\"users/a\", {n: 1}), \"secret1\")",
        Services::empty(ProjectConfig::default()).with_firestore(InMemoryFirestore::default()),
    )
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<CapabilityError>().unwrap().service,
        ServiceId::Auth
    );

    let err = run_script_with_services(
        "Firestore.set(\"users/a\", {n: 1})",
        Services::empty(ProjectConfig::default())
            .with_auth(InMemoryAuth::default())
            .with_storage(InMemoryStorage::default()),
    )
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<CapabilityError>().unwrap().service,
        ServiceId::Firestore
    );
}

#[test]
fn receiver_call_contract_errors_evaluate_receiver_before_arguments() {
    let mut runtime = Runtime::from_services(Services::in_memory());
    let err = runtime
        .run(
            r#"
fn receiver() {
  Firestore.set("effects/receiver", {ran: true})
  [1]
}
fn argument() {
  Firestore.set("effects/argument", {ran: true})
  true
}
receiver().len(nope: argument())
"#,
        )
        .unwrap_err();
    assert!(err.to_string().contains("unknown keyword arguments: nope"));
    assert_eq!(
        runtime
            .run("Firestore.get(\"effects/receiver\")[\"ran\"]")
            .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        runtime.run("Firestore.get(\"effects/argument\")").unwrap(),
        Value::Nil
    );
}

#[test]
fn duplicate_keyword_validation_precedes_receiver_and_argument_evaluation() {
    let mut runtime = Runtime::from_services(Services::in_memory());
    let err = runtime
        .run(
            r#"
fn receiver() {
  Firestore.set("effects/receiver", {ran: true})
  [1]
}
fn argument() {
  Firestore.set("effects/argument", {ran: true})
  true
}
receiver().len(x: argument(), x: argument())
"#,
        )
        .unwrap_err();
    assert!(err.to_string().contains("duplicate keyword argument: x"));
    assert_eq!(
        runtime.run("Firestore.get(\"effects/receiver\")").unwrap(),
        Value::Nil
    );
    assert_eq!(
        runtime.run("Firestore.get(\"effects/argument\")").unwrap(),
        Value::Nil
    );
}

#[test]
fn a_block_that_does_not_fit_is_refused_before_the_arguments_are_evaluated() {
    let mut runtime = Runtime::from_services(Services::in_memory());
    for (call, expected) in [
        ("[1, 2].reduce(argument()) { |sum| sum }", "got 2"),
        ("[1, 2].reduce(argument())", "requires { ... } block"),
        (
            "[1, 2].slice(argument(), 1) { |n| n }",
            "does not take a block",
        ),
        (
            "batch { |b| argument() }",
            "batch block does not take parameters",
        ),
        (
            "Firestore.transaction { |tx| argument() }",
            "does not take parameters",
        ),
    ] {
        let script =
            format!("fn argument() {{ set(\"effects/argument\", {{ran: true}})\n0 }}\n{call}");
        let err = runtime.run(&script).unwrap_err().to_string();
        assert!(err.contains(expected), "{call}: {err}");
        let ran = runtime.run("get(\"effects/argument\")").unwrap();
        assert_eq!(ran, Value::Nil, "{call}");
    }
}

#[test]
fn execution_context_errors_precede_argument_side_effects() {
    for (block, refusal) in [
        (
            "Firestore.transaction { Storage.download(path()) }",
            "storage APIs are not allowed inside transaction",
        ),
        (
            "Firestore.batch { Firestore.get(path()) }",
            "get is not allowed inside batch",
        ),
        (
            "transaction { set(\"a/b\", {})\n get(path()) }",
            "get is not allowed after the first write in a transaction",
        ),
    ] {
        let mut runtime = Runtime::from_services(Services::in_memory());
        let path = "fn path() { Auth.sign_up(\"context@example.com\", \"secret1\")\n \"a/b\" }";
        let err = runtime.run(&format!("{path}\n{block}")).unwrap_err();
        assert!(err.to_string().contains(refusal), "{err}");
        assert_eq!(runtime.run("Auth.current_user()").unwrap(), Value::Nil);
    }
}

#[test]
fn staging_context_checks_do_not_block_map_key_access() {
    assert_eq!(
        run_script_with_services(
            "m = {transaction: 1, batch: 2}\nFirestore.transaction { m.transaction + m.batch }",
            Services::in_memory(),
        )
        .unwrap(),
        Value::Int(3)
    );
}
