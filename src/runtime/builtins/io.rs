use std::collections::BTreeMap;
use std::error::Error;

use crate::ast::Block;
use crate::error::BudgetError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::runtime::expect_string;
use crate::value::{validate_value_limits_with_bytes, BuiltinModule, Value};

pub fn builtin_io_file(
    _rt: &mut Evaluator<'_>,
    _args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    Ok(ExecFlow::Value(Value::Module(BuiltinModule::File)))
}

/// Promote a budget-origin error produced by `io/*` or `BoundedWriter` to a
/// top-level [`BudgetError`] so `try/rescue` cannot swallow an engine budget
/// breach. Any ordinary IO or codec error is returned unchanged. Classification
/// is purely typed: the chain is walked with `Error::source` so a `BudgetError`
/// wrapped by `serde` or `std::io::Error` is still recognised.
pub(super) fn promote_resource_limit(e: Box<dyn Error>) -> Box<dyn Error> {
    if let Some(budget) = find_budget_error(&*e) {
        return budget.clone().into();
    }
    e
}

fn find_budget_error<'a>(e: &'a (dyn Error + 'static)) -> Option<&'a BudgetError> {
    let mut current: Option<&(dyn Error + 'static)> = Some(e);
    while let Some(err) = current {
        if let Some(budget) = err.downcast_ref::<BudgetError>() {
            return Some(budget);
        }
        // `io::Error::source` skips the error it wraps.
        if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
            if let Some(inner) = io_err.get_ref() {
                if let Some(budget) = inner.downcast_ref::<BudgetError>() {
                    return Some(budget);
                }
            }
        }
        current = err.source();
    }
    None
}

/// Validate a builtin's result against the value budgets and promote the
/// validator's plain-string errors to `BudgetError`, so `try/rescue` cannot
/// swallow an engine budget breach.
pub(super) fn validate_value_budget(
    rt: &Evaluator<'_>,
    value: &Value,
) -> Result<(), Box<dyn Error>> {
    validate_value_limits_with_bytes(
        value,
        rt.state.limits.max_value_depth,
        rt.state.limits.max_value_nodes,
        rt.state.limits.max_string_bytes,
        rt.state.limits.max_bytes_size,
        rt.state.limits.max_value_bytes,
    )
    .map_err(|e| BudgetError::new(e.to_string()))?;
    Ok(())
}

pub fn builtin_file_read(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path_str = expect_string(args.first())?;
    let path = std::path::Path::new(path_str);
    let max_bytes = rt.state.limits.max_file_io_bytes;
    let data = rt
        .services
        .io
        .read(path, max_bytes)
        .map_err(promote_resource_limit)?;
    let val = match String::from_utf8(data) {
        Ok(s) => Value::from(s),
        Err(e) => Value::Bytes(e.into_bytes()),
    };
    validate_value_budget(rt, &val)?;
    Ok(ExecFlow::Value(val))
}

pub fn builtin_file_write(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _kwargs: BTreeMap<String, Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path_str = expect_string(args.first())?;
    let path = std::path::Path::new(path_str);
    let content = args.get(1).ok_or("expected content argument")?;
    let bytes: &[u8] = match content {
        Value::Str(s) => s.as_bytes(),
        Value::Bytes(b) => b.as_slice(),
        _ => return Err("File.write expects str or bytes content".into()),
    };
    let max_bytes = rt.state.limits.max_file_io_bytes;
    rt.services
        .io
        .write(path, bytes, max_bytes)
        .map_err(promote_resource_limit)?;
    Ok(ExecFlow::Value(Value::Int(bytes.len() as i64)))
}

pub struct BoundedWriter<W> {
    inner: W,
    written: usize,
    max_bytes: Option<usize>,
    limit_template: &'static str,
}

impl<W> BoundedWriter<W> {
    pub fn new(inner: W, max_bytes: Option<usize>, limit_template: &'static str) -> Self {
        Self {
            inner,
            written: 0,
            max_bytes,
            limit_template,
        }
    }

    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: std::io::Write> std::io::Write for BoundedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(limit) = self.max_bytes {
            if self.written.saturating_add(buf.len()) > limit {
                return Err(std::io::Error::other(BudgetError::new(
                    self.limit_template.replace("{}", &limit.to_string()),
                )));
            }
        }
        let n = self.inner.write(buf)?;
        self.written += n;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
