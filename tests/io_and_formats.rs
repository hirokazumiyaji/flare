use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use flare::{
    run_script, run_script_with_services, run_script_with_services_and_limits, CapabilityError,
    InMemoryIo, ProjectConfig, RuntimeLimits, ServiceId, Services, Value,
};
use serde_json::json;

const FILE_READ_ALIASES: [&str; 5] = [
    "File.read",
    "IO.read",
    "IO.File.read",
    "file_read",
    "io_read",
];

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("flare_test_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn file_path(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }

    fn path_str(&self, rel: &str) -> String {
        self.file_path(rel).to_str().unwrap().to_string()
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn file_read_and_write_via_all_aliases() {
    let temp = TempDirGuard::new("aliases");
    let file1 = temp.path_str("io_file.txt");
    let file2 = temp.path_str("file_direct.txt");
    let file3 = temp.path_str("io_direct.txt");

    let script = format!(
        r#"
IO.File.write("{file1}", "hello from IO.File")
content1 = IO.File.read("{file1}")

File.write("{file2}", "hello from File")
content2 = File.read("{file2}")

IO.write("{file3}", "hello from IO")
content3 = IO.read("{file3}")

[content1, content2, content3]
"#
    );

    let res = run_script(&script).unwrap();
    assert_eq!(
        res,
        Value::from(vec![
            Value::Str("hello from IO.File".into()),
            Value::Str("hello from File".into()),
            Value::Str("hello from IO".into()),
        ])
    );
}

#[test]
fn file_read_binary_preserves_bytes_and_default_behavior_via_all_aliases() {
    for (data, automatic) in [
        (b"".as_slice(), Value::from("")),
        ("héllo\n".as_bytes(), Value::from("héllo\n")),
        (b"a\0b", Value::from("a\0b")),
        (&[0xff, 0x80], Value::Bytes(vec![0xff, 0x80].into())),
    ] {
        let io = InMemoryIo::new();
        io.insert("x", data);
        for alias in FILE_READ_ALIASES {
            for (option, expected) in [
                ("", automatic.clone()),
                (", false", automatic.clone()),
                (", binary: false", automatic.clone()),
                (", true", Value::Bytes(data.to_vec().into())),
                (", binary: true", Value::Bytes(data.to_vec().into())),
            ] {
                let script = format!(r#"{alias}("x"{option})"#);
                assert_eq!(
                    run_script_with_services(&script, Services::in_memory().with_io(io.clone()))
                        .unwrap(),
                    expected,
                    "{script}: {data:?}"
                );
            }
        }
    }
}

#[test]
fn file_read_binary_round_trips_through_in_memory_storage() {
    for data in [b"".as_slice(), "héllo\n".as_bytes(), b"a\0b", &[0xff, 0x80]] {
        let io = InMemoryIo::new();
        io.insert("input", data);
        let result = run_script_with_services(
            r#"
Storage.upload("backup", File.read("input", binary: true))
File.write("output", Storage.download("backup"))
File.read("output", binary: true)
"#,
            Services::in_memory().with_io(io.clone()),
        )
        .unwrap();
        assert_eq!(result, Value::Bytes(data.to_vec().into()));
        assert_eq!(io.get("output").unwrap(), data);
    }
}

#[test]
fn file_read_binary_validates_boolean_before_reading() {
    for alias in FILE_READ_ALIASES {
        for option in ["nil", "1", r#""true""#, "[]", "{}", "bytes([])"] {
            for argument in [format!(", {option}"), format!(", binary: {option}")] {
                let script = format!(r#"{alias}("missing"{argument})"#);
                let error = run_script_with_services(
                    &script,
                    Services::in_memory().with_io(InMemoryIo::new()),
                )
                .unwrap_err()
                .to_string();
                assert!(error.contains("binary must be bool"), "{script}: {error}");
            }
        }
        let error = run_script_with_services(
            &format!("{alias}(1, binary: true)"),
            Services::in_memory().with_io(InMemoryIo::new()),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("expected string"), "{alias}: {error}");
    }
}

#[test]
fn file_read_binary_rejects_invalid_calls_before_argument_side_effects() {
    for alias in FILE_READ_ALIASES {
        for (arguments, block, message) in [
            ("", "", "missing positional arguments"),
            (r#""x", true, false"#, "", "expected at most 2, got 3"),
            (
                r#""x", other: true"#,
                "",
                "unknown keyword arguments: other",
            ),
            (
                r#""x", true, binary: false"#,
                "",
                "duplicate argument binary",
            ),
            (
                r#""x", binary: true, binary: false"#,
                "",
                "duplicate keyword argument: binary",
            ),
            (r#""x", binary: true"#, " { nil }", "does not take a block"),
        ] {
            let io = InMemoryIo::new();
            let arguments = arguments.replace(r#""x""#, r#"File.write("side-effect", "x")"#);
            let script = format!("{alias}({arguments}){block}");
            let error =
                run_script_with_services(&script, Services::in_memory().with_io(io.clone()))
                    .unwrap_err()
                    .to_string();
            assert!(error.contains(message), "{script}: {error}");
            assert_eq!(io.get("side-effect"), None, "{script}");
        }
    }
}

#[test]
fn file_read_binary_requires_io_before_evaluating_arguments() {
    for alias in FILE_READ_ALIASES {
        let script =
            format!(r#"{alias}(raise("path evaluated"), binary: raise("option evaluated"))"#);
        let error = run_script_with_services(&script, Services::sandboxed()).unwrap_err();
        assert_eq!(
            error.downcast::<CapabilityError>().unwrap().service,
            ServiceId::IO
        );
    }
}

#[test]
fn file_read_binary_enforces_file_and_bytes_limits() {
    let io = InMemoryIo::new();
    io.insert("x", b"abcd");
    for alias in FILE_READ_ALIASES {
        let call = format!(r#"{alias}("x", binary: true)"#);
        assert_eq!(
            run_script_with_services_and_limits(
                &call,
                Services::in_memory().with_io(io.clone()),
                RuntimeLimits::default()
                    .with_max_file_io_bytes(4)
                    .with_max_bytes_size(4),
            )
            .unwrap(),
            Value::Bytes(b"abcd".to_vec().into()),
        );
        for (limits, message) in [
            (
                RuntimeLimits::default().with_max_file_io_bytes(3),
                "file size limit exceeded (max 3)",
            ),
            (
                RuntimeLimits::default().with_max_bytes_size(3),
                "bytes size limit exceeded (max 3)",
            ),
        ] {
            let error = run_script_with_services_and_limits(
                &format!("try {{ {call} }} rescue {{ \"rescued\" }}"),
                Services::in_memory().with_io(io.clone()),
                limits,
            )
            .unwrap_err();
            assert_uncatchable_budget(error, message);
        }
    }
}

#[test]
fn file_write_creates_nested_directories_and_overwrites() {
    let temp = TempDirGuard::new("nested_dir");
    let file = temp.path_str("a/b/c/nested.txt");

    let script = format!(
        r#"
File.write("{file}", "first content")
first = File.read("{file}")
File.write("{file}", "overwritten content")
second = File.read("{file}")
[first, second]
"#
    );

    let res = run_script(&script).unwrap();
    assert_eq!(
        res,
        Value::from(vec![
            Value::Str("first content".into()),
            Value::Str("overwritten content".into()),
        ])
    );
}

#[test]
fn file_write_is_atomic_and_creates_parent_directories() {
    let temp = TempDirGuard::new("atomic_write");
    let file = temp.path_str("nested/a/b/result.txt");
    let directory = temp.file_path("nested/a/b");

    let script = format!(
        r#"
written = File.write("{file}", "atomic content")
[written, File.read("{file}")]
"#
    );
    let res = run_script(&script).unwrap();
    assert_eq!(
        res,
        Value::from(vec![
            Value::Int("atomic content".len() as i64),
            Value::Str("atomic content".into()),
        ])
    );

    // Overwriting goes through rename-over-destination and must not leave a
    // temporary file behind.
    run_script(&format!("File.write(\"{file}\", \"replacement\")\n")).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "replacement");
    let entries: Vec<String> = fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["result.txt".to_string()]);
}

#[test]
fn file_read_missing_error_includes_path() {
    let temp = TempDirGuard::new("missing_read");
    let missing = temp.path_str("does-not-exist.txt");

    let err = run_script(&format!("File.read(\"{missing}\")")).unwrap_err();
    let message = err.to_string();
    assert!(
        message.contains(&format!("{missing}: ")),
        "read error must name the path: {message}"
    );

    // The direct trait call keeps the original io::Error kind.
    use flare::Io;
    let err = flare::StdIo
        .read(std::path::Path::new(&missing), None)
        .unwrap_err();
    let io_err = err
        .downcast::<std::io::Error>()
        .expect("StdIo::read returns std::io::Error");
    assert_eq!(io_err.kind(), std::io::ErrorKind::NotFound);
    assert!(
        io_err.to_string().starts_with(&format!("{missing}: ")),
        "io error must name the path: {io_err}"
    );
}

#[test]
fn file_write_directory_target_failure_removes_temporary_file() {
    let temp = TempDirGuard::new("write_directory");
    let directory = temp.file_path("destination_dir");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("keep.txt"), "keep").unwrap();

    // Replacing a directory with a file fails at the non-truncating access
    // check (or the rename); no temporary file may be left behind.
    let err = run_script(&format!(
        "File.write(\"{}\", \"x\")",
        directory.to_str().unwrap()
    ))
    .unwrap_err();
    assert!(
        err.to_string().contains(directory.to_str().unwrap()),
        "write error must name the path: {err}"
    );

    let entries: Vec<String> = fs::read_dir(&temp.path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["destination_dir".to_string()]);
    assert_eq!(
        fs::read_to_string(directory.join("keep.txt")).unwrap(),
        "keep"
    );
}

#[cfg(unix)]
#[test]
fn file_write_preserves_existing_destination_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDirGuard::new("permissions");
    let file = temp.file_path("private.txt");
    fs::write(&file, "old content").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

    run_script(&format!(
        "File.write(\"{}\", \"new content\")",
        file.display()
    ))
    .unwrap();

    assert_eq!(fs::read_to_string(&file).unwrap(), "new content");
    let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "destination permissions changed to {mode:o}");
}

#[cfg(unix)]
#[test]
fn file_write_rejects_read_only_destination() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDirGuard::new("read_only_destination");
    let file = temp.file_path("readonly.txt");
    fs::write(&file, "protected content").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();

    // Rename only needs directory write permission, so this guards against
    // replacing a file the process cannot write. Skip when running privileged
    // enough to write a 0400 file (e.g. root).
    if std::fs::OpenOptions::new().write(true).open(&file).is_ok() {
        eprintln!("skip: process can write a 0400 file");
        return;
    }

    let err = run_script(&format!(
        "File.write(\"{}\", \"new content\")",
        file.display()
    ))
    .unwrap_err();
    let message = err.to_string();
    assert!(
        message.contains(&format!("{}: ", file.display())),
        "write error must name the path: {message}"
    );
    assert!(
        message.contains("Permission denied"),
        "expected a permission error: {message}"
    );

    assert_eq!(fs::read_to_string(&file).unwrap(), "protected content");
    let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o400, "destination mode changed to {mode:o}");

    let mut entries: Vec<String> = fs::read_dir(&temp.path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, vec!["readonly.txt"]);
}

#[cfg(unix)]
#[test]
fn file_write_follows_symlink_destination() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let temp = TempDirGuard::new("symlink_write");
    let target = temp.file_path("target.txt");
    fs::write(&target, "old content").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let link = temp.file_path("link.txt");
    symlink("target.txt", &link).unwrap();

    run_script(&format!(
        "File.write(\"{}\", \"new content\")",
        link.display()
    ))
    .unwrap();

    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the destination symlink was replaced by a regular file"
    );
    assert_eq!(
        fs::read_link(&link).unwrap(),
        std::path::PathBuf::from("target.txt")
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "new content");
    let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "target permissions changed to {mode:o}");

    let mut entries: Vec<String> = fs::read_dir(&temp.path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, vec!["link.txt", "target.txt"]);
}

