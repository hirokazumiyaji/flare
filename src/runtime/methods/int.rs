use std::error::Error;

use crate::ast::Block;
use crate::runtime::contract::CallContract;
use crate::runtime::evaluator::{Evaluator, ExecFlow};
use crate::value::Value;

use super::MethodTable;

pub const INT_METHODS: &MethodTable = &[
    ("times", CallContract::exact(0).with_block(0, 1)),
    ("to_i", CallContract::exact(0)),
];

pub fn eval_int_method(
    rt: &mut Evaluator<'_>,
    n: i64,
    name: &str,
    block: Option<&Block>,
) -> Result<ExecFlow, Box<dyn Error>> {
    match (name, block) {
        ("times", Some(block)) => {
            for i in 0..n {
                rt.consume_loop_iteration()?;
                match rt.call_block(block, [Value::Int(i)])? {
                    ExecFlow::Value(_) => {}
                    flow @ ExecFlow::Return(_) => return Ok(flow),
                }
            }
            Ok(ExecFlow::Value(Value::Int(n)))
        }
        _ => unreachable!("no contract for {name}"),
    }
}
