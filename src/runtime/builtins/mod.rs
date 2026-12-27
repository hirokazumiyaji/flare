pub mod auth;
pub mod codecs;
pub mod core;
pub mod firestore;
pub mod io;
pub mod storage;
pub mod yaml;

use std::collections::HashMap;
use std::error::Error;
use std::sync::LazyLock;

use crate::ast::Block;
use crate::error::ServiceId;
use crate::runtime::contract::CallContract;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::value::{BuiltinModule, Value};

pub type Builtin =
    for<'a> fn(&mut Evaluator<'a>, Vec<Value>, Option<&Block>) -> Result<ExecFlow, Box<dyn Error>>;

pub struct BuiltinSpec {
    pub module: Option<BuiltinModule>,
    pub method: &'static str,
    pub global_name: Option<&'static str>,
    pub contract: CallContract,
    pub required_service: Option<ServiceId>,
    pub handler: Builtin,
}

const fn spec(
    module: Option<BuiltinModule>,
    method: &'static str,
    global_name: &'static str,
    contract: CallContract,
    required_service: Option<ServiceId>,
    handler: Builtin,
) -> BuiltinSpec {
    BuiltinSpec {
        module,
        method,
        global_name: Some(global_name),
        contract,
        required_service,
        handler,
    }
}

/// Methods applicable to any value, dispatched through the matching global
/// builtin so both call forms share one implementation.
pub fn universal_value_builtin(name: &str) -> Option<Builtin> {
    match name {
        "to_s" => Some(core::builtin_to_s),
        "inspect" => Some(core::builtin_inspect),
        "type_of" => Some(core::builtin_type_of),
        "to_i" => Some(core::builtin_to_i),
        _ => None,
    }
}

