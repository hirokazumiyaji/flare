use std::collections::{BTreeSet, HashSet};
use std::error::Error;

use crate::ast::{Block, CallArg, FuncParam};
use crate::runtime::error::RuntimeError;

/// The fewest and the most arguments of a call, or parameters of a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arity {
    pub min: usize,
    pub max: usize,
}

#[derive(Clone, Copy)]
pub struct BlockContract {
    pub arity: Arity,
    pub required: bool,
}

/// What a call of a builtin function or of a method may pass.
#[derive(Clone, Copy)]
pub struct CallContract {
    pub positional: Arity,
    /// The name of the last positional argument, if it can also be named.
    pub keyword: Option<&'static str>,
    pub keyword_only: Option<(&'static str, &'static str)>,
    pub block: Option<BlockContract>,
}

impl CallContract {
    pub const fn range(min: usize, max: usize) -> Self {
        Self {
            positional: Arity { min, max },
            keyword: None,
            keyword_only: None,
            block: None,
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

    pub const fn with_keyword_only(mut self, name: &'static str, default: &'static str) -> Self {
        self.keyword_only = Some((name, default));
        self
    }

    pub const fn with_block(mut self, min: usize, max: usize) -> Self {
        self.block = Some(BlockContract {
            arity: Arity { min, max },
            required: true,
        });
        self
    }

    pub const fn with_optional_block(mut self, min: usize, max: usize) -> Self {
        self.block = Some(BlockContract {
            arity: Arity { min, max },
            required: false,
        });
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

fn keyword_names(args: &[CallArg]) -> BTreeSet<&str> {
    args.iter()
        .filter_map(|arg| match arg {
            CallArg::Keyword { name, .. } => Some(name.as_str()),
            CallArg::Positional(_) => None,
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
    let positional_count = positional_arg_count(args);
    if positional_count > params.len() {
        return Err(RuntimeError::TooManyPositionalArgs.into());
    }
    let mut keywords = keyword_names(args);
    let mut missing = None;
    for (index, param) in params.iter().enumerate() {
        let by_keyword = keywords.remove(param.name.as_str());
        if index < positional_count {
            if by_keyword {
                return Err(RuntimeError::DuplicateArgument(param.name.clone()).into());
            }
        } else if !by_keyword && param.default.is_none() {
            missing = missing.or(Some(param));
        }
    }
    // Before a missing argument, which a misspelled name also causes.
    reject_unknown_keywords(keywords)?;
    match missing {
        Some(param) => Err(RuntimeError::MissingArgument(param.name.clone()).into()),
        None => Ok(()),
    }
}

fn reject_unknown_keywords(names: BTreeSet<&str>) -> Result<(), Box<dyn Error>> {
    if names.is_empty() {
        return Ok(());
    }
    let names = names.into_iter().map(str::to_string).collect();
    Err(RuntimeError::UnknownKeywordArguments(names).into())
}

/// Checks a call of a builtin function or of a method. `label` names it in an error.
pub fn validate_call_contract(
    label: impl Fn() -> String,
    contract: &CallContract,
    args: &[CallArg],
    block: Option<&Block>,
) -> Result<(), Box<dyn Error>> {
    let Arity { min, max } = contract.positional;
    let actual = positional_arg_count(args);
    let mut keywords = keyword_names(args);
    if let Some((name, _)) = contract.keyword_only {
        keywords.remove(name);
    }
    if let Some(keyword) = contract.keyword {
        // Before the count, so that a value passed in both ways is always called that.
        if keywords.remove(keyword) && actual >= max {
            return Err(RuntimeError::DuplicateArgument(keyword.to_string()).into());
        }
    }
    if !(min..=max).contains(&actual) {
        return Err(RuntimeError::PositionalArityMismatch {
            name: label(),
            min,
            max,
            actual,
        }
        .into());
    }
    reject_unknown_keywords(keywords)?;
    match (contract.block, block) {
        (None, None) => Ok(()),
        (None, Some(_)) => Err(RuntimeError::BlockNotAllowed(label()).into()),
        (Some(BlockContract { required: true, .. }), None) => {
            Err(RuntimeError::RequiresBlock(label()).into())
        }
        (Some(_), None) => Ok(()),
        (
            Some(BlockContract {
                arity: Arity { min, max },
                ..
            }),
            Some(block),
        ) => {
            let expected = block.params.len();
            if max == 0 && expected > 0 {
                return Err(RuntimeError::BlockTakesNoParameters(label()).into());
            }
            if !(min..=max).contains(&expected) {
                return Err(RuntimeError::WrongBlockArity { expected, got: max }.into());
            }
            validate_unique_params(&block.params, "block")
        }
    }
}
