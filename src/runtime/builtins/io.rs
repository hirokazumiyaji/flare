use std::error::Error;
use std::io::Write;

use crate::ast::Block;
use crate::error::BudgetError;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::runtime::expect_string;
use crate::value::{BuiltinModule, Value};

pub fn builtin_io_args(
    rt: &mut Evaluator<'_>,
    _args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    Ok(ExecFlow::Value(Value::Array(rt.script_args.clone())))
}

pub fn builtin_io_print(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let mut out = std::io::stdout().lock();
    for value in &args {
        write!(out, "{}", rt.display(value)?)?;
    }
    out.flush()?;
    Ok(ExecFlow::Value(Value::Nil))
}

pub fn builtin_io_warn(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    write_lines(rt, &args, &mut std::io::stderr().lock())
}

pub(super) fn write_lines(
    rt: &Evaluator<'_>,
    args: &[Value],
    out: &mut impl Write,
) -> Result<ExecFlow, Box<dyn Error>> {
    for value in args {
        writeln!(out, "{}", rt.display(value)?)?;
    }
    Ok(ExecFlow::Value(Value::Nil))
}

pub fn builtin_io_file(
    _rt: &mut Evaluator<'_>,
    _args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    Ok(ExecFlow::Value(Value::Module(BuiltinModule::File)))
}

/// Promote a budget-origin error produced by `io/*` or [`LimitedWriter`] to a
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

pub fn builtin_file_read(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path_str = expect_string(args.first())?;
    let binary = match args.get(1) {
        Some(Value::Bool(binary)) => *binary,
        None => false,
        Some(_) => return Err("File.read binary must be bool".into()),
    };
    let path = std::path::Path::new(path_str);
    let max_bytes = rt.state.limits.max_file_io_bytes;
    let data = rt
        .services
        .io
        .read(path, max_bytes)
        .map_err(promote_resource_limit)?;
    if binary {
        return Ok(ExecFlow::Value(Value::Bytes(data.into())));
    }
    Ok(ExecFlow::Value(match String::from_utf8(data) {
        Ok(text) => Value::from(text),
        Err(error) => Value::Bytes(error.into_bytes().into()),
    }))
}

pub fn builtin_file_write(
    rt: &mut Evaluator<'_>,
    args: Vec<Value>,
    _block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    let path_str = expect_string(args.first())?;
    let path = std::path::Path::new(path_str);
    let bytes: &[u8] = match &args[1] {
        Value::Str(s) => s.as_bytes(),
        Value::Bytes(b) => b,
        _ => return Err("File.write expects str or bytes content".into()),
    };
    let max_bytes = rt.state.limits.max_file_io_bytes;
    rt.services
        .io
        .write(path, bytes, max_bytes)
        .map_err(promote_resource_limit)?;
    Ok(ExecFlow::Value(Value::Int(bytes.len() as i64)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProjectConfig, Runtime, Services};

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "closed",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn line_writer_propagates_write_errors() {
        let mut runtime = Runtime::from_services(Services::empty(ProjectConfig::default()));
        let error = write_lines(&runtime.evaluator(), &[Value::Int(1)], &mut FailingWriter)
            .err()
            .unwrap();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert_eq!(error.to_string(), "closed");
    }
}
