//! Random scripts, and what they do according to the specification: scopes,
//! functions, blocks and errors (§5), steps and loop iterations (§13). The
//! interpreter shares no code with the crate.
//!
//! Every expression of a script is an Int, so a script fails only for a reason
//! that the model knows as well.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};
use std::mem;
use std::ops::Range;

use flare::ErrorKind;

/// So few that different scopes use the same names.
const NAMES: usize = 8;

/// The last statement is an expression, the value of the block.
#[derive(Debug, Clone)]
struct Block(Vec<Stmt>);

#[derive(Debug, Clone)]
enum Stmt {
    Let(String, Expr),
    Return(Expr),
    Value(Expr),
}

#[derive(Debug, Clone)]
enum Expr {
    Int(i64),
    Var(String),
    /// The length of the message that the innermost `rescue` caught.
    Message,
    Add(Box<Expr>, Box<Expr>),
    /// `if left < right`
    If(Box<Expr>, Box<Expr>, Block, Block),
    Call(usize, Box<Expr>),
    Times(i64, [String; 1], Block),
    LastOfMap(i64, [String; 1], Block),
    Reduce(i64, [String; 2], Block),
    Try(Block, Block),
    Raise(usize),
}

#[derive(Debug, Clone)]
pub struct Script {
    /// The parameter and the body of `f0`, `f1`, ...
    functions: Vec<([String; 1], Block)>,
    main: Block,
}

impl Display for Script {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        for (index, ([parameter], body)) in self.functions.iter().enumerate() {
            writeln!(f, "fn f{index}({parameter}) {{ {body} }}")?;
        }
        write!(f, "{}", self.main)
    }
}

impl Display for Block {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        for (index, stmt) in self.0.iter().enumerate() {
            f.write_str(if index > 0 { "; " } else { "" })?;
            match stmt {
                Stmt::Let(name, value) => write!(f, "{name} = {value}")?,
                Stmt::Return(value) => write!(f, "return {value}")?,
                Stmt::Value(value) => write!(f, "{value}")?,
            }
        }
        Ok(())
    }
}

impl Display for Expr {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        match self {
            Self::Int(value) => write!(f, "{value}"),
            Self::Var(name) => write!(f, "{name}"),
            Self::Message => write!(f, "e.message.len()"),
            Self::Add(left, right) => write!(f, "({left} + {right})"),
            Self::If(left, right, then, otherwise) => {
                write!(
                    f,
                    "(if ({left} < {right}) {{ {then} }} else {{ {otherwise} }})"
                )
            }
            Self::Call(function, argument) => write!(f, "f{function}({argument})"),
            Self::Times(n, [item], body) => write!(f, "{n}.times {{ |{item}| {body} }}"),
            Self::LastOfMap(n, [item], body) => {
                write!(f, "(range({n}).map {{ |{item}| {body} }}.last() || 0)")
            }
            Self::Reduce(n, [total, item], body) => {
                write!(f, "range({n}).reduce(0) {{ |{total}, {item}| {body} }}")
            }
            Self::Try(body, handler) => {
                write!(f, "(try {{ {body} }} rescue |e| {{ {handler} }})")
            }
            Self::Raise(message) => write!(f, "(raise(\"{}\") || 0)", "!".repeat(*message)),
        }
    }
}

/// Makes a script out of random bytes. It knows which names a statement can
/// see and uses others only now and then, or hardly any script would run to
/// the end. proptest shrinks the bytes, and zeros make the shortest script.
struct Generator<'a> {
    choices: std::slice::Iter<'a, u8>,
    visible: Vec<String>,
    /// The functions that may be called: never the caller, so all calls end.
    callable: Range<usize>,
    in_rescue: bool,
}

impl Script {
    pub fn new(choices: &[u8]) -> Self {
        let mut generator = Generator {
            choices: choices.iter(),
            visible: Vec::new(),
            callable: 0..0,
            in_rescue: false,
        };
        let globals: Vec<_> = (0..2)
            .map(|_| Stmt::Let(generator.new_name(), Expr::Int(generator.int())))
            .collect();
        let count = generator.pick(4);
        generator.callable = 0..count;
        let Block(rest) = generator.scope(|g| g.block(4));
        let functions = (0..count)
            .map(|index| {
                generator.callable = index + 1..count;
                generator.scope(|g| (g.parameters(), g.block(3)))
            })
            .collect();
        Self {
            functions,
            main: Block([globals, rest].concat()),
        }
    }
}