#[cfg(unix)]
#[test]
fn file_write_through_dangling_symlink_creates_target() {
    use std::os::unix::fs::symlink;

    let temp = TempDirGuard::new("dangling_symlink_write");
    let target = temp.file_path("created.txt");
    let link = temp.file_path("link.txt");
    symlink("created.txt", &link).unwrap();

    run_script(&format!(
        "File.write(\"{}\", \"new content\")",
        link.display()
    ))
    .unwrap();

    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the dangling symlink was replaced by a regular file"
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "new content");
    let mut entries: Vec<String> = fs::read_dir(&temp.path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, vec!["created.txt", "link.txt"]);
}

#[test]
fn file_read_and_write_binary_bytes() {
    let temp = TempDirGuard::new("binary");
    let file = temp.path_str("binary.bin");

    let script = format!(
        r#"
bytes_written = File.write("{file}", bytes([0, 255, 128, 65]))
read_bytes = File.read("{file}")
[bytes_written, read_bytes]
"#
    );

    let res = run_script(&script).unwrap();
    assert_eq!(
        res,
        Value::from(vec![
            Value::Int(4),
            Value::Bytes(vec![0, 255, 128, 65].into()),
        ])
    );
}

#[test]
fn unavailable_io_mode_denies_file_access() {
    let temp = TempDirGuard::new("unavailable");
    let file = temp.path_str("test.txt");

    let services = Services::empty(ProjectConfig::default());
    let err = run_script_with_services(&format!("File.read(\"{file}\")"), services).unwrap_err();
    let cap = err.downcast::<CapabilityError>().unwrap();
    assert_eq!(cap.service, ServiceId::IO);

    let services = Services::empty(ProjectConfig::default());
    let err = run_script_with_services(&format!("File.write(\"{file}\", \"data\")"), services)
        .unwrap_err();
    let cap = err.downcast::<CapabilityError>().unwrap();
    assert_eq!(cap.service, ServiceId::IO);

    let services = Services::empty(ProjectConfig::default());
    let err = run_script_with_services(&format!("IO.File.read(\"{file}\")"), services).unwrap_err();
    let cap = err.downcast::<CapabilityError>().unwrap();
    assert_eq!(cap.service, ServiceId::IO);
}

#[test]
fn in_memory_io_supports_custom_mock_filesystem() {
    let mem_io = InMemoryIo::new();
    mem_io.insert("/mock/data.json", r#"{"status": "ok"}"#);

    let services = Services::in_memory().with_io(mem_io.clone());
    let script = r#"
content = File.read("/mock/data.json")
parsed = JSON.parse(content)
File.write("/mock/output.txt", "result: " + parsed["status"])
"#;
    run_script_with_services(script, services).unwrap();

    let output = mem_io.get("/mock/output.txt").unwrap();
    assert_eq!(String::from_utf8(output).unwrap(), "result: ok");
}

#[test]
fn independent_in_memory_io_isolates_script_side_effects() {
    let script = r#"
File.write("out.txt", "from-run")
File.read("fixture.txt")
"#;

    let run = || {
        let io = InMemoryIo::new();
        io.insert("fixture.txt", "hello from fixture");
        let services = Services::in_memory().with_io(io.clone());
        let value = run_script_with_services(script, services).unwrap();
        (value, io.get("out.txt"), io.get("fixture.txt"))
    };

    let (first_value, first_out, first_fixture) = run();
    let (second_value, second_out, second_fixture) = run();

    assert_eq!(first_value, Value::Str("hello from fixture".into()));
    assert_eq!(second_value, first_value);
    assert_eq!(first_out.as_deref(), Some(b"from-run".as_slice()));
    assert_eq!(second_out, first_out);
    assert_eq!(
        first_fixture.as_deref(),
        Some(b"hello from fixture".as_slice())
    );
    assert_eq!(second_fixture, first_fixture);
}

#[test]
fn file_read_not_found_with_budget_lookalike_path_is_rescuable() {
    // Before the budget error was typed, a path containing "resource limit
    // exceeded" turned a plain not-found error into an uncatchable budget
    // breach.
    let script = r#"
try { File.read("resource limit exceeded.txt") } rescue |e| { e["kind"] }
"#;
    assert_eq!(run_script(script).unwrap(), Value::Str("Runtime".into()));

    let plain = r#"
try { File.read("nope.txt") } rescue |e| { e["kind"] }
"#;
    assert_eq!(run_script(plain).unwrap(), Value::Str("Runtime".into()));
}

#[test]
fn max_file_io_bytes_budget_enforced() {
    let temp = TempDirGuard::new("budget");
    let file = temp.path_str("oversized.txt");
    fs::write(&file, "123456789012345").unwrap(); // 15 bytes

    let limits = RuntimeLimits::default().with_max_file_io_bytes(10); // 10 byte limit

    let err = run_script_with_services_and_limits(
        &format!("File.read(\"{file}\")"),
        Services::in_memory(),
        limits,
    )
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("file size limit exceeded (max 10)"));

    let err = run_script_with_services_and_limits(
        &format!("File.write(\"{file}\", \"12345678901\")"),
        Services::in_memory(),
        limits,
    )
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("file size limit exceeded (max 10)"));
    // The budget must be enforced before any filesystem mutation.
    assert_eq!(fs::read_to_string(&file).unwrap(), "123456789012345");

    // Direct trait call tests
    let mut std_io = flare::StdIo;
    use flare::Io;
    let err = std_io
        .write(std::path::Path::new(&file), b"12345678901", Some(10))
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("file size limit exceeded (max 10)"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "123456789012345");
}

#[test]
fn json_parse_and_generate_round_trip() {
    let script = r#"
json_str = "{\"name\": \"Alice\", \"age\": 30, \"active\": true, \"tags\": [\"admin\", \"dev\"], \"meta\": null}"
obj = JSON.parse(json_str)

generated = JSON.generate(obj)
re_parsed = JSON.parse(generated)

[
  obj["name"],
  obj["age"],
  obj["active"],
  obj["tags"],
  obj["meta"],
  re_parsed["name"],
  re_parsed["age"]
]
"#;

    let res = run_script(script).unwrap();
    assert_eq!(
        res,
        Value::from(vec![
            Value::Str("Alice".into()),
            Value::Int(30),
            Value::Bool(true),
            Value::from(vec![Value::Str("admin".into()), Value::Str("dev".into())]),
            Value::Nil,
            Value::Str("Alice".into()),
            Value::Int(30),
        ])
    );
}

