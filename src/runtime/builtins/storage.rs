use std::collections::BTreeMap;
use std::error::Error;

use crate::ast::Block;
use crate::error::BudgetError;
use crate::runtime::backend_err;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::storage::{validate_content_type, validate_storage_path};
use crate::value::Value;

pub fn builtin_storage_upload(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_storage_path(args.first())?;
    let content = expect_storage_bytes(args.get(1))?;
    let content_type = match args.get(2).or_else(|| kwargs.get("content_type")) {
        Some(Value::Str(value)) => value.as_str(),
        Some(_) => return Err("storage_upload content_type must be a string".into()),
        None => "application/octet-stream",
    };
    validate_storage_path(path)?;
    validate_content_type(content_type)?;
    rt.services
        .storage
        .upload(path, content, content_type)
        .map(|metadata| ExecFlow::Value(metadata.to_value()))
        .map_err(backend_err)
}

pub fn builtin_storage_download(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_storage_path(args.first())?;
    validate_storage_path(path)?;
    let bytes = rt.services.storage.download(path).map_err(backend_err)?;
    if let Some(max) = rt.limits.max_bytes_size {
        if bytes.len() > max {
            return Err(BudgetError::new(format!("bytes size limit exceeded (max {max})")).into());
        }
    }
    Ok(ExecFlow::Value(Value::Bytes(bytes.into())))
}

pub fn builtin_storage_metadata(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_storage_path(args.first())?;
    validate_storage_path(path)?;
    rt.services
        .storage
        .metadata(path)
        .map(|metadata| ExecFlow::Value(metadata.to_value()))
        .map_err(backend_err)
}

pub fn builtin_storage_delete(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_storage_path(args.first())?;
    validate_storage_path(path)?;
    rt.services.storage.delete(path).map_err(backend_err)?;
    Ok(ExecFlow::Value(Value::Nil))
}

fn expect_storage_path(v: Option<&Value>) -> Result<&str, Box<dyn Error>> {
    match v {
        Some(Value::Str(path)) => Ok(path),
        _ => Err("storage API expects an object path string".into()),
    }
}

fn expect_storage_bytes(v: Option<&Value>) -> Result<&[u8], Box<dyn Error>> {
    match v {
        Some(Value::Bytes(bytes)) => Ok(bytes),
        _ => Err("storage_upload expects bytes(...) content".into()),
    }
}
