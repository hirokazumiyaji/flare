use std::error::Error;

use crate::ast::Block;
use crate::domain::paths::StorageObjectPath;
use crate::error::check_limit;
use crate::runtime::backend_err;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::storage::{validate_content_type, StorageError, StorageErrorKind};
use crate::value::Value;

pub fn builtin_storage_upload(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_storage_path(args.first())?;
    let content = expect_storage_bytes(args.get(1))?;
    let content_type = match args.get(2) {
        Some(Value::Str(value)) => value.as_str(),
        Some(_) => return Err("storage_upload content_type must be a string".into()),
        None => "application/octet-stream",
    };
    validate_content_type(content_type)?;
    rt.services
        .storage
        .upload(&path, content, content_type)
        .map(|metadata| ExecFlow::Value(metadata.to_value()))
        .map_err(backend_err)
}

pub fn builtin_storage_download(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_storage_path(args.first())?;
    let bytes = rt.services.storage.download(&path).map_err(backend_err)?;
    check_limit("bytes size", bytes.len(), rt.limits.max_bytes_size)?;
    Ok(ExecFlow::Value(Value::Bytes(bytes.into())))
}

pub fn builtin_storage_metadata(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_storage_path(args.first())?;
    rt.services
        .storage
        .metadata(&path)
        .map(|metadata| ExecFlow::Value(metadata.to_value()))
        .map_err(backend_err)
}

pub fn builtin_storage_exists(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_storage_path(args.first())?;
    let exists = match rt.services.storage.metadata(&path) {
        Ok(_) => true,
        Err(error) => match error.downcast_ref::<StorageError>().map(|e| e.kind) {
            Some(StorageErrorKind::NotFound) => false,
            _ => return Err(backend_err(error)),
        },
    };
    Ok(ExecFlow::Value(Value::Bool(exists)))
}

pub fn builtin_storage_delete(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_storage_path(args.first())?;
    rt.services.storage.delete(&path).map_err(backend_err)?;
    Ok(ExecFlow::Value(Value::Nil))
}

fn expect_storage_path(v: Option<&Value>) -> Result<StorageObjectPath, Box<dyn Error>> {
    match v {
        Some(Value::Str(path)) => Ok(path.clone().try_into()?),
        _ => Err("storage API expects an object path string".into()),
    }
}

fn expect_storage_bytes(v: Option<&Value>) -> Result<&[u8], Box<dyn Error>> {
    match v {
        Some(Value::Bytes(bytes)) => Ok(bytes),
        _ => Err("storage_upload expects bytes(...) content".into()),
    }
}
