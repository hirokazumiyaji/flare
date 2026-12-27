use std::error::Error;

use crate::ast::Block;
use crate::domain::staging::{BlockKind, Operation, Staging};
use crate::firestore::WriteOp;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::runtime::{backend_err, expect_doc_path, expect_map, expect_string};
use crate::value::{CollectionGroupRef, CollectionRef, DocRef, Value};

pub fn builtin_doc(
    _rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_string(args.first())?.parse()?;
    Ok(ExecFlow::Value(Value::DocRef(DocRef { path })))
}

pub fn builtin_col(
    _rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_string(args.first())?.parse()?;
    Ok(ExecFlow::Value(Value::CollectionRef(CollectionRef {
        path,
    })))
}

pub fn builtin_col_group(
    _rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let id = expect_string(args.first())?.parse()?;
    let group = CollectionGroupRef { id };
    Ok(ExecFlow::Value(Value::CollectionGroupRef(group)))
}

pub fn builtin_get(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_doc_path(args.first())?;
    rt.check_wall_clock()?;
    // Evaluating the argument may have staged a write since the call was checked.
    rt.staging.check(Operation::Get)?;
    let document = match rt.staging {
        Staging::Transaction(_) => rt.services.firestore.transaction_get(&path),
        _ => rt.services.firestore.get(&path),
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
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let mut args = args.into_iter();
    let path = expect_doc_path(args.next().as_ref())?;
    let data = expect_map(args.next())?;
    let merge = match args.next() {
        Some(Value::Bool(merge)) => merge,
        Some(_) => return Err("set merge must be bool".into()),
        None => false,
    };
    rt.dispatch_write(match merge {
        true => WriteOp::merge(path, data)?,
        false => WriteOp::set(path, data)?,
    })?;
    Ok(ExecFlow::Value(Value::Nil))
}

pub fn builtin_create(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let mut args = args.into_iter();
    let path = expect_doc_path(args.next().as_ref())?;
    let data = expect_map(args.next())?;
    rt.dispatch_write(WriteOp::create(path, data)?)?;
    Ok(ExecFlow::Value(Value::Nil))
}

pub fn builtin_update(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let mut args = args.into_iter();
    let path = expect_doc_path(args.next().as_ref())?;
    let data = expect_map(args.next())?;
    rt.dispatch_write(WriteOp::update(path, data)?)?;
    Ok(ExecFlow::Value(Value::Nil))
}

pub fn builtin_delete(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path = expect_doc_path(args.first())?;
    rt.dispatch_write(WriteOp::delete(path))?;
    Ok(ExecFlow::Value(Value::Nil))
}

pub fn builtin_batch(
    rt: &mut Evaluator<'_>,
    _args: Vec<Value>,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let block = block.expect("the contract requires a block");
    let (flow, writes) = rt.run_staged_block(BlockKind::Batch, &block.body)?;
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
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let block = block.expect("the contract requires a block");
    // Before the backend begins a transaction that nothing would end.
    rt.staging.check(Operation::Open(BlockKind::Transaction))?;
    // An earlier block may have failed to roll back.
    rt.roll_back_open_transaction();
    rt.check_wall_clock()?;
    rt.services
        .firestore
        .begin_transaction()
        .map_err(backend_err)?;
    let guard = RollbackGuard(rt);
    let rt = &mut *guard.0;
    let (flow, writes) = rt.run_staged_block(BlockKind::Transaction, &block.body)?;
    rt.services
        .firestore
        .commit_transaction(writes)
        .map_err(backend_err)?;
    rt.staging.transaction_closed();
    Ok(flow)
}