#[test]
fn json_parse_rejects_float_and_out_of_range_numbers() {
    let float = "is not an integer (Float is unsupported)";
    let range = "is out of range for Int";
    for (number, reported, reason) in [
        ("1.5", "1.5", float),
        // serde_json normalizes exponent spelling while keeping integer
        // digits exact.
        ("1e3", "1e+3", float),
        ("9223372036854775808", "9223372036854775808", range),
        ("-9223372036854775809", "-9223372036854775809", range),
        ("18446744073709551616", "18446744073709551616", range),
    ] {
        let err = run_script(&format!(r#"JSON.parse("{number}")"#));
        let column = number.len();
        assert_eq!(
            err.unwrap_err().to_string(),
            format!("1:1: JSON.parse error: number {reported} {reason} at line 1 column {column}"),
        );
    }

    // Numbers nested in collections fail at parse time, so `type_of` can no
    // longer observe an Opaque value produced by a codec.
    let err = run_script(r#"JSON.parse("[1.5, 2]")[0].type_of()"#)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("JSON.parse error: number 1.5 is not an integer"),
        "expected the codec error to win over the method call, got: {err}"
    );
    assert!(!err.contains("Opaque"), "codec produced Opaque: {err}");
}

#[test]
fn json_parse_accepts_leading_utf8_bom() {
    // U+FEFF written literally so the source file itself stays BOM-free.
    let script = "JSON.parse(\"\u{feff}{\\\"a\\\":1}\")";
    let res = run_script(script).unwrap();
    let Value::Map(m) = res else { panic!() };
    assert_eq!(m.get("a"), Some(&Value::Int(1)));

    let double = "JSON.parse(\"\u{feff}\u{feff}{\\\"a\\\":1}\")";
    let err = run_script(double).unwrap_err().to_string();
    assert!(
        err.starts_with("1:1: JSON.parse error:"),
        "only the first BOM is stripped: {err}"
    );
}

/// The column counts characters, as it does in a script.
#[test]
fn parse_errors_name_the_place_in_the_document() {
    let float = "number 1.5 is not an integer (Float is unsupported)";
    for (format, text, error) in [
        ("JSON", "", "EOF while parsing a value at line 1 column 0"),
        ("JSON", "[\n1,\n]", "trailing comma at line 3 column 1"),
        (
            "JSON",
            "[\n \"\u{65e5}\u{672c}\", 1.5]",
            &format!("{float} at line 2 column 10"),
        ),
        (
            "YAML",
            "- \u{65e5}\u{672c}\n- [\u{65e5}, 1.5]",
            &format!("{float} at line 2 column 7"),
        ),
        (
            "YAML",
            "a:\n  - b: *c",
            "while parsing node, found unknown anchor at line 2 column 8",
        ),
    ] {
        let io = InMemoryIo::new();
        io.insert("text", text);
        let script = format!("{format}.parse(File.read(\"text\"))");
        let result = run_script_with_services(&script, Services::in_memory().with_io(io));
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("1:1: {format}.parse error: {error}"),
        );
    }
}

#[test]
fn json_parse_rejects_duplicate_map_keys_at_any_depth() {
    let flat = run_script(r#"JSON.parse("{\"a\":1,\"a\":2}")"#)
        .unwrap_err()
        .to_string();
    assert_eq!(
        flat,
        "1:1: JSON.parse error: duplicate map key \"a\" at line 1 column 10"
    );

    let nested = run_script(r#"JSON.parse("{\"outer\":{\"a\":1,\"a\":2}}")"#)
        .unwrap_err()
        .to_string();
    assert_eq!(
        nested,
        "1:1: JSON.parse error: duplicate map key \"a\" at line 1 column 19"
    );

    // A unique-keyed object is unaffected, including the arbitrary-precision
    // number fast path.
    let ok = run_script(r#"JSON.parse("{\"a\":1,\"b\":2,\"c\":3}")"#).unwrap();
    let Value::Map(m) = ok else { panic!() };
    assert_eq!(m.len(), 3);
}

/// #551: serde_json delivers `-0` on another path than `0`.
#[test]
fn json_parse_zero_and_negative_zero_consume_identical_budgets() {
    fn result_as_string(r: Result<Value, Box<dyn std::error::Error>>) -> String {
        match r {
            Ok(v) => format!("ok:{v:?}"),
            Err(e) => format!("err:{e}"),
        }
    }
    // The string argument counts as value bytes too, hence the padding.
    let pairs = [
        (r#"JSON.parse("[ 0]")"#, r#"JSON.parse("[-0]")"#),
        (r#"JSON.parse("[[ 0]]")"#, r#"JSON.parse("[[-0]]")"#),
        (r#"JSON.parse("{\"a\": 0}")"#, r#"JSON.parse("{\"a\":-0}")"#),
    ];
    for (bare_src, neg_src) in pairs {
        for budget in 0..=40 {
            for (axis, make) in [
                (
                    "max_value_nodes",
                    (|n: usize| RuntimeLimits::default().with_max_value_nodes(n))
                        as fn(usize) -> RuntimeLimits,
                ),
                (
                    "max_value_bytes",
                    (|n: usize| RuntimeLimits::default().with_max_value_bytes(n))
                        as fn(usize) -> RuntimeLimits,
                ),
                (
                    "max_value_depth",
                    (|n: usize| RuntimeLimits::default().with_max_value_depth(n))
                        as fn(usize) -> RuntimeLimits,
                ),
            ] {
                let limits = make(budget);
                let bare = result_as_string(run_script_with_services_and_limits(
                    bare_src,
                    Services::in_memory(),
                    limits,
                ));
                let neg = result_as_string(run_script_with_services_and_limits(
                    neg_src,
                    Services::in_memory(),
                    limits,
                ));
                assert_eq!(
                    bare, neg,
                    "{bare_src} vs {neg_src} diverge at {axis}={budget}",
                );
            }
        }
    }
}

/// #556: serde_json marks wrapped numbers with this key, but a document may
/// contain it as well.
#[test]
fn json_parse_treats_number_token_keys_as_user_data() {
    let tag_as_map = [
        r#"JSON.parse("{\"$serde_json::private::Number\":\"-0\"}")"#,
        r#"JSON.parse("{\"$serde_json::private::Number\":\"1.5\"}")"#,
        r#"JSON.parse("{\"$serde_json::private::Number\":\"1e5\"}")"#,
        r#"JSON.parse("{\"$serde_json::private::Number\":\"99999999999999999999\"}")"#,
        r#"JSON.parse("{\"$serde_json::private::Number\":123}")"#,
        r#"JSON.parse("{\"$serde_json::private::Number\":null}")"#,
        r#"JSON.parse("{\"$serde_json::private::Number\":true}")"#,
        r#"JSON.parse("{\"$serde_json::private::Number\":[1,2,3]}")"#,
        r#"JSON.parse("{\"$serde_json::private::Number\":{}}")"#,
    ];
    for script in tag_as_map {
        let v = run_script(script).unwrap_or_else(|e| panic!("{script}: {e}"));
        assert!(
            matches!(v, Value::Map(_)),
            "{script} must deserialize as a Map, got {v:?}",
        );
    }

    // Round-tripping `JSON.generate` preserves the token-as-key shape.
    for raw in [
        r#"{"$serde_json::private::Number":"-0"}"#,
        r#"{"$serde_json::private::Number":"1.5"}"#,
        r#"{"$serde_json::private::Number":"99999999999999999999"}"#,
    ] {
        let literal = serde_json::to_string(raw).unwrap();
        let out = run_script(&format!("JSON.generate(JSON.parse({literal}))")).unwrap();
        assert_eq!(out, Value::from(raw));
    }

    // Numbers at the root and in arrays still decode to `Int`.
    assert_eq!(run_script(r#"JSON.parse("-0")"#).unwrap(), Value::Int(0));
    assert_eq!(run_script(r#"JSON.parse("42")"#).unwrap(), Value::Int(42));
    assert_eq!(run_script(r#"JSON.parse("-42")"#).unwrap(), Value::Int(-42));

    // Out-of-range and float-form rejections still carry the raw digits.
    let err = run_script(r#"JSON.parse("1e1000")"#)
        .unwrap_err()
        .to_string();
    assert!(err.contains("number 1e+1000 is not an integer"));
    let err = run_script(r#"JSON.parse("18446744073709551616")"#)
        .unwrap_err()
        .to_string();
    assert!(err.contains("number 18446744073709551616 is out of range for Int"));
}

/// Fails if a serde_json update delivers the digits of wrapped numbers
/// elsewhere than to `visit_string`; they would then parse as a map.
#[test]
fn json_parse_number_token_arrives_via_visit_string() {
    let err = run_script(r#"JSON.parse("1.5")"#).unwrap_err().to_string();
    assert!(
        err.contains("JSON.parse error: number 1.5 is not an integer"),
        "{err}"
    );
}

/// #557: a parse error quotes the input, which may read like a limit.
#[test]
fn codec_parse_error_classification_does_not_depend_on_user_input() {
    let script_for_json = |raw: &str| {
        let literal = serde_json::to_string(raw).unwrap();
        format!("try {{ JSON.parse({literal}) }} rescue |e| {{ e[\"kind\"] }}")
    };
    let script_for_yaml = |raw: &str| {
        let literal = serde_json::to_string(raw).unwrap();
        format!("try {{ YAML.parse({literal}) }} rescue |e| {{ e[\"kind\"] }}")
    };

    for key in [
        "resource limit exceeded",
        "value byte limit exceeded",
        "value node limit exceeded (max 100)",
    ] {
        let doc = format!("{{\"{key}\":1,\"{key}\":2}}");
        let out = run_script(&script_for_json(&doc)).unwrap();
        assert!(
            matches!(&out, Value::Str(s) if s == "Runtime"),
            "JSON dup key `{key}` must stay Runtime, got {out:?}",
        );

        let doc_y = format!("{key}: 1\n{key}: 2\n");
        let out = run_script(&script_for_yaml(&doc_y)).unwrap();
        assert!(
            matches!(&out, Value::Str(s) if s == "Runtime"),
            "YAML dup key `{key}` must stay Runtime, got {out:?}",
        );
    }

    let out = run_script(&script_for_json("{\"resource limit exceeded\":1.5}")).unwrap();
    assert!(
        matches!(&out, Value::Str(s) if s == "Runtime"),
        "float rejection must stay Runtime, got {out:?}",
    );

    // Real budget breaches stay uncatchable.
    let limits = RuntimeLimits::default().with_max_value_nodes(1);
    let err = run_script_with_services_and_limits(
        "try { JSON.parse(\"[1,2,3,4,5]\") } rescue |e| { e[\"kind\"] }",
        Services::in_memory(),
        limits,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("value node limit exceeded (max 1)"),
        "actual budget breaches bypass rescue: {err}",
    );
}

/// The limit is reported through the error types of serde and csv, and must
/// stay uncatchable (#557).
#[test]
fn codec_generate_size_limits_are_uncatchable_budget_errors() {
    let limits_small = RuntimeLimits::default().with_max_string_bytes(32);
    let items = r#"["aaaa","bbbb","cccc","dddd","eeee","ffff","gggg","hhhh","iiii"]"#;

    let err = run_script_with_services_and_limits(
        &format!("try {{ JSON.generate({items}) }} rescue |e| {{ e[\"kind\"] }}"),
        Services::in_memory(),
        limits_small,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("string size limit exceeded (max 32)"),
        "JSON.generate overflow must bypass rescue: {err}",
    );

    let err = run_script_with_services_and_limits(
        &format!("try {{ YAML.generate({items}) }} rescue |e| {{ e[\"kind\"] }}"),
        Services::in_memory(),
        limits_small,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("string size limit exceeded (max 32)"),
        "YAML.generate overflow must bypass rescue: {err}",
    );

    // Output this short is only written, and refused, when the writer closes.
    let rows = r#"[["aaaa","bbbb","cccc"],["dddd","eeee","ffff"],["gggg","hhhh","iiii"]]"#;
    let err = run_script_with_services_and_limits(
        &format!("try {{ CSV.generate({rows}) }} rescue |e| {{ e[\"kind\"] }}"),
        Services::in_memory(),
        limits_small,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("string size limit exceeded (max 32)"),
        "CSV.generate overflow must bypass rescue: {err}",
    );
}

#[test]
fn json_generate_pretty_option() {
    let script = r#"
data = {b: 2, a: 1}
compact = JSON.generate(data)
pretty = JSON.generate(data, pretty: true)
[compact, pretty]
"#;
    let res = run_script(script).unwrap();
    let Value::Array(items) = res else { panic!() };
    let Value::Str(compact_str) = &items[0] else {
        panic!()
    };
    let Value::Str(pretty_str) = &items[1] else {
        panic!()
    };

    assert!(!compact_str.contains('\n'));
    assert!(pretty_str.contains('\n'));
    assert!(pretty_str.contains("  \"a\": 1"));
}

/// Streaming `Serialize` impl must reproduce the previous DOM-based output
/// byte-for-byte on representative values; otherwise downstream consumers
/// would see a silent format change.
#[test]
fn json_and_yaml_generate_outputs_are_byte_identical_to_the_previous_dom() {
    let cases: &[(&str, &str, &str)] = &[
        (
            r#"JSON.generate({"name": "a", "age": 1, "tags": ["x","y"]})"#,
            r#"{"age":1,"name":"a","tags":["x","y"]}"#,
            "flat scalar/array map",
        ),
        (
            r#"JSON.generate({"t": timestamp(1700000000), "r": doc("users/a")})"#,
            r#"{"r":"users/a","t":"2023-11-14T22:13:20+00:00"}"#,
            "Timestamp + DocRef",
        ),
        (
            "JSON.generate(bytes([0, 255, 128]))",
            "[0,255,128]",
            "Bytes become an integer array (compat)",
        ),
        (
            r#"JSON.generate([col("a"), col_group("b"), array_union([1]), array_remove([2])])"#,
            r#"["a","b",[1],[2]]"#,
            "references + array transforms",
        ),
        (
            r#"JSON.generate(auth_sign_up("a@example.com", "password"))"#,
            r#"{"disabled":false,"email":"a@example.com","emailVerified":false,"uid":"in-memory-user-1"}"#,
            "AuthSession",
        ),
        (
            r#"JSON.generate({"nested": {"m": {"k": [1,2]}, "n": nil}})"#,
            r#"{"nested":{"m":{"k":[1,2]},"n":null}}"#,
            "nested containers + nil",
        ),
        (
            r#"YAML.generate({"name": "a", "age": 1, "tags": ["x","z"]})"#,
            "age: 1\nname: a\ntags:\n- x\n- z\n",
            "YAML flat map",
        ),
        (
            r#"YAML.generate({"t": timestamp(1700000000), "r": doc("users/a")})"#,
            "r: users/a\nt: 2023-11-14T22:13:20+00:00\n",
            "YAML Timestamp + DocRef",
        ),
        (
            r#"YAML.generate({"s": auth_sign_up("a@example.com", "password")})"#,
            "s:\n  disabled: false\n  email: a@example.com\n  emailVerified: false\n  uid: in-memory-user-1\n",
            "YAML AuthSession in a map",
        ),
        (
            "YAML.generate(bytes([0, 255, 128]))",
            "- 0\n- 255\n- 128\n",
            "YAML Bytes become an integer sequence",
        ),
        (
            r#"YAML.generate({"nested": {"m": {"k": [1,2]}, "o": nil}})"#,
            "nested:\n  m:\n    k:\n    - 1\n    - 2\n  o: null\n",
            "YAML nested containers + null",
        ),
        (
            r#"YAML.generate({"b": bytes([0, 255]), "e": bytes([]), "l": [], "m": {}})"#,
            "b:\n- 0\n- 255\ne: []\nl: []\nm: {}\n",
            "YAML Bytes and empty containers in a map",
        ),
    ];
    for (script, expected, label) in cases {
        let res = run_script(script).unwrap();
        let Value::Str(actual) = res else {
            panic!("{label}: expected a string, got: {res:?}");
        };
        assert_eq!(&actual, expected, "{label}: output drifted");
    }
}

fn yaml_generate(value: serde_json::Value) -> String {
    let io = InMemoryIo::new();
    io.insert("value", value.to_string());
    let script = "YAML.generate(JSON.parse(File.read(\"value\")))";
    let text = run_script_with_services(script, Services::in_memory().with_io(io)).unwrap();
    let Value::Str(text) = text else {
        panic!("{text:?}");
    };
    text.to_string()
}

/// Exported files are compared between versions, so the style has to stay.
#[test]
fn yaml_generate_quotes_a_string_only_where_a_reader_needs_it() {
    for (string, expected) in [
        ("plain text", "plain text"),
        ("it's \"é\" 😀", "it's \"é\" 😀"),
        ("a:b#c,[d]", "a:b#c,[d]"),
        ("-a", "-a"),
        ("?a", "?a"),
        ("no way", "no way"),
        ("-true", "-true"),
        ("_1", "_1"),
        ("0abc", "0abc"),
        ("1.2.3", "1.2.3"),
        ("10:30am", "10:30am"),
        ("2026-12", "2026-12"),
        ("2026-12-26 a", "2026-12-26 a"),
        ("090-1234-5678", "090-1234-5678"),
        ("", "''"),
        (" a", "' a'"),
        ("a ", "'a '"),
        ("a:", "'a:'"),
        ("a: b", "'a: b'"),
        ("a #b", "'a #b'"),
        ("-", "'-'"),
        ("- a", "'- a'"),
        ("? a", "'? a'"),
        ("---a", "'---a'"),
        ("'a", "'''a'"),
        ("null", "'null'"),
        ("true", "'true'"),
        ("-1", "'-1'"),
        ("0x1F", "'0x1F'"),
        ("1.5", "'1.5'"),
        ("1e999", "'1e999'"),
        ("017", "'017'"),
        ("<<", "'<<'"),
        // Readers of YAML 1.1 take these for something else, or fail.
        ("=", "'='"),
        ("y", "'y'"),
        ("No", "'No'"),
        ("yes", "'yes'"),
        ("1_000", "'1_000'"),
        ("-0_7", "'-0_7'"),
        ("0x_", "'0x_'"),
        ("+1_0.5", "'+1_0.5'"),
        ("12:30", "'12:30'"),
        ("2026-12-26", "'2026-12-26'"),
        ("2026-1-2", "'2026-1-2'"),
        (
            "2026-02-30T1:00:00.5 +09:00",
            "'2026-02-30T1:00:00.5 +09:00'",
        ),
        // The reader of Ruby does, too.
        ("nULL", "'nULL'"),
        (".iNF", "'.iNF'"),
        ("1,000", "'1,000'"),
        (":a", "':a'"),
        ("a\tb", r#""a\tb""#),
        ("\u{1}\"\\\r", r#""\x01\"\\\r""#),
        ("a\u{2028}b", r#""a\Lb""#),
        ("\u{85}\u{2029}\u{feff}\u{ffff}", r#""\N\P\uFEFF\uFFFF""#),
        ("a\nb", "|-\n  a\n  b"),
        ("a\n\n b\n", "|\n  a\n\n   b"),
        ("a\n\n", "|+\n  a\n"),
        ("\n", "|2+\n"),
        (" a\nb", "|2-\n   a\n  b"),
        ("a \nb", r#""a \nb""#),
        ("a\nb ", r#""a\nb ""#),
    ] {
        assert_eq!(yaml_generate(string.into()), format!("{expected}\n"));
    }
    for indicator in ",[]{}#&*!|>'\"%@`".chars() {
        let text = yaml_generate(format!("{indicator}a").into());
        assert!(text.starts_with('\''), "{text}");
    }
}

/// A reader of YAML 1.1 takes the first for a time, and the second for a string.
#[test]
fn yaml_generate_tells_a_timestamp_from_its_text() {
    let text = run_script("t = timestamp(0)\nYAML.generate([t, t.to_rfc3339()])").unwrap();
    let expected = "- 1970-01-01T00:00:00+00:00\n- '1970-01-01T00:00:00+00:00'\n";
    assert_eq!(text, Value::from(expected));
}

#[test]
fn yaml_generate_nests_in_block_style() {
    let short = "k".repeat(128);
    let long = "é".repeat(65);
    let value = json!({
        "empty": [[], {}],
        "items": [1, [2, [3]], {"a": 4, "b": [5], "c": {"d": null}}],
        "names": {(short.as_str()): 1, (long.as_str()): 2},
        "nested": {"a": {"b": {"x\ny": 1}}},
        "x\ny": [1, 2],
        "x\rz": {"a": 1, "b": [true]},
    });
    let expected = format!(
        r#"empty:
- []
- {{}}
items:
- 1
- - 2
  - - 3
- a: 4
  b:
  - 5
  c:
    d: null
names:
  {short}: 1
  ? {long}
  : 2
nested:
  a:
    b:
      ? |-
        x
        y
      : 1
? |-
  x
  y
: - 1
  - 2
? "x\rz"
: a: 1
  b:
  - true
"#
    );
    assert_eq!(yaml_generate(value), expected);
}

/// Over-budget `JSON.generate` / `YAML.generate` on a Bytes payload must
/// report an uncatchable BudgetError (`string size limit exceeded`), so
/// `try/rescue` can neither swallow it nor observe a partial string.
#[test]
fn json_and_yaml_generate_bytes_fail_with_budget_error() {
    let limits = RuntimeLimits::default().with_max_string_bytes(32);
    let script = r#"
b = bytes("hello world, this is more than 32 bytes")
JSON.generate(b)
"#;
    let err = run_script_with_services_and_limits(script, Services::in_memory(), limits)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("string size limit exceeded"),
        "expected BudgetError for JSON.generate, got: {err}"
    );

    let script_yaml = r#"
b = bytes("hello world, this is more than 32 bytes")
YAML.generate(b)
"#;
    let err = run_script_with_services_and_limits(script_yaml, Services::in_memory(), limits)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("string size limit exceeded"),
        "expected BudgetError for YAML.generate, got: {err}"
    );
}

#[test]
fn csv_parse_with_and_without_headers() {
    let script = r#"
csv_text = "id,name,role\n1,Alice,Engineer\n2,Bob,Designer\n"

with_headers = CSV.parse(csv_text, headers: true)
without_headers = CSV.parse(csv_text)

[
  with_headers.len(),
  with_headers[0]["name"],
  with_headers[0]["role"],
  with_headers[1]["name"],
  without_headers.len(),
  without_headers[0][0],
  without_headers[1][1]
]
"#;

    let res = run_script(script).unwrap();
    assert_eq!(
        res,
        Value::from(vec![
            Value::Int(2),
            Value::Str("Alice".into()),
            Value::Str("Engineer".into()),
            Value::Str("Bob".into()),
            Value::Int(3), // header row + 2 data rows
            Value::Str("id".into()),
            Value::Str("Alice".into()),
        ])
    );
}

#[test]
fn csv_parse_rejects_duplicate_headers() {
    let err = run_script(r#"CSV.parse("name,name\nAda,Bob", headers: true)"#).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("duplicate header key") && msg.contains("name"),
        "expected duplicate header error, got: {msg}"
    );
}

#[test]
fn csv_parse_headerless_keeps_duplicate_values() {
    let res = run_script(r#"CSV.parse("Ada,Ada\nBob,Bob")"#).unwrap();
    assert_eq!(
        res,
        Value::from(vec![
            Value::from(vec![Value::Str("Ada".into()), Value::Str("Ada".into())]),
            Value::from(vec![Value::Str("Bob".into()), Value::Str("Bob".into())]),
        ])
    );
}

#[test]
fn csv_generate_from_maps_and_arrays() {
    let script = r#"
maps = [
  {id: 1, name: "Alice"},
  {id: 2, name: "Bob"}
]
csv_from_maps = CSV.generate(maps)

arrays = [
  ["x", "y"],
  [10, 20]
]
csv_from_arrays = CSV.generate(arrays)

[csv_from_maps, csv_from_arrays]
"#;

    let res = run_script(script).unwrap();
    let Value::Array(items) = res else { panic!() };
    let Value::Str(maps_csv) = &items[0] else {
        panic!()
    };
    let Value::Str(arrays_csv) = &items[1] else {
        panic!()
    };

    assert!(maps_csv.contains("id,name") || maps_csv.contains("name,id"));
    assert!(maps_csv.contains("Alice"));
    assert!(maps_csv.contains("Bob"));

    assert_eq!(arrays_csv, "x,y\n10,20\n");
}

#[test]
fn csv_delimiter_reads_and_writes_quoted_fields_and_projected_headers() {
    let result = run_script(
        r#"
source = "﻿name;city;note\r\n\"A;B\";Kyoto;\"row 1\nrow 2\"\r\n"
rows = CSV.parse(source, delimiter: ";", headers: true)
tsv = CSV.generate(rows, headers: ["city", "name"], delimiter: "\t")
[rows[0].name, rows[0].note, tsv, csv_parse(tsv, true, delimiter: "\t")[0].city,
 csv_generate(rows, ["name", "city"], delimiter: ";"),
 CSV.generate([], delimiter: ";", headers: ["name", "city"])]
"#,
    )
    .unwrap();
    assert_eq!(
        result,
        Value::from(vec![
            Value::from("A;B"),
            Value::from("row 1\nrow 2"),
            Value::from("city\tname\nKyoto\tA;B\n"),
            Value::from("Kyoto"),
            Value::from("name;city\n\"A;B\";Kyoto\n"),
            Value::from("name;city\n"),
        ])
    );
}

#[test]
fn csv_delimiter_without_headers_keeps_array_rows_and_width_diagnostics() {
    let output = run_script(
        r#"
rows = [["x,y", "a\tb", "東京"], ["2", "", "3"]]
text = csv_generate(rows, delimiter: "\t")
[text, CSV.parse(text, delimiter: "\t") == rows]
"#,
    )
    .unwrap();
    assert_eq!(
        output,
        Value::from(vec![
            Value::from("x,y\t\"a\tb\"\t東京\n2\t\t3\n"),
            Value::Bool(true),
        ])
    );
    let err = run_script(r#"CSV.parse("a;b\r\n\"a\nb\";2\r3", headers: true, delimiter: ";")"#)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("record 3 (line 4): expected 2 fields, found 1"),
        "{err}"
    );
}

#[test]
fn csv_delimiter_rejects_invalid_bytes_and_argument_conflicts() {
    for delimiter in ["", "||", "💡", "\"", "\r", "\n", "\0"] {
        let escaped = delimiter.replace('"', "\\\"");
        for call in [r#"CSV.parse("x""#, "CSV.generate([]"] {
            let error = run_script(&format!(r#"{call}, delimiter: "{escaped}")"#)).unwrap_err();
            assert!(
                error.to_string().contains("invalid CSV delimiter"),
                "{error}"
            );
        }
    }
    for (script, expected) in [
        (r#"CSV.parse("a", delimiter: nil)"#, "invalid CSV delimiter"),
        (r#"csv_generate([], delimiter: 1)"#, "invalid CSV delimiter"),
        (
            r#"CSV.parse("a", true, headers: false, delimiter: ";")"#,
            "duplicate argument headers",
        ),
        (
            r#"CSV.parse("a", delimiter: ";", delimiter: "|")"#,
            "duplicate keyword",
        ),
        (
            r#"CSV.generate([], delimiter: ";", other: raise("late"))"#,
            "unknown keyword arguments: other",
        ),
        (
            r#"CSV.parse("a", true, ";")"#,
            "too many positional arguments",
        ),
    ] {
        let err = run_script(script).unwrap_err();
        assert!(err.to_string().contains(expected), "{script}: {err}");
    }
}

#[test]
fn csv_delimiter_respects_field_and_output_limits() {
    for (script, limits, message) in [
        (
            r#"CSV.parse("a;b;c;d;e", delimiter: ";")"#,
            RuntimeLimits::default().with_max_value_nodes(5),
            "value node limit exceeded",
        ),
        (
            r#"CSV.generate([["a;b", "c"]], delimiter: ";")"#,
            RuntimeLimits::default().with_max_string_bytes(6),
            "string size limit exceeded",
        ),
    ] {
        let source = format!("try {{ {script} }} rescue {{ \"rescued\" }}");
        let error = run_script_with_services_and_limits(&source, Services::in_memory(), limits)
            .unwrap_err();
        assert_uncatchable_budget(error, message);
    }
}

#[test]
fn csv_generate_explicit_headers_project_maps_in_order() {
    let script = r#"
CSV.generate([
  {name: "Ada", age: 37, details: {nested: [1]}, __name__: "users/a"},
  {name: "Bob", details: bytes([1])}
], headers: ["age", "name", "missing"])
"#;
    assert_eq!(
        run_script(script).unwrap(),
        Value::from("age,name,missing\n37,Ada,\n,Bob,\n")
    );
    assert_eq!(
        run_script(r#"CSV.generate([{a: 1}, {b: 2}])"#).unwrap(),
        Value::from("a,b\n1,\n,2\n")
    );
}

#[test]
fn csv_generate_explicit_headers_support_call_forms_and_empty_rows() {
    for call in [
        r#"CSV.generate([], headers: ["name", "age"])"#,
        r#"CSV.generate([], ["name", "age"])"#,
        r#"csv_generate([], headers: ["name", "age"])"#,
        r#"csv_generate([], ["name", "age"])"#,
    ] {
        assert_eq!(
            run_script(call).unwrap(),
            Value::from("name,age\n"),
            "{call}"
        );
    }
    assert_eq!(run_script("CSV.generate([])").unwrap(), Value::from(""));
    assert_eq!(
        run_script(r#"CSV.generate([{}], headers: ["name"])"#).unwrap(),
        Value::from("name\n\"\"\n")
    );
}

#[test]
fn csv_generate_explicit_headers_preserve_quoting_and_scalar_rules() {
    let script = r#"CSV.generate([
      {"a,b": "say \"hi\"\nnext", t: timestamp(0), r: doc("users/a"), b: true, n: nil}
    ], headers: ["a,b", "t", "r", "b", "n"])"#;
    assert_eq!(
        run_script(script).unwrap(),
        Value::from(
            "\"a,b\",t,r,b,n\n\"say \"\"hi\"\"\nnext\",1970-01-01T00:00:00+00:00,users/a,true,\n"
        )
    );
    for (cell, kind) in [("[1]", "Array"), ("{x: 1}", "Map"), ("bytes([1])", "Bytes")] {
        let script = format!(r#"CSV.generate([{{a: {cell}}}], headers: ["a"])"#);
        assert!(run_script(&script)
            .unwrap_err()
            .to_string()
            .contains(&format!("cannot convert {kind} to CSV")));
    }
}

#[test]
fn csv_generate_explicit_headers_reject_invalid_options_and_rows() {
    for option in [
        "nil",
        "false",
        "1",
        "\"a\"",
        "{}",
        "[]",
        "[1]",
        "[\"a\", nil]",
    ] {
        let script = format!("CSV.generate([], headers: {option})");
        assert!(
            run_script(&script)
                .unwrap_err()
                .to_string()
                .contains("headers must be a nonempty array of strings"),
            "{script}"
        );
    }
    for (call, message) in [
        (
            r#"CSV.generate([], headers: ["a", "a"])"#,
            "duplicate header key",
        ),
        (
            r#"CSV.generate([[1]], headers: ["a"])"#,
            "requires all elements to be maps",
        ),
        (
            r#"CSV.generate([{a: 1}, []], headers: ["a"])"#,
            "requires all elements to be maps",
        ),
        (
            r#"CSV.generate([1], headers: ["a"])"#,
            "requires all elements to be maps",
        ),
        (r#"CSV.generate(1, headers: ["a"])"#, "expects an array"),
        (
            r#"CSV.generate([], ["a"], headers: ["a"])"#,
            "duplicate argument headers",
        ),
        (
            r#"csv_generate([], ["a"], headers: ["a"])"#,
            "duplicate argument headers",
        ),
        (
            r#"CSV.generate([], headers: ["a"], headers: ["b"])"#,
            "duplicate keyword argument: headers",
        ),
        (
            r#"CSV.generate([], other: ["a"])"#,
            "unknown keyword arguments: other",
        ),
    ] {
        let error = run_script(call).unwrap_err().to_string();
        assert!(error.contains(message), "{call}: {error}");
    }
}

#[test]
fn csv_generate_explicit_headers_enforce_output_limits() {
    let names: Vec<_> = (0..2000).map(|i| format!("column{i}")).collect();
    let wide = format!(
        "CSV.generate([], headers: {})",
        serde_json::to_string(&names).unwrap()
    );
    let error = run_script_with_services_and_limits(
        &wide,
        Services::in_memory(),
        RuntimeLimits::default().with_max_string_bytes(100),
    )
    .unwrap_err();
    assert_uncatchable_budget(error, "string size limit exceeded (max 100)");
    for (call, max) in [
        (r#"CSV.generate([], headers: ["name"])"#, 4),
        (r#"CSV.generate([{a: "b"}], headers: ["a"])"#, 3),
    ] {
        let script = format!("try {{ {call} }} rescue {{ \"rescued\" }}");
        let error = run_script_with_services_and_limits(
            &script,
            Services::in_memory(),
            RuntimeLimits::default().with_max_string_bytes(max),
        )
        .unwrap_err();
        assert_uncatchable_budget(error, &format!("string size limit exceeded (max {max})"));
    }
    assert_eq!(
        run_script_with_services_and_limits(
            r#"CSV.generate([], headers: ["name"])"#,
            Services::in_memory(),
            RuntimeLimits::default().with_max_string_bytes(5)
        )
        .unwrap(),
        Value::from("name\n")
    );
}

#[test]
fn csv_generate_starts_each_record_with_only_its_own_fields() {
    let expected = "東京;\"a;b\";true;users/1;1\n;\"\"\"\";false;users;2\nx;;;events;3\n";
    for (rows, header) in [
        (
            r#"[["東京","a;b",true,doc("users/1"),1],[nil,"\"",false,col("users"),2],["x","",nil,col_group("events"),3]]"#,
            "",
        ),
        (
            r#"[{a:"東京",b:"a;b",c:true,d:doc("users/1"),e:1},{b:"\"",c:false,d:col("users"),e:2},{a:"x",d:col_group("events"),e:3}]"#,
            "a;b;c;d;e\n",
        ),
    ] {
        let script = format!(r#"CSV.generate({rows}, delimiter: ";")"#);
        assert_eq!(
            run_script(&script).unwrap(),
            Value::from(format!("{header}{expected}"))
        );
    }
}

#[test]
fn csv_generate_reports_an_invalid_cell_before_writing_the_record() {
    for row in ["[s, s, {}]", "{a: s, b: s, c: {}}"] {
        let script = format!("s = \"{}\"\nCSV.generate([{row}])", "x".repeat(6000));
        let err = run_script_with_services_and_limits(
            &script,
            Services::in_memory(),
            RuntimeLimits::default().with_max_string_bytes(6000),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("cannot convert Map to CSV"),
            "{err}"
        );
    }
}

#[test]
fn csv_generate_says_which_row_has_another_length() {
    for (rows, expected) in [
        (
            "[[1, 2], [3, 4], [5]]",
            "record 3: expected 2 fields, found 1",
        ),
        ("[[], [1]]", "record 2: expected 0 fields, found 1"),
    ] {
        let script = format!("try {{ CSV.generate({rows}) }} rescue |e| {{ e.message }}");
        let message = run_script(&script).unwrap();
        assert_eq!(
            message,
            Value::from(format!("CSV.generate error: {expected}"))
        );
    }
}

/// CSV cells must agree with JSON: Timestamp uses RFC 3339, DocRef uses its
/// path, and composite / binary cells raise `cannot convert <Type> to CSV`
/// instead of writing a Ruby-looking `inspect` representation.
#[test]
fn csv_generate_formats_scalar_cells_and_rejects_composite_cells() {
    // Array-row branch: Timestamp matches the JSON encoding.
    let script = r#"CSV.generate([[timestamp(1700000000), doc("users/a")]])"#;
    let res = run_script(script).unwrap();
    assert_eq!(res, Value::from("2023-11-14T22:13:20+00:00,users/a\n"));

    // Map-row branch: same rule for Timestamp / DocRef via the shared cell
    // converter, with Nil / missing keys emitting empty strings.
    let map_script = r#"
CSV.generate([
  {t: timestamp(1700000000), r: doc("users/a"), m: nil},
  {t: timestamp(0), r: doc("users/b")},
])
"#;
    let res = run_script(map_script).unwrap();
    let Value::Str(s) = res else { panic!() };
    assert_eq!(
        s,
        "m,r,t\n,users/a,2023-11-14T22:13:20+00:00\n,users/b,1970-01-01T00:00:00+00:00\n"
    );

    // Array-row branch: composite cells (Map, Array, Bytes) are rejected.
    for (script, type_name) in [
        (r#"CSV.generate([[{x: 1}]])"#, "Map"),
        (r#"CSV.generate([[[1, 2]]])"#, "Array"),
        (r#"CSV.generate([[bytes([0, 1])]])"#, "Bytes"),
    ] {
        let err = run_script(script).unwrap_err().to_string();
        assert!(
            err.contains(&format!("cannot convert {type_name} to CSV")),
            "expected cannot-convert error for {type_name}, got: {err}"
        );
    }

    // Map-row branch: same rejection for composite / binary cells.
    for (script, type_name) in [
        (r#"CSV.generate([{"a": [1,2]}])"#, "Array"),
        (r#"CSV.generate([{"a": {"x": 1}}])"#, "Map"),
        (r#"CSV.generate([{"a": bytes([0, 1])}])"#, "Bytes"),
    ] {
        let err = run_script(script).unwrap_err().to_string();
        assert!(
            err.contains(&format!("cannot convert {type_name} to CSV")),
            "expected cannot-convert error for {type_name}, got: {err}"
        );
    }
}

#[test]
fn yaml_parse_rejects_stringified_key_collision() {
    // Numeric 1 and string "1" are distinct YAML keys but collide after stringification.
    let err = run_script(r#"YAML.parse("1: a\n\"1\": b\n")"#).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("duplicate map key") && msg.contains('1'),
        "expected duplicate map key error, got: {msg}"
    );
}

#[test]
fn codec_errors_use_type_names_without_debug_output() {
    let json_err = run_script("JSON.generate(fn(a, b) { a + b })")
        .unwrap_err()
        .to_string();
    assert!(
        json_err.contains("1:1: cannot convert Function to JSON"),
        "expected positioned type-name error, got: {json_err}"
    );

    let yaml_err = run_script("YAML.generate(fn(a) { a })")
        .unwrap_err()
        .to_string();
    assert!(
        yaml_err.contains("1:1: cannot convert Function to YAML"),
        "expected positioned type-name error, got: {yaml_err}"
    );

    for msg in [&json_err, &yaml_err] {
        for debug_fragment in [
            "UserFunc",
            "FuncParam",
            "Expr {",
            "Span {",
            "params:",
            "body:",
        ] {
            assert!(
                !msg.contains(debug_fragment),
                "codec error leaked Rust Debug ({debug_fragment}): {msg}"
            );
        }
    }

    let module_err = run_script("JSON.generate(JSON)").unwrap_err().to_string();
    assert!(
        module_err.contains("cannot convert Module to JSON"),
        "expected type-name error, got: {module_err}"
    );
    assert!(!module_err.contains("BuiltinModule"));
}

#[test]
fn yaml_null_key_is_stringified_without_debug_output() {
    let res = run_script(r#"YAML.parse("~: 1")"#).unwrap();
    let Value::Map(map) = &res else {
        panic!("expected map, got: {}", res.inspect());
    };
    assert_eq!(map.get("null"), Some(&Value::Int(1)));
    assert!(!map.contains_key("Null"));
}

#[test]
fn yaml_scalar_keys_round_trip_as_strings() {
    let script = r#"
src = "~: one\n? true\n: two\n? 3\n: three\n? !x tagged\n: four\nplain: five\n"
data = YAML.parse(src)
again = YAML.parse(YAML.generate(data))
[data, again]
"#;
    let expected = Value::from(BTreeMap::from([
        ("null".to_string(), Value::Str("one".into())),
        ("true".to_string(), Value::Str("two".into())),
        ("3".to_string(), Value::Str("three".into())),
        ("tagged".to_string(), Value::Str("four".into())),
        ("plain".to_string(), Value::Str("five".into())),
    ]));
    let res = run_script(script).unwrap();
    assert_eq!(res, Value::from(vec![expected.clone(), expected]));
}

#[test]
fn yaml_parse_applies_merge_keys() {
    // Single-mapping merge: `<<: *base` and `<<: {inline}`.
    let script = r#"
data = YAML.parse("base: &b {a: 1, b: 2}\nchild:\n  <<: *b\n  z: 9\ninline:\n  <<: {a: 10, c: 3}\n  b: 20\n")
[data["child"], data["inline"]]
"#;
    let res = run_script(script).unwrap();
    let Value::Array(items) = res else { panic!() };
    assert_eq!(
        items[0],
        Value::from(BTreeMap::from([
            ("a".to_string(), Value::Int(1)),
            ("b".to_string(), Value::Int(2)),
            ("z".to_string(), Value::Int(9)),
        ])),
        "<<: *base merges the aliased mapping",
    );
    assert_eq!(
        items[1],
        Value::from(BTreeMap::from([
            ("a".to_string(), Value::Int(10)),
            ("b".to_string(), Value::Int(20)),
            ("c".to_string(), Value::Int(3)),
        ])),
        "explicit b: 20 wins over merged b: 2",
    );

    // Sequence-of-mappings merge: earlier sources win.
    let seq_script = r#"
data = YAML.parse("x: &x {a: 1, b: 2}\ny: &y {a: 99, c: 3}\nmerged:\n  <<: [*x, *y]\n")
data["merged"]
"#;
    let seq = run_script(seq_script).unwrap();
    assert_eq!(
        seq,
        Value::from(BTreeMap::from([
            ("a".to_string(), Value::Int(1)),
            ("b".to_string(), Value::Int(2)),
            ("c".to_string(), Value::Int(3)),
        ])),
        "<<: [*x, *y] merges in order; earlier sources win",
    );
}

#[test]
fn yaml_parse_follows_yaml_1_2() {
    let parse = |text: &str| {
        let io = InMemoryIo::new();
        io.insert("text", text);
        let script = r#"
yaml = File.read("text")
try { JSON.generate(YAML.parse(yaml)) } rescue |e| { e.message }"#;
        run_script_with_services(script, Services::in_memory().with_io(io)).unwrap()
    };
    for (text, expected) in [
        ("", "null"),
        ("[0x1F, 0o17, 0b11, +1, -0x10]", "[31,15,3,1,-16]"),
        (
            "[017, 1_000, 12:30, yes, inf]",
            r#"["017","1_000","12:30","yes","inf"]"#,
        ),
        ("[!!str 1, !!int '1', !mine 1]", r#"["1",1,1]"#),
        // A name is text, as it is written.
        (
            "{1.10: a, 0x10: b, ~: c, 99999999999999999999: d}",
            r#"{"1.10":"a","16":"b","99999999999999999999":"d","null":"c"}"#,
        ),
        // Only a plain `<<` merges, and what stands in the mapping itself wins.
        (
            "{<<: {a: 1, b: 2}, b: 3, <<: [{a: 4, c: 5}]}",
            r#"{"a":1,"b":3,"c":5}"#,
        ),
        (r#"{"<<": {a: 1}}"#, r#"{"<<":{"a":1}}"#),
        ("{!!str <<: {a: 1}}", r#"{"<<":{"a":1}}"#),
        (
            "{<<: 1}",
            "YAML.parse error: merge key << value must be a mapping or sequence of mappings, got Int at line 1 column 6",
        ),
        // An alias means the last anchor before it, also in a name.
        ("[&x 1, *x, &x 2, *x]", "[1,1,2,2]"),
        (
            "{&x a: &y [1], *x : *y}",
            r#"YAML.parse error: duplicate map key "a" at line 1 column 16"#,
        ),
        ("[{&x <<: {a: 1}}, *x]", r#"[{"a":1},"<<"]"#),
        (
            "&x [*x]",
            "YAML.parse error: a value cannot contain an alias to itself at line 1 column 5",
        ),
        // A block has the line breaks that the text has.
        ("|\n  a", r#""a""#),
        ("|\n  a\n", r#""a\n""#),
        ("|+\n  a\n\n", r#""a\n\n""#),
        (
            "a: 1\n---\nb: 2",
            "YAML.parse error: a second document is not allowed at line 2 column 1",
        ),
        (
            "!!int x",
            r#"YAML.parse error: "x" is not a valid !!int at line 1 column 7"#,
        ),
        (
            "!!float 1",
            "YAML.parse error: number 1 is not an integer (Float is unsupported) at line 1 column 9",
        ),
        (
            "a: b: c",
            "YAML.parse error: mapping values are not allowed in this context at line 1 column 5",
        ),
    ] {
        assert_eq!(parse(text), Value::from(expected), "{text}");
    }
}

#[test]
fn yaml_parse_rejects_complex_mapping_keys_without_debug_output() {
    let cases = [
        (r#"YAML.parse("? [a, b]\n: 1\n")"#, "Sequence", "Sequence ["),
        (r#"YAML.parse("? {a: b}\n: 1\n")"#, "Mapping", "Mapping {"),
        (
            r#"YAML.parse("[&x [a], {*x : 1}]")"#,
            "Sequence",
            "Sequence [",
        ),
        (
            r#"YAML.parse("? !x [a, b]\n: 1\n")"#,
            "Sequence",
            "TaggedValue",
        ),
    ];
    for (script, kind, debug_fragment) in cases {
        let err = run_script(script).unwrap_err().to_string();
        assert!(
            err.contains(&format!(
                "1:1: YAML.parse error: unsupported mapping key of type {kind}"
            )),
            "expected positioned unsupported {kind} key error, got: {err}"
        );
        assert!(
            !err.contains(debug_fragment),
            "YAML key error leaked Rust Debug ({debug_fragment}): {err}"
        );
    }
}

#[test]
fn yaml_parse_and_generate() {
    let script = r#"
yaml_text = "
name: Alice
age: 30
skills:
  - rust
  - flare
active: true
"
data = YAML.parse(yaml_text)
generated = YAML.generate(data)
re_parsed = YAML.parse(generated)

[
  data["name"],
  data["age"],
  data["skills"],
  data["active"],
  re_parsed["name"]
]
"#;

    let res = run_script(script).unwrap();
    assert_eq!(
        res,
        Value::from(vec![
            Value::Str("Alice".into()),
            Value::Int(30),
            Value::from(vec![Value::Str("rust".into()), Value::Str("flare".into())]),
            Value::Bool(true),
            Value::Str("Alice".into()),
        ])
    );
}

#[test]
fn yaml_parse_rejects_float_and_out_of_range_numbers() {
    let float = "is not an integer (Float is unsupported)";
    let range = "is out of range for Int";
    for (number, reason) in [
        ("1.5", float),
        ("1e3", float),
        ("9223372036854775808", range),
        (".5", float),
        (".nan", float),
        ("-.inf", float),
        ("-9223372036854775809", range),
        ("18446744073709551616", range),
    ] {
        let err = run_script(&format!(r#"YAML.parse("a: {number}")"#));
        assert_eq!(
            err.unwrap_err().to_string(),
            format!("1:1: YAML.parse error: number {number} {reason} at line 1 column 4"),
        );
    }

    // YAML uses the same rule as JSON, so `type_of` cannot observe an Opaque
    // value from a parsed float.
    let err = run_script(r#"YAML.parse("a: 1.5")["a"].type_of()"#)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("YAML.parse error: number 1.5 is not an integer"),
        "expected the codec error to win over the method call, got: {err}"
    );
    assert!(!err.contains("Opaque"), "codec produced Opaque: {err}");
}

#[test]
fn codec_parse_keeps_integers_as_int() {
    let ints = Value::from(vec![Value::Int(0), Value::Int(-1), Value::Int(i64::MAX)]);
    assert_eq!(
        run_script(r#"[JSON.parse("[0, -1, 9223372036854775807]"), YAML.parse("[0, -1, 9223372036854775807]")]"#)
            .unwrap(),
        Value::from(vec![ints.clone(), ints])
    );

    // `-0` is an integer (not a float), and the i64 boundaries are accepted.
    assert_eq!(
        run_script(
            r#"[JSON.parse("-0"), YAML.parse("-0"), JSON.parse("-9223372036854775808"), YAML.parse("-9223372036854775808")]"#
        )
        .unwrap(),
        Value::from(vec![
            Value::Int(0),
            Value::Int(0),
            Value::Int(i64::MIN),
            Value::Int(i64::MIN),
        ])
    );

    assert_eq!(
        run_script(
            r#"[JSON.parse("42").type_of(), JSON.parse("{\"n\": 42}")["n"].type_of(), YAML.parse("42").type_of(), YAML.parse("n: 42\n")["n"].type_of()]"#
        )
        .unwrap(),
        Value::from(vec![Value::Str("Int".into()); 4])
    );
}

#[test]
fn yaml_edge_roundtrip_contract() {
    let script = r#"
src = "
empty_map: {}
empty_list: []
missing: null
flag: true
count: 0
nested:
  leaf: hi
"
data = YAML.parse(src)
text = YAML.generate(data)
again = YAML.parse(text)
ts_text = YAML.generate(timestamp(0))
[
  data["empty_map"],
  data["empty_list"],
  data["missing"],
  data["flag"],
  data["count"],
  data["nested"]["leaf"],
  again["empty_map"],
  again["empty_list"],
  again["missing"],
  again["nested"]["leaf"],
  ts_text,
  YAML.parse(ts_text)
]
"#;
    let res = run_script(script).unwrap();
    assert_eq!(
        res,
        Value::from(vec![
            Value::from(BTreeMap::new()),
            Value::from(vec![]),
            Value::Nil,
            Value::Bool(true),
            Value::Int(0),
            Value::Str("hi".into()),
            Value::from(BTreeMap::new()),
            Value::from(vec![]),
            Value::Nil,
            Value::Str("hi".into()),
            Value::Str("1970-01-01T00:00:00+00:00\n".into()),
            Value::Str("1970-01-01T00:00:00+00:00".into()),
        ])
    );
}

#[test]
fn issue_164_usage_scenarios_import_and_export() {
    let temp = TempDirGuard::new("issue_164");
    let users_json_file = temp.path_str("users.json");
    let items_csv_file = temp.path_str("items.csv");
    let backup_json_file = temp.path_str("active_users.json");

    fs::write(
        &users_json_file,
        r#"[{"id": "u1", "name": "Alice"}, {"id": "u2", "name": "Bob"}]"#,
    )
    .unwrap();

    fs::write(
        &items_csv_file,
        "item_id,title,price\ni1,Book,1200\ni2,Pen,300\n",
    )
    .unwrap();

    let script = format!(
        r#"
# Scenario A: Import / Seed
content = IO.File.read("{users_json_file}")
users = JSON.parse(content)

Firestore.batch {{
  users.each {{ |user|
    Firestore.set("users/" + user["id"], user)
  }}
}}

csv_text = File.read("{items_csv_file}")
records = CSV.parse(csv_text, headers: true)
records.each {{ |item|
  Firestore.set("items/" + item["item_id"], item)
}}

# Scenario B: Export / Backup
rows = [
  Firestore.get("users/u1"),
  Firestore.get("users/u2")
]
IO.File.write("{backup_json_file}", JSON.generate(rows))

# Verification
backup_content = File.read("{backup_json_file}")
backup_rows = JSON.parse(backup_content)

[
  Firestore.get("users/u1")["name"],
  Firestore.get("items/i1")["title"],
  backup_rows.len(),
  backup_rows[0]["name"]
]
"#
    );

    let res = run_script(&script).unwrap();
    assert_eq!(
        res,
        Value::from(vec![
            Value::Str("Alice".into()),
            Value::Str("Book".into()),
            Value::Int(2),
            Value::Str("Alice".into()),
        ])
    );
}

fn assert_uncatchable_budget(err: Box<dyn std::error::Error>, needle: &str) {
    let text = err.to_string();
    assert!(text.contains(needle), "expected {needle:?} in {text:?}");
    assert!(
        !text.contains("rescued"),
        "BudgetError must bypass try/rescue: {text:?}"
    );
}

#[test]
fn data_codecs_respect_resource_limits() {
    let limits = RuntimeLimits::default().with_max_string_bytes(20);

    // Codecs are pure in-memory operations, so the file IO budget must not
    // constrain their output (issue #335).
    let io_only = RuntimeLimits::default().with_max_file_io_bytes(5);
    for script in [
        "JSON.generate([1, 2, 3])",
        "YAML.generate([1, 2, 3])",
        "CSV.generate([[1, 2, 3]])",
    ] {
        run_script_with_services_and_limits(script, Services::in_memory(), io_only)
            .unwrap_or_else(|e| panic!("{script} must ignore max_file_io_bytes: {e}"));
    }

    let ok = run_script_with_services_and_limits(
        r#"CSV.generate([{"a": "1"}])"#,
        Services::in_memory(),
        limits,
    )
    .unwrap();
    assert_eq!(ok, Value::Str("a\n1\n".into()));

    // Final-flush oversize: payload fits the csv writer buffer, so the limit
    // trips in into_inner rather than write_record.
    let flush_script = r#"
try {
  CSV.generate([{"name": "very long person name exceeding twenty bytes", "age": 30}])
  "ok"
} rescue { "rescued" }
"#;
    let err = run_script_with_services_and_limits(flush_script, Services::in_memory(), limits)
        .unwrap_err();
    assert_uncatchable_budget(err, "string size limit exceeded (max 20)");

    // Write-time oversize: exceed the csv writer's 8KiB buffer so the flush
    // happens inside write_record (map_csv_error), not only into_inner.
    let write_limits = RuntimeLimits::default().with_max_string_bytes(100);
    let big = "x".repeat(9000);
    let write_script = format!(
        r#"
try {{
  CSV.generate([["{big}"]])
  "ok"
}} rescue {{ "rescued" }}
"#
    );
    let err =
        run_script_with_services_and_limits(&write_script, Services::in_memory(), write_limits)
            .unwrap_err();
    assert_uncatchable_budget(err, "string size limit exceeded (max 100)");

    // JSON generate exceeding 20 bytes
    let script_json = r#"
data = {"message": "this is definitely longer than twenty bytes"}
JSON.generate(data)
"#;
    let err = run_script_with_services_and_limits(script_json, Services::in_memory(), limits)
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("string size limit exceeded (max 20)"));

    // YAML generate exceeding 20 bytes
    let script_yaml = r#"
data = {"message": "this is definitely longer than twenty bytes"}
YAML.generate(data)
"#;
    let err = run_script_with_services_and_limits(script_yaml, Services::in_memory(), limits)
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("string size limit exceeded (max 20)"));

    // CSV parse exceeding max_value_nodes
    let node_limits = RuntimeLimits::default().with_max_value_nodes(5);
    let csv_text = "a,b,c\n1,2,3\n4,5,6";
    let script_csv_parse = format!("CSV.parse(\"{csv_text}\", headers: true)");
    let err =
        run_script_with_services_and_limits(&script_csv_parse, Services::in_memory(), node_limits)
            .unwrap_err();
    assert!(err
        .to_string()
        .contains("value node limit exceeded (max 5)"));

    // Without data rows the result is `[]`, however long the header is.
    let header_node_limits = RuntimeLimits::default().with_max_value_nodes(3);
    let csv_headers_only = "col1,col2,col3,col4,col5\n";
    let script_headers = format!("CSV.parse(\"{csv_headers_only}\", headers: true)");
    let out = run_script_with_services_and_limits(
        &script_headers,
        Services::in_memory(),
        header_node_limits,
    )
    .unwrap();
    assert_eq!(out, Value::from(Vec::new()));

    // JSON parse exceeding max_value_depth during decoding
    let depth_limits = RuntimeLimits::default().with_max_value_depth(2);
    let json_nested = "[[[1]]]";
    let script_json_depth = format!("JSON.parse(\"{json_nested}\")");
    let err = run_script_with_services_and_limits(
        &script_json_depth,
        Services::in_memory(),
        depth_limits,
    )
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("value nesting limit exceeded (max 2)"));

    // YAML parse exceeding max_value_depth during decoding
    let yaml_nested = "a:\\n  b:\\n    c: 1";
    let script_yaml_depth = format!("YAML.parse(\"{yaml_nested}\")");
    let err = run_script_with_services_and_limits(
        &script_yaml_depth,
        Services::in_memory(),
        depth_limits,
    )
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("value nesting limit exceeded (max 2)"));

    // CSV generate with empty array returns empty string under limits
    let script_empty_csv = "CSV.generate([])";
    let empty_res =
        run_script_with_services_and_limits(script_empty_csv, Services::in_memory(), limits)
            .unwrap();
    assert_eq!(empty_res, Value::from(String::new()));
}

/// Streaming visitors charge depth / nodes / bytes while parsing, so a huge
/// flat JSON array fails before allocating the whole DOM.
#[test]
fn json_parse_rejects_huge_flat_array_before_building_dom() {
    // 400_000 ones well above the default max_value_nodes (100_000).
    let count = 400_000usize;
    let mut body = String::with_capacity(count * 2);
    body.push('[');
    for i in 0..count {
        if i > 0 {
            body.push(',');
        }
        body.push('1');
    }
    body.push(']');
    let script = format!("JSON.parse({})", serde_json::to_string(&body).unwrap());
    let err = run_script(&script).unwrap_err().to_string();
    assert!(
        err.contains("value node limit exceeded"),
        "expected streaming node-budget failure, got: {err}"
    );
}

/// An alias costs what the value costs that it stands for, also as a name.
#[test]
fn yaml_parse_rejects_alias_amplification_before_building_dom() {
    let anchored = "a".repeat(4096);
    for alias in ["- *x\n", "- *x : 1\n"] {
        // The error at the end is not reached.
        let body = format!("- &x \"{anchored}\"\n{}- 1.5\n", alias.repeat(400));
        let limits = RuntimeLimits::default().with_max_value_bytes(1024 * 1024);
        let yaml_literal = serde_json::to_string(&body).unwrap();
        let script = format!("YAML.parse({yaml_literal})");
        let err = run_script_with_services_and_limits(&script, Services::in_memory(), limits)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("value byte limit exceeded"),
            "expected streaming byte-budget failure, got: {err}"
        );
    }
}

/// #523: CSV.parse charges cloned header keys and cell strings incrementally.
/// A wide header copied into many row maps must not allocate the full DOM
/// before the aggregate byte budget rejects it.
#[test]
fn csv_parse_charges_headers_and_cells_against_value_budgets() {
    let header = "h".repeat(50);
    let csv = format!("{header}\nvalue\nsecond\n");
    let literal = serde_json::to_string(&csv).unwrap();
    // The input literal itself is 64 bytes, so the budget must let it through;
    // the two output rows copy the 50-byte header twice (110 bytes total).
    let limits = RuntimeLimits::default()
        .with_max_value_bytes(80)
        .with_max_string_bytes(64);
    let script = format!("CSV.parse({literal}, headers: true)");
    let err =
        run_script_with_services_and_limits(&script, Services::in_memory(), limits).unwrap_err();
    assert!(
        err.to_string()
            .contains("value byte limit exceeded (max 80)"),
        "two rows would clone the 50-byte header twice; got {err}"
    );

    // One row's key (50 bytes) + value (5 bytes) fits at 55; the input literal
    // is 57 bytes, so a 60-byte budget leaves the result accepted.
    let csv = format!("{header}\nvalue\n");
    let literal = serde_json::to_string(&csv).unwrap();
    let exact = RuntimeLimits::default()
        .with_max_value_bytes(60)
        .with_max_string_bytes(64);
    let script = format!("CSV.parse({literal}, headers: true)");
    let value = run_script_with_services_and_limits(&script, Services::in_memory(), exact).unwrap();
    let Value::Array(rows) = value else {
        panic!("expected rows array");
    };
    assert_eq!(rows.len(), 1);

    // Headerless parsing still works under the same incremental budget.
    let headerless = r#"CSV.parse("ab,cd")"#;
    let headerless_limits = RuntimeLimits::default().with_max_value_bytes(5);
    let value =
        run_script_with_services_and_limits(headerless, Services::in_memory(), headerless_limits)
            .unwrap();
    assert_eq!(value.inspect(), r#"[["ab", "cd"]]"#);

    // The aggregate-byte failure remains an uncatchable typed budget error.
    let csv = format!("{header}\nvalue\nsecond\n");
    let literal = serde_json::to_string(&csv).unwrap();
    let rescued = format!("try {{ CSV.parse({literal}, headers: true) }} rescue {{ \"caught\" }}");
    let err =
        run_script_with_services_and_limits(&rescued, Services::in_memory(), limits).unwrap_err();
    assert!(err
        .to_string()
        .contains("value byte limit exceeded (max 80)"));
}

#[cfg(unix)]
#[test]
fn file_write_to_dev_null_is_a_direct_write() {
    use std::os::unix::fs::FileTypeExt;

    let script = r#"File.write("/dev/null", "hello\n")"#;
    let res = run_script(script).unwrap();
    assert_eq!(res, Value::Int(6));

    let metadata = fs::symlink_metadata("/dev/null").unwrap();
    assert!(
        metadata.file_type().is_char_device(),
        "/dev/null must stay a character device after File.write"
    );
}

#[cfg(unix)]
#[test]
fn file_write_accepts_255_byte_destination_name() {
    let temp = TempDirGuard::new("long_name");
    let name = "a".repeat(255);
    let file = temp.path_str(&name);
    let script = format!(r#"File.write("{file}", "content")"#);
    let res = run_script(&script).unwrap();
    assert_eq!(res, Value::Int(7));
    assert_eq!(fs::read_to_string(&file).unwrap(), "content");
}

#[cfg(unix)]
#[test]
fn file_read_refuses_a_fifo_without_blocking() {
    use std::ffi::CString;
    use std::time::{Duration, Instant};

    let temp = TempDirGuard::new("fifo_read");
    let fifo = temp.path_str("fifo");
    let c_path = CString::new(fifo.clone()).unwrap();
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

    let started = Instant::now();
    let err = run_script(&format!(r#"File.read("{fifo}")"#)).unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "File.read on a FIFO must not block; elapsed = {:?}",
        started.elapsed()
    );
    let msg = err.to_string();
    assert!(
        msg.contains(&fifo) && msg.contains("FIFO"),
        "error must be positioned and name the FIFO: {msg}"
    );
}

fn csv_parse_with(limits: RuntimeLimits, text: &str, headers: bool) -> Result<Value, String> {
    let text = serde_json::to_string(text).unwrap();
    let script = format!("CSV.parse({text}, headers: {headers})");
    run_script_with_services_and_limits(&script, Services::in_memory(), limits)
        .map_err(|error| error.to_string())
}

/// #552: the limit has to stop the parser inside the record. If it read the
/// record to its end first, it would complain about the number of fields.
#[test]
fn csv_parse_stops_in_the_middle_of_a_record() {
    let text = format!("a\n{}", ",".repeat(1000));
    for headers in [false, true] {
        let limits = RuntimeLimits::default().with_max_value_nodes(16);
        let error = csv_parse_with(limits, &text, headers).unwrap_err();
        assert!(
            error.contains("value node limit exceeded (max 16)"),
            "{error}"
        );
        let limits = RuntimeLimits::default().with_max_value_bytes(4_000);
        let wide = format!("a\n{}", "bcdefghi,".repeat(1000));
        let error = csv_parse_with(limits.with_max_string_bytes(20_000), &wide, headers);
        let error = error.unwrap_err();
        assert!(error.contains("value byte limit exceeded"), "{error}");
    }
}

#[test]
fn csv_parse_preserves_independent_rows_after_the_first_width_check() {
    let header = "f,e,d,c,b,a\r\n";
    let data = "東,2,3,4,5,6\r\n,\"a,b\",,x,,\r\n西,,\"a\r\nb\",,,終";
    for (headers, text, expected) in [
        (
            false,
            data.to_owned(),
            r#"[["東","2","3","4","5","6"],["","a,b","","x","",""],["西","","a\r\nb","","","終"]]"#,
        ),
        (
            true,
            format!("{header}{data}"),
            r#"[
                {f:"東",e:"2",d:"3",c:"4",b:"5",a:"6"},
                {f:"",e:"a,b",d:"",c:"x",b:"",a:""},
                {f:"西",e:"",d:"a\r\nb",c:"",b:"",a:"終"}
            ]"#,
        ),
    ] {
        let limits = RuntimeLimits::default().with_max_value_nodes(22);
        assert_eq!(
            csv_parse_with(limits, &text, headers).unwrap(),
            run_script(expected).unwrap()
        );
        let limits = RuntimeLimits::default().with_max_value_nodes(21);
        let error = csv_parse_with(limits, &text, headers).unwrap_err();
        assert!(error.contains("value node limit exceeded"), "{error}");
    }
}

#[test]
fn csv_parse_reports_where_a_record_has_the_wrong_width() {
    for (text, message) in [
        (
            "a,b\n1,2,3\n",
            "record 2 (line 2): expected 2 fields, found 3",
        ),
        (
            "a,b,c\n1,2\n",
            "record 2 (line 2): expected 3 fields, found 2",
        ),
        (
            "a,b\r\n1,2\r\n3\r\n",
            "record 3 (line 3): expected 2 fields, found 1",
        ),
        ("a,b\r1\r", "record 2 (line 2): expected 2 fields, found 1"),
        (
            "a,\"x\ry\"\r\n\r1,2\n3",
            "record 3 (line 5): expected 2 fields, found 1",
        ),
        (
            "a,b\n\n\n1\n",
            "record 2 (line 4): expected 2 fields, found 1",
        ),
        (
            "a,\"x\ny\"\n1",
            "record 2 (line 3): expected 2 fields, found 1",
        ),
    ] {
        for headers in [false, true] {
            let error = csv_parse_with(RuntimeLimits::default(), text, headers).unwrap_err();
            assert!(error.contains(message), "{text:?}: {error}");
        }
    }
    let out = run_script(r#"try { CSV.parse("a,b\n1") } rescue |e| { e.kind }"#).unwrap();
    assert_eq!(out, Value::from("Runtime"));
}

proptest::proptest! {
    /// The `csv` crate is the reference for everything but the limits.
    #[test]
    fn csv_parse_agrees_with_the_csv_crate(
        text in r#"[a\u3042,"\n\r]{0,16}"#,
        headers in proptest::bool::ANY,
    ) {
        let records: Result<Vec<Vec<String>>, _> = csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(text.as_bytes())
            .into_deserialize()
            .collect();
        let strings = |record: Vec<String>| record.into_iter().map(Value::from);
        let expected = records.ok().and_then(|records| {
            let mut records = records.into_iter();
            if !headers {
                return Some(records.map(|r| Value::Array(strings(r).collect())).collect());
            }
            let names = records.next().unwrap_or_default();
            let distinct: std::collections::BTreeSet<_> = names.iter().collect();
            (distinct.len() == names.len()).then(|| {
                records
                    .map(|r| Value::Map(names.iter().cloned().zip(strings(r)).collect()))
                    .collect()
            })
        });
        let actual = csv_parse_with(RuntimeLimits::default(), &text, headers).ok();
        proptest::prop_assert_eq!(actual, expected.map(Value::Array));
    }
}

#[cfg(unix)]
#[test]
fn file_write_refuses_a_fifo_without_blocking() {
    use std::ffi::CString;
    use std::time::{Duration, Instant};

    let temp = TempDirGuard::new("fifo_write");
    let fifo = temp.path_str("fifo");
    let c_path = CString::new(fifo.clone()).unwrap();
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

    let started = Instant::now();
    let err = run_script(&format!(r#"File.write("{fifo}", "hello")"#)).unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "File.write on a FIFO must not block; elapsed = {:?}",
        started.elapsed()
    );
    let msg = err.to_string();
    assert!(
        msg.contains(&fifo) && msg.contains("FIFO"),
        "error must be positioned and name the FIFO: {msg}"
    );
}

#[cfg(unix)]
#[test]
fn file_read_accepts_regular_files_only() {
    use std::os::unix::{fs::symlink, net::UnixListener};

    let temp = TempDirGuard::new("special_files");
    let _listener = UnixListener::bind(temp.file_path("listener")).unwrap();
    let pipe = std::ffi::CString::new(temp.path_str("pipe")).unwrap();
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o644) }, 0);
    symlink("pipe", temp.file_path("link")).unwrap();
    for (path, kind) in [
        ("/dev/null".to_string(), "device"),
        ("/dev/zero".to_string(), "device"),
        (temp.path_str(""), "directory"),
        (temp.path_str("listener"), "socket"),
        (temp.path_str("link"), "FIFO"),
    ] {
        let err = run_script(&format!("File.read({path:?})")).unwrap_err();
        let expected = format!("{path}: refusing to operate on a {kind}");
        assert!(err.to_string().contains(&expected), "{err}");
    }
}

#[cfg(unix)]
#[test]
fn file_write_replaces_a_file_that_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDirGuard::new("write_only");
    let path = temp.file_path("file.txt");
    fs::write(&path, "old").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o200)).unwrap();
    run_script(&format!("File.write({path:?}, \"new\")")).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o200
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "new");
}