impl Generator<'_> {
    fn pick(&mut self, options: usize) -> usize {
        self.choices
            .next()
            .map_or(0, |byte| usize::from(*byte) % options)
    }

    fn int(&mut self) -> i64 {
        match self.pick(8) {
            7 => i64::MAX,
            small => small as i64 % 4,
        }
    }

    /// For what ends most scripts at once, such as an undefined variable.
    fn seldom(&mut self) -> bool {
        self.pick(16) == 15
    }

    fn scope<T>(&mut self, inner: impl FnOnce(&mut Self) -> T) -> T {
        let outer = self.visible.len();
        let value = inner(self);
        self.visible.truncate(outer);
        value
    }

    /// They may have the names of visible variables.
    fn parameters<const N: usize>(&mut self) -> [String; N] {
        let first = self.pick(NAMES);
        let names = std::array::from_fn(|index| format!("v{}", (first + index) % NAMES));
        self.visible.extend_from_slice(&names);
        names
    }

    fn any_name(&mut self) -> String {
        format!("v{}", self.pick(NAMES))
    }

    /// Seldom one that is taken.
    fn new_name(&mut self) -> String {
        let names = (0..NAMES).map(|index| format!("v{index}"));
        let free: Vec<_> = names.filter(|name| !self.visible.contains(name)).collect();
        let name = if free.is_empty() || self.seldom() {
            self.any_name()
        } else {
            free[self.pick(free.len())].clone()
        };
        self.visible.push(name.clone());
        name
    }

    fn block(&mut self, depth: usize) -> Block {
        let mut stmts = Vec::new();
        for _ in 0..self.pick(4) {
            stmts.push(match self.pick(8) {
                0..=3 => {
                    let value = self.expr(depth);
                    Stmt::Let(self.new_name(), value)
                }
                7 => Stmt::Return(self.expr(depth)),
                _ => Stmt::Value(self.expr(depth)),
            });
        }
        stmts.push(Stmt::Value(self.expr(depth)));
        Block(stmts)
    }

    fn expr(&mut self, depth: usize) -> Expr {
        let Some(depth) = depth.checked_sub(1) else {
            return match self.pick(8) {
                0..=3 => Expr::Int(self.int()),
                4 if self.in_rescue => Expr::Message,
                _ if self.seldom() => Expr::Var(self.any_name()),
                _ => {
                    let index = self.pick(self.visible.len());
                    Expr::Var(self.visible[index].clone())
                }
            };
        };
        let value = |g: &mut Self| Box::new(g.expr(depth));
        match self.pick(20) {
            0..=3 => self.expr(0),
            4..=6 => Expr::Add(value(self), value(self)),
            7..=9 => Expr::If(
                value(self),
                value(self),
                self.block(depth),
                self.block(depth),
            ),
            10..=12 if !self.callable.is_empty() => {
                let function = self.callable.start + self.pick(self.callable.len());
                Expr::Call(function, value(self))
            }
            13 => self.scope(|g| Expr::Times(g.pick(4) as i64, g.parameters(), g.block(depth))),
            14 => self.scope(|g| Expr::LastOfMap(g.pick(4) as i64, g.parameters(), g.block(depth))),
            15 => self.scope(|g| Expr::Reduce(g.pick(4) as i64, g.parameters(), g.block(depth))),
            16 => Expr::Raise(self.pick(4)),
            _ => {
                let mut body = self.scope(|g| g.block(depth));
                if self.pick(2) == 1 {
                    body.0.push(Stmt::Value(Expr::Raise(self.pick(4))));
                }
                let outer = mem::replace(&mut self.in_rescue, true);
                let handler = self.scope(|g| g.block(depth));
                self.in_rescue = outer;
                Expr::Try(body, handler)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub kind: ErrorKind,
    pub message: String,
}

enum Stop {
    Return(i64),
    Failure(Failure),
}

impl Stop {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        let message = message.into();
        Self::Failure(Failure { kind, message })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Counters {
    pub steps: u64,
    pub loops: u64,
}

struct Run<'a> {
    script: &'a Script,
    limits: Counters,
    used: Counters,
    /// The global scope first.
    scopes: Vec<BTreeMap<String, i64>>,
}

impl Script {
    /// The result, and what the script has used of the limits.
    pub fn run(&self, limits: Counters) -> (Result<i64, Failure>, Counters) {
        let mut run = Run {
            script: self,
            limits,
            used: Counters { steps: 0, loops: 0 },
            scopes: vec![BTreeMap::new()],
        };
        let result = match run.program() {
            Ok(value) | Err(Stop::Return(value)) => Ok(value),
            Err(Stop::Failure(failure)) => Err(failure),
        };
        (result, run.used)
    }
}

impl Run<'_> {
    fn program(&mut self) -> Result<i64, Stop> {
        for _ in &self.script.functions {
            self.step()?;
        }
        self.block(&self.script.main)
    }

    fn step(&mut self) -> Result<(), Stop> {
        if self.used.steps == self.limits.steps {
            let message = format!("step limit exceeded (max {})", self.limits.steps);
            return Err(Stop::new(ErrorKind::Budget, message));
        }
        self.used.steps += 1;
        Ok(())
    }

    fn iteration(&mut self) -> Result<(), Stop> {
        if self.used.loops == self.limits.loops {
            let message = format!("loop iteration limit exceeded (max {})", self.limits.loops);
            return Err(Stop::new(ErrorKind::Budget, message));
        }
        self.used.loops += 1;
        Ok(())
    }

    fn lookup(&self, name: &str) -> Option<i64> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name))
            .copied()
    }

    fn check_not_taken(&self, name: &str) -> Result<(), Stop> {
        if self.lookup(name).is_some() {
            let message = format!("reassignment is not allowed: {name}");
            return Err(Stop::new(ErrorKind::Runtime, message));
        }
        Ok(())
    }

    fn scoped(&mut self, names: &[(&str, i64)], body: &Block) -> Result<i64, Stop> {
        let scope = names.iter().map(|(name, value)| (name.to_string(), *value));
        self.scopes.push(scope.collect());
        let result = self.block(body);
        self.scopes.pop();
        result
    }

    fn block(&mut self, block: &Block) -> Result<i64, Stop> {
        let mut last = 0;
        for stmt in &block.0 {
            self.step()?;
            match stmt {
                Stmt::Value(value) => last = self.expr(value)?,
                Stmt::Return(value) => return Err(Stop::Return(self.expr(value)?)),
                Stmt::Let(name, value) => {
                    self.check_not_taken(name)?;
                    let value = self.expr(value)?;
                    // An `if` in the value may have defined the name.
                    self.check_not_taken(name)?;
                    self.scopes.last_mut().unwrap().insert(name.clone(), value);
                }
            }
        }
        Ok(last)
    }

    fn expr(&mut self, expr: &Expr) -> Result<i64, Stop> {
        match expr {
            Expr::Int(value) => Ok(*value),
            Expr::Var(name) => self.lookup(name).ok_or_else(|| {
                Stop::new(ErrorKind::Runtime, format!("undefined variable: {name}"))
            }),
            Expr::Message => Ok(self.lookup("e").expect("used in a handler only")),
            Expr::Add(left, right) => {
                let (left, right) = (self.expr(left)?, self.expr(right)?);
                let sum = left.checked_add(right);
                sum.ok_or_else(|| Stop::new(ErrorKind::Runtime, "integer overflow"))
            }
            Expr::If(left, right, then, otherwise) => {
                let taken = self.expr(left)? < self.expr(right)?;
                self.block(if taken { then } else { otherwise })
            }
            Expr::Call(function, argument) => {
                let argument = self.expr(argument)?;
                let ([parameter], body) = &self.script.functions[*function];
                let caller = self.scopes.split_off(1);
                let result = self.scoped(&[(parameter, argument)], body);
                self.scopes.extend(caller);
                match result {
                    Err(Stop::Return(value)) => Ok(value),
                    result => result,
                }
            }
            Expr::Times(n, [item], body) => {
                for index in 0..*n {
                    self.iteration()?;
                    self.scoped(&[(item, index)], body)?;
                }
                Ok(*n)
            }
            Expr::LastOfMap(n, [item], body) => {
                let mut last = 0;
                for index in 0..*n {
                    self.iteration()?;
                    last = self.scoped(&[(item, index)], body)?;
                }
                Ok(last)
            }
            Expr::Reduce(n, [total, item], body) => {
                let mut sum = 0;
                for index in 0..*n {
                    self.iteration()?;
                    sum = self.scoped(&[(total, sum), (item, index)], body)?;
                }
                Ok(sum)
            }
            Expr::Try(body, handler) => match self.scoped(&[], body) {
                Err(Stop::Failure(failure)) if failure.kind != ErrorKind::Budget => {
                    let message = failure.message.chars().count() as i64;
                    self.scoped(&[("e", message)], handler)
                }
                result => result,
            },
            Expr::Raise(message) => Err(Stop::new(ErrorKind::Runtime, "!".repeat(*message))),
        }
    }
}
