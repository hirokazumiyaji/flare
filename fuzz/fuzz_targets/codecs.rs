#![no_main]

use flare::{ErrorKind, FlareError, Value};
use libfuzzer_sys::fuzz_target;

// A document may come from anyone. A codec reads it within the limits or
// refuses it, and it can read again what it writes.
fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    for codec in ["CSV", "JSON", "YAML"] {
        let script = format!(
            r#"value = try {{ {codec}.parse(File.read("document")) }} rescue {{ [] }}
{codec}.parse({codec}.generate(value)) == value"#
        );
        let io = flare::InMemoryIo::new();
        io.insert("document", text);
        let services = flare::Services::in_memory().with_io(io);
        match flare::run_script_with_services(&script, services) {
            Ok(same) => assert_eq!(same, Value::Bool(true), "{codec}"),
            Err(error) => {
                let error = error.downcast_ref::<FlareError>().expect("a FlareError");
                assert_eq!(error.kind, ErrorKind::Budget, "{codec}: {error}");
            }
        }
    }
});
