//! Random scripts, and what they do according to the specification: scopes,
//! functions, blocks and errors (§5), `batch` and `transaction` (§8), steps and
//! loop iterations (§13). The interpreter shares no code with the crate.
//!
//! Every expression of a script is an Int, so a script fails only for a reason
//! that the model knows as well.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};
use std::mem;
use std::ops::Range;

use flare::ErrorKind;

const DOCUMENTS: usize = 3;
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
    /// Counts in a document, because a script cannot reassign a variable.
    While(usize, i64, Block),
    Try(Block, Block),
    Raise(usize),
    Get(usize),
    Write(Write, usize, Box<Expr>),
    Commit(Commit, Block),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Write {
    Set,
    Increment,
    Update,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Commit {
    Batch,
    Transaction,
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
            Self::While(document, limit, body) => write!(
                f,
                "((while {} < {limit} {{ {}; {body} }}) || 0)",
                Self::Get(*document),
                Self::Write(Write::Increment, *document, Box::new(Self::Int(1))),
            ),
            Self::Try(body, handler) => {
                write!(f, "(try {{ {body} }} rescue |e| {{ {handler} }})")
            }
            Self::Raise(message) => write!(f, "(raise(\"{}\") || 0)", "!".repeat(*message)),
            Self::Get(document) => write!(f, "(get(\"d/{document}\") || {{n: 0}}).n"),
            Self::Write(write, document, value) => match write {
                Write::Set => write!(f, "(set(\"d/{document}\", {{n: {value}}}) || 0)"),
                Write::Increment => write!(
                    f,
                    "(set(\"d/{document}\", {{n: increment({value})}}, merge: true) || 0)"
                ),
                Write::Update => write!(f, "(update(\"d/{document}\", {{n: {value}}}) || 0)"),
                Write::Delete => write!(f, "(delete(\"d/{document}\") || {value})"),
            },
            Self::Commit(Commit::Batch, body) => write!(f, "batch {{ {body} }}"),
            Self::Commit(Commit::Transaction, body) => write!(f, "transaction {{ {body} }}"),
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
    in_commit: bool,
}

impl Script {
    pub fn new(choices: &[u8]) -> Self {
        let mut generator = Generator {
            choices: choices.iter(),
            visible: Vec::new(),
            callable: 0..0,
            in_rescue: false,
            in_commit: false,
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
        let document = |g: &mut Self| g.pick(DOCUMENTS);
        let Some(depth) = depth.checked_sub(1) else {
            return match self.pick(8) {
                0..=2 => Expr::Int(self.int()),
                3 => Expr::Get(document(self)),
                4 if self.in_rescue => Expr::Message,
                _ if self.seldom() => Expr::Var(self.any_name()),
                _ => {
                    let index = self.pick(self.visible.len());
                    Expr::Var(self.visible[index].clone())
                }
            };
        };
        let value = |g: &mut Self| Box::new(g.expr(depth));
        match self.pick(32) {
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
            16 if !self.in_commit || self.seldom() => {
                self.scope(|g| Expr::While(document(g), g.pick(4) as i64, g.block(depth)))
            }
            17 => Expr::Raise(self.pick(4)),
            18..=24 => {
                let write = [Write::Set, Write::Increment, Write::Update, Write::Delete];
                Expr::Write(write[self.pick(4)], document(self), value(self))
            }
            25..=28 if !self.in_commit || self.seldom() => {
                let commit = [Commit::Batch, Commit::Transaction][self.pick(2)];
                let outer = mem::replace(&mut self.in_commit, true);
                let body = self.scope(|g| g.block(depth));
                self.in_commit = outer;
                Expr::Commit(commit, body)
            }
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

/// The field `n` of the documents `d/0`, `d/1` and `d/2`.
pub type Documents = BTreeMap<usize, i64>;
/// The kind of a write, its document, and the value that it carries.
type StagedWrite = (Write, usize, i64);

struct Run<'a> {
    script: &'a Script,
    documents: &'a mut Documents,
    limits: Counters,
    used: Counters,
    /// The global scope first.
    scopes: Vec<BTreeMap<String, i64>>,
    /// The writes of the open block.
    staged: Option<(Commit, Vec<StagedWrite>)>,
}

impl Script {
    /// The result, and what the script has used of the limits.
    pub fn run(
        &self,
        documents: &mut Documents,
        limits: Counters,
    ) -> (Result<i64, Failure>, Counters) {
        let mut run = Run {
            script: self,
            documents,
            limits,
            used: Counters { steps: 0, loops: 0 },
            scopes: vec![BTreeMap::new()],
            staged: None,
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
            Expr::While(document, limit, body) => {
                let mut last = 0;
                while self.get(*document)? < *limit {
                    self.iteration()?;
                    self.step()?;
                    self.write(Write::Increment, *document, 1)?;
                    last = self.scoped(&[], body)?;
                }
                Ok(last)
            }
            Expr::Try(body, handler) => {
                let before = self.staged.as_ref().map_or(0, |(_, writes)| writes.len());
                match self.scoped(&[], body) {
                    Err(Stop::Failure(failure)) if failure.kind != ErrorKind::Budget => {
                        if let Some((_, writes)) = &mut self.staged {
                            writes.truncate(before);
                        }
                        let message = failure.message.chars().count() as i64;
                        self.scoped(&[("e", message)], handler)
                    }
                    result => result,
                }
            }
            Expr::Raise(message) => Err(Stop::new(ErrorKind::Runtime, "!".repeat(*message))),
            Expr::Get(document) => self.get(*document),
            Expr::Write(Write::Delete, document, value) => {
                self.write(Write::Delete, *document, 0)?;
                self.expr(value)
            }
            Expr::Write(write, document, value) => {
                let value = self.expr(value)?;
                self.write(*write, *document, value)
            }
            Expr::Commit(commit, body) => {
                if self.staged.is_some() {
                    let message = match commit {
                        Commit::Batch => "nested batch is not allowed",
                        Commit::Transaction => "nested transaction is not allowed",
                    };
                    return Err(Stop::new(ErrorKind::Runtime, message));
                }
                self.staged = Some((*commit, Vec::new()));
                let result = self.scoped(&[], body);
                let (_, writes) = self.staged.take().unwrap();
                if !matches!(result, Err(Stop::Failure(_))) {
                    let mut documents = self.documents.clone();
                    for write in writes {
                        apply(&mut documents, write)?;
                    }
                    *self.documents = documents;
                }
                result
            }
        }
    }

    fn get(&self, document: usize) -> Result<i64, Stop> {
        match &self.staged {
            Some((Commit::Batch, _)) => Err(Stop::new(
                ErrorKind::Runtime,
                "get is not allowed inside batch",
            )),
            Some((Commit::Transaction, writes)) if !writes.is_empty() => Err(Stop::new(
                ErrorKind::Runtime,
                "get is not allowed after the first write in a transaction",
            )),
            _ => Ok(self.documents.get(&document).copied().unwrap_or(0)),
        }
    }

    fn write(&mut self, write: Write, document: usize, value: i64) -> Result<i64, Stop> {
        match &mut self.staged {
            Some((_, writes)) => writes.push((write, document, value)),
            None => apply(self.documents, (write, document, value))?,
        }
        Ok(0)
    }
}

fn apply(documents: &mut Documents, (write, document, value): StagedWrite) -> Result<(), Stop> {
    let stored = documents.get(&document).copied();
    let value = match write {
        Write::Set => value,
        Write::Increment => stored.unwrap_or(0).saturating_add(value),
        Write::Update if stored.is_some() => value,
        Write::Update => {
            let message = format!("document not found: d/{document}");
            return Err(Stop::new(ErrorKind::Backend, message));
        }
        Write::Delete => {
            documents.remove(&document);
            return Ok(());
        }
    };
    documents.insert(document, value);
    Ok(())
}
