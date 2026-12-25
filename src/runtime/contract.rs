use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::error::Error;

use crate::ast::{Block, CallArg, FuncParam};
use crate::runtime::error::RuntimeError;
use crate::value::Value;

/// The fewest and the most arguments of a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arity {
    pub min: usize,
    pub max: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BlockPolicy {
    Forbidden,
    Required,
}

/// What a call of a builtin function or of a method may pass.
#[derive(Clone, Copy)]
pub struct CallContract {
    pub positional: Arity,
    /// The name of the last argument, if a call may pass it by its name.
    pub keyword: Option<&'static str>,
    pub block: BlockPolicy,
}

impl CallContract {
    pub const fn range(min: usize, max: usize) -> Self {
        Self {
            positional: Arity { min, max },
            keyword: None,
            block: BlockPolicy::Forbidden,
        }
    }

    pub const fn exact(count: usize) -> Self {
        Self::range(count, count)
    }

    pub const fn any() -> Self {
        Self::range(0, usize::MAX)
    }

    /// One more argument, which a call may leave out or pass by its name.
    pub const fn with_optional(mut self, name: &'static str) -> Self {
        self.positional.max += 1;
        self.keyword = Some(name);
        self
    }

    pub const fn requiring_block(mut self) -> Self {
        self.block = BlockPolicy::Required;
        self
    }
}

pub fn validate_unique_keywords(args: &[CallArg]) -> Result<(), Box<dyn Error>> {
    let mut seen = BTreeSet::<&str>::new();
    for arg in args {
        if let CallArg::Keyword { name, .. } = arg {
            if !seen.insert(name.as_str()) {
                return Err(RuntimeError::DuplicateKeywordArgument(name.clone()).into());
            }
        }
    }
    Ok(())
}

pub fn positional_arg_count(args: &[CallArg]) -> usize {
    args.iter()
        .filter(|arg| matches!(arg, CallArg::Positional(_)))
        .count()
}

pub fn validate_unique_params(params: &[String], kind: &str) -> Result<(), Box<dyn Error>> {
    let mut seen = HashSet::with_capacity(params.len());
    for param in params {
        if !seen.insert(param.as_str()) {
            return Err(RuntimeError::DuplicateParam {
                kind: kind.to_string(),
                name: param.clone(),
            }
            .into());
        }
    }
    Ok(())
}

/// Hand-built ASTs can reach `eval_program` without passing the parser.
pub fn validate_func_params(params: &[FuncParam], kind: &str) -> Result<(), Box<dyn Error>> {
    let mut seen = HashSet::with_capacity(params.len());
    let mut seen_default = false;
    for param in params {
        if !seen.insert(param.name.as_str()) {
            return Err(RuntimeError::DuplicateParam {
                kind: kind.to_string(),
                name: param.name.clone(),
            }
            .into());
        }
        if param.default.is_some() {
            seen_default = true;
        } else if seen_default {
            return Err("parameter without default cannot follow parameter with default".into());
        }
    }
    Ok(())
}

pub fn keyword_names(args: &[CallArg]) -> BTreeMap<String, Value> {
    args.iter()
        .filter_map(|arg| match arg {
            CallArg::Keyword { name, .. } => Some((name.clone(), Value::Nil)),
            _ => None,
        })
        .collect()
}

pub fn validate_user_call_contract(
    name: &str,
    params: &[FuncParam],
    args: &[CallArg],
    block: Option<&Block>,
) -> Result<(), Box<dyn Error>> {
    if block.is_some() {
        return Err(RuntimeError::BlockNotAllowed(name.to_string()).into());
    }
    let has_keywords = args
        .iter()
        .any(|arg| matches!(arg, CallArg::Keyword { .. }));
    if !has_keywords {
        let pos_len = args.len();
        if pos_len > params.len() {
            return Err(RuntimeError::TooManyPositionalArgs.into());
        }
        for param in &params[pos_len..] {
            if param.default.is_none() {
                return Err(RuntimeError::MissingArgument(param.name.clone()).into());
            }
        }
        return Ok(());
    }
    let positional_count = positional_arg_count(args);
    if positional_count > params.len() {
        return Err(RuntimeError::TooManyPositionalArgs.into());
    }
    let mut kwargs = keyword_names(args);
    let mut idx = 0;
    for param in params {
        if idx < positional_count {
            if kwargs.contains_key(&param.name) {
                return Err(RuntimeError::DuplicateArgument(param.name.clone()).into());
            }
            idx += 1;
            continue;
        }
        if kwargs.remove(&param.name).is_some() {
            continue;
        }
        if param.default.is_some() {
            continue;
        }
        return Err(RuntimeError::MissingArgument(param.name.clone()).into());
    }
    if !kwargs.is_empty() {
        let keys: Vec<String> = kwargs.keys().cloned().collect();
        return Err(RuntimeError::UnknownKeywordArguments(keys).into());
    }
    Ok(())
}

pub fn validate_call_contract(
    name: &str,
    positional_len: usize,
    kwargs: &BTreeMap<String, Value>,
    block: Option<&Block>,
    contract: CallContract,
) -> Result<(), Box<dyn Error>> {
    let Arity { min, max } = contract.positional;
    if let Some(keyword) = contract.keyword {
        // Before the count, so that a value passed in both ways is always called that.
        if positional_len >= max && kwargs.contains_key(keyword) {
            return Err(RuntimeError::DuplicateArgument(keyword.to_string()).into());
        }
    }
    if !(min..=max).contains(&positional_len) {
        return Err(RuntimeError::PositionalArityMismatch {
            name: name.to_string(),
            min,
            max,
            actual: positional_len,
        }
        .into());
    }

    let unknown: Vec<String> = kwargs
        .keys()
        .filter(|key| contract.keyword != Some(key.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return Err(RuntimeError::UnknownKeywordArguments(unknown).into());
    }

    match (contract.block, block) {
        (BlockPolicy::Forbidden, Some(_)) => {
            Err(RuntimeError::BlockNotAllowed(name.to_string()).into())
        }
        (BlockPolicy::Required, None) => Err(RuntimeError::RequiresBlock(name.to_string()).into()),
        _ => Ok(()),
    }
}

pub fn check_block_arity(block: &Block, yielded: usize) -> Result<(), Box<dyn Error>> {
    if block.params.len() != yielded {
        Err(RuntimeError::WrongBlockArity {
            expected: block.params.len(),
            got: yielded,
        }
        .into())
    } else {
        Ok(())
    }
}