pub static BUILTIN_SPECS: [BuiltinSpec; 50] = {
    use BuiltinModule::{Auth, File, Firestore, Storage, CSV, IO, JSON, YAML};
    use ServiceId::{
        Auth as AuthService, Firestore as FirestoreService, Storage as StorageService,
        IO as IOService,
    };

    [
        spec(
            None,
            "puts",
            "puts",
            CallContract::any(),
            None,
            core::builtin_puts,
        ),
        spec(
            None,
            "raise",
            "raise",
            CallContract::exact(1),
            None,
            core::builtin_raise,
        ),
        spec(
            None,
            "to_s",
            "to_s",
            CallContract::exact(1),
            None,
            core::builtin_to_s,
        ),
        spec(
            None,
            "inspect",
            "inspect",
            CallContract::exact(1),
            None,
            core::builtin_inspect,
        ),
        spec(
            None,
            "type_of",
            "type_of",
            CallContract::exact(1),
            None,
            core::builtin_type_of,
        ),
        spec(
            None,
            "to_i",
            "to_i",
            CallContract::exact(1),
            None,
            core::builtin_to_i,
        ),
        spec(
            Some(Firestore),
            "doc",
            "doc",
            CallContract::exact(1),
            None,
            firestore::builtin_doc,
        ),
        spec(
            Some(Firestore),
            "col",
            "col",
            CallContract::exact(1),
            None,
            firestore::builtin_col,
        ),
        spec(
            Some(Firestore),
            "col_group",
            "col_group",
            CallContract::exact(1),
            None,
            firestore::builtin_col_group,
        ),
        spec(
            None,
            "array",
            "array",
            CallContract::any(),
            None,
            core::builtin_array,
        ),
        spec(
            None,
            "range",
            "range",
            CallContract::range(1, 3),
            None,
            core::builtin_range,
        ),
        spec(
            None,
            "len",
            "len",
            CallContract::exact(1),
            None,
            core::builtin_len,
        ),
        spec(
            None,
            "now",
            "now",
            CallContract::exact(0),
            None,
            core::builtin_now,
        ),
        spec(
            None,
            "timestamp",
            "timestamp",
            CallContract::exact(1),
            None,
            core::builtin_timestamp,
        ),
        spec(
            None,
            "bytes",
            "bytes",
            CallContract::exact(1),
            None,
            core::builtin_bytes,
        ),
        spec(
            Some(Firestore),
            "server_timestamp",
            "server_timestamp",
            CallContract::exact(0),
            None,
            core::builtin_server_timestamp,
        ),
        spec(
            Some(Firestore),
            "array_union",
            "array_union",
            CallContract::exact(1),
            None,
            core::builtin_array_union,
        ),
        spec(
            Some(Firestore),
            "array_remove",
            "array_remove",
            CallContract::exact(1),
            None,
            core::builtin_array_remove,
        ),
        spec(
            Some(Firestore),
            "delete_field",
            "delete_field",
            CallContract::exact(0),
            None,
            core::builtin_delete_field,
        ),
        spec(
            Some(Firestore),
            "increment",
            "increment",
            CallContract::exact(1),
            None,
            core::builtin_increment,
        ),
        spec(
            Some(Firestore),
            "get",
            "get",
            CallContract::exact(1),
            Some(FirestoreService),
            firestore::builtin_get,
        ),
        spec(
            Some(Firestore),
            "set",
            "set",
            CallContract::exact(2).with_optional("merge"),
            Some(FirestoreService),
            firestore::builtin_set,
        ),
        spec(
            Some(Firestore),
            "create",
            "create",
            CallContract::exact(2),
            Some(FirestoreService),
            firestore::builtin_create,
        ),
        spec(
            Some(Firestore),
            "update",
            "update",
            CallContract::exact(2),
            Some(FirestoreService),
            firestore::builtin_update,
        ),
        spec(
            Some(Firestore),
            "delete",
            "delete",
            CallContract::exact(1),
            Some(FirestoreService),
            firestore::builtin_delete,
        ),
        spec(
            Some(Firestore),
            "batch",
            "batch",
            CallContract::exact(0).with_block(0, 0),
            Some(FirestoreService),
            firestore::builtin_batch,
        ),
        spec(
            Some(Firestore),
            "transaction",
            "transaction",
            CallContract::exact(0).with_block(0, 0),
            Some(FirestoreService),
            firestore::builtin_transaction,
        ),
        spec(
            Some(Storage),
            "upload",
            "storage_upload",
            CallContract::exact(2).with_optional("content_type"),
            Some(StorageService),
            storage::builtin_storage_upload,
        ),
        spec(
            Some(Storage),
            "download",
            "storage_download",
            CallContract::exact(1),
            Some(StorageService),
            storage::builtin_storage_download,
        ),
        spec(
            Some(Storage),
            "metadata",
            "storage_metadata",
            CallContract::exact(1),
            Some(StorageService),
            storage::builtin_storage_metadata,
        ),
        spec(
            Some(Storage),
            "exists",
            "storage_exists",
            CallContract::exact(1),
            Some(StorageService),
            storage::builtin_storage_exists,
        ),
        spec(
            Some(Storage),
            "delete",
            "storage_delete",
            CallContract::exact(1),
            Some(StorageService),
            storage::builtin_storage_delete,
        ),
        spec(
            Some(Auth),
            "sign_up",
            "auth_sign_up",
            CallContract::exact(2),
            Some(AuthService),
            auth::builtin_auth_sign_up,
        ),
        spec(
            Some(Auth),
            "sign_in",
            "auth_sign_in",
            CallContract::exact(2),
            Some(AuthService),
            auth::builtin_auth_sign_in,
        ),
        spec(
            Some(Auth),
            "current_user",
            "auth_current_user",
            CallContract::exact(0),
            Some(AuthService),
            auth::builtin_auth_current_user,
        ),
        spec(
            Some(Auth),
            "sign_out",
            "auth_sign_out",
            CallContract::exact(0),
            Some(AuthService),
            auth::builtin_auth_sign_out,
        ),
        BuiltinSpec {
            module: Some(IO),
            method: "args",
            global_name: None,
            contract: CallContract::exact(0),
            required_service: None,
            handler: io::builtin_io_args,
        },
        BuiltinSpec {
            module: Some(IO),
            method: "print",
            global_name: None,
            contract: CallContract::any(),
            required_service: None,
            handler: io::builtin_io_print,
        },
        BuiltinSpec {
            module: Some(IO),
            method: "warn",
            global_name: None,
            contract: CallContract::any(),
            required_service: None,
            handler: io::builtin_io_warn,
        },
        spec(
            Some(IO),
            "File",
            "io_file",
            CallContract::exact(0),
            None,
            io::builtin_io_file,
        ),
        spec(
            Some(IO),
            "read",
            "io_read",
            CallContract::exact(1).with_optional("binary"),
            Some(IOService),
            io::builtin_file_read,
        ),
        spec(
            Some(IO),
            "write",
            "io_write",
            CallContract::exact(2),
            Some(IOService),
            io::builtin_file_write,
        ),
        spec(
            Some(File),
            "read",
            "file_read",
            CallContract::exact(1).with_optional("binary"),
            Some(IOService),
            io::builtin_file_read,
        ),
        spec(
            Some(File),
            "write",
            "file_write",
            CallContract::exact(2),
            Some(IOService),
            io::builtin_file_write,
        ),
        spec(
            Some(JSON),
            "parse",
            "json_parse",
            CallContract::exact(1),
            None,
            codecs::builtin_json_parse,
        ),
        spec(
            Some(JSON),
            "generate",
            "json_generate",
            CallContract::exact(1).with_optional("pretty"),
            None,
            codecs::builtin_json_generate,
        ),
        spec(
            Some(CSV),
            "parse",
            "csv_parse",
            CallContract::exact(1)
                .with_optional("headers")
                .with_keyword_only("delimiter", ","),
            None,
            codecs::builtin_csv_parse,
        ),
        spec(
            Some(CSV),
            "generate",
            "csv_generate",
            CallContract::exact(1)
                .with_optional("headers")
                .with_keyword_only("delimiter", ","),
            None,
            codecs::builtin_csv_generate,
        ),
        spec(
            Some(YAML),
            "parse",
            "yaml_parse",
            CallContract::exact(1),
            None,
            yaml::builtin_yaml_parse,
        ),
        spec(
            Some(YAML),
            "generate",
            "yaml_generate",
            CallContract::exact(1),
            None,
            yaml::builtin_yaml_generate,
        ),
    ]
};

type GlobalBuiltins = HashMap<&'static str, &'static BuiltinSpec>;
type ModuleBuiltins = HashMap<(BuiltinModule, &'static str), &'static BuiltinSpec>;

static GLOBAL_BUILTINS: LazyLock<GlobalBuiltins> = LazyLock::new(|| {
    BUILTIN_SPECS
        .iter()
        .filter_map(|spec| Some((spec.global_name?, spec)))
        .collect()
});

static MODULE_BUILTINS: LazyLock<ModuleBuiltins> = LazyLock::new(|| {
    BUILTIN_SPECS
        .iter()
        .filter_map(|spec| Some(((spec.module?, spec.method), spec)))
        .collect()
});

pub fn lookup_global_builtin(name: &str) -> Option<&'static BuiltinSpec> {
    GLOBAL_BUILTINS.get(name).copied()
}

pub fn lookup_module_builtin(module: BuiltinModule, method: &str) -> Option<&'static BuiltinSpec> {
    MODULE_BUILTINS.get(&(module, method)).copied()
}

pub fn is_builtin_name(name: &str) -> bool {
    lookup_global_builtin(name).is_some()
}
