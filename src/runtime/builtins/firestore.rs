use std::collections::BTreeMap;
use std::error::Error;

use crate::ast::Block;
use crate::domain::staging::{BlockKind, Operation, Staging};
use crate::firestore::{validate_merge_set_expansion, validate_write_data, WriteOp};
use crate::runtime::error::RuntimeError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::runtime::{
    backend_err, expect_doc_path, expect_map, expect_string, validate_collection_group_id,
    validate_collection_path, validate_doc_path,
};
use crate::value::{CollectionGroupRef, CollectionRef, DocRef, Value};

pub fn builtin_doc(
    _rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_string(args.first())?;
    validate_doc_path(path)?;
    Ok(ExecFlow::Value(Value::DocRef(DocRef {
        path: path.to_string(),
    })))
}

pub fn builtin_col(
    _rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_string(args.first())?;
    validate_collection_path(path)?;
    Ok(ExecFlow::Value(Value::CollectionRef(CollectionRef {
        path: path.to_string(),
    })))
}

pub fn builtin_col_group(
    _rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let id = expect_string(args.first())?;
    validate_collection_group_id(id)?;
    Ok(ExecFlow::Value(Value::CollectionGroupRef(
        CollectionGroupRef { id: id.to_string() },
    )))
}

pub fn builtin_get(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_doc_path(args.first())?;
    rt.check_wall_clock()?;
    // Evaluating the argument may have staged a write since the call was checked.
    rt.staging.check(Operation::Get)?;
    let document = match rt.staging {
        Staging::Transaction(_) => rt.services.firestore.transaction_get(path),
        _ => rt.services.firestore.get(path),
    };
    let v = document.map_err(backend_err)?.unwrap_or(Value::Nil);
    // `get` only reads, so a deadline that fires afterwards cannot invalidate
    // work the script already observed.
    rt.check_wall_clock()?;
    Ok(ExecFlow::Value(v))
}

pub fn builtin_set(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let mut args = args.into_iter();
    let path = expect_doc_path(args.next().as_ref())?.to_string();
    let data = expect_map(args.next())?;
    let merge = match (args.next(), kwargs.get("merge")) {
        (_, Some(Value::Bool(v))) => *v,
        (Some(Value::Bool(v)), None) => v,
        (None, None) => false,
        _ => return Err("set merge must be bool".into()),
    };
    // merge set のキーは update と同じ field path なので、Map 深さの起点を
    // セグメント数から決める。replacement set はリテラル名として扱う。
    validate_write_data(&data, merge)?;
    if merge {
        validate_merge_set_expansion(&data)?;
    }
    rt.dispatch_write(WriteOp::Set { path, data, merge })?;
    Ok(ExecFlow::Value(Value::Nil))
}

pub fn builtin_update(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let mut args = args.into_iter();
    let path = expect_doc_path(args.next().as_ref())?.to_string();
    let data = expect_map(args.next())?;
    validate_write_data(&data, true)?;
    rt.dispatch_write(WriteOp::Update { path, data })?;
    Ok(ExecFlow::Value(Value::Nil))
}

pub fn builtin_delete(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_doc_path(args.first())?.to_string();
    rt.dispatch_write(WriteOp::Delete { path })?;
    Ok(ExecFlow::Value(Value::Nil))
}

pub fn builtin_batch(
    rt: &mut Evaluator<'_>,
    _args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let Some(stmts) = block else {
        return Err(RuntimeError::RequiresBlock("batch".to_string()).into());
    };
    if !stmts.params.is_empty() {
        return Err(RuntimeError::BlockTakesNoParameters("batch".to_string()).into());
    }
    let (flow, writes) = rt.run_staged_block(BlockKind::Batch, &stmts.body)?;
    rt.services.firestore.apply(writes).map_err(backend_err)?;
    Ok(flow)
}

/// Rolls the transaction back on every way out of its block but a commit, a
/// panic included. The backend would refuse to begin another one.
struct RollbackGuard<'guard, 'runtime>(&'guard mut Evaluator<'runtime>);

impl Drop for RollbackGuard<'_, '_> {
    fn drop(&mut self) {
        self.0.roll_back_open_transaction();
    }
}

pub fn builtin_transaction(
    rt: &mut Evaluator<'_>,
    _args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let Some(stmts) = block else {
        return Err(RuntimeError::RequiresBlock("transaction".to_string()).into());
    };
    if !stmts.params.is_empty() {
        return Err(RuntimeError::BlockTakesNoParameters("transaction".to_string()).into());
    }
    // An earlier block may have failed to roll back.
    rt.roll_back_open_transaction();
    rt.check_wall_clock()?;
    rt.services
        .firestore
        .begin_transaction()
        .map_err(backend_err)?;
    let guard = RollbackGuard(rt);
    let rt = &mut *guard.0;
    let (flow, writes) = rt.run_staged_block(BlockKind::Transaction, &stmts.body)?;
    rt.services
        .firestore
        .commit_transaction(writes)
        .map_err(backend_err)?;
    rt.staging.transaction_closed();
    Ok(flow)
}
