//! Generates the Firestore client of `src/firestore/emulator/proto`. Run it
//! with `scripts/gen-firestore-proto.sh`.

use std::env;
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let [googleapis, out_dir] = [1, 2].map(|arg| env::args().nth(arg).expect("two directories"));
    let mut files = protox::Compiler::new([googleapis])?
        .include_imports(true)
        // The comments of the API would be most of the generated code.
        .include_source_info(false)
        .open_files(["google/firestore/v1/firestore.proto"])?
        .file_descriptor_set();
    // Only annotations for REST and for client generators.
    files.file.retain(|file| file.package() != "google.api");
    tonic_prost_build::configure()
        .build_server(false)
        .out_dir(out_dir)
        .include_file("mod.rs")
        .compile_fds(files)?;
    Ok(())
}
