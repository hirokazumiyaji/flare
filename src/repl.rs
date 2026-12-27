use std::cell::RefCell;
use std::error::Error;
use std::io::{BufRead, ErrorKind, Read, Write};
use std::path::PathBuf;

use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::FileHistory;
use rustyline::validate::Validator;
use rustyline::{Config, Context, Editor, Helper};

use crate::auth::mentions_sign_in;
use crate::error::{is_output_closed, FlareError, Span};
use crate::firestore::Firestore;
use crate::lexer::{lex_spanned_with_limits, Token};
use crate::limits::ParserLimits;
use crate::parser::Parser;
use crate::runtime::methods::{type_method_names, VALUE_TYPE_METHODS};
use crate::runtime::Runtime;
use crate::storage::Storage;
use crate::value::{BuiltinModule, Value};

pub const KEYWORDS: &[&str] = &[
    "fn", "return", "if", "else", "while", "try", "rescue", "nil", "true", "false",
];

pub const MODULES: &[&str] = &[
    "Firestore",
    "Auth",
    "Storage",
    "IO",
    "File",
    "JSON",
    "CSV",
    "YAML",
];

pub const REPL_COMMANDS: &[&str] = &["exit", "quit", ":help", ":vars"];

fn module_methods(name: &str) -> Option<Vec<String>> {
    let module = match name {
        "IO.File" => BuiltinModule::File,
        _ => BuiltinModule::from_name(name)?,
    };
    let mut methods: Vec<_> = crate::runtime::builtin_module_methods()
        .into_iter()
        .filter(|(m, _)| *m == module)
        .map(|(_, method)| method.to_string())
        .collect();
    methods.sort_unstable();
    methods.dedup();
    Some(methods)
}

/// Default completion candidates: keywords, module names, runtime builtins,
/// and REPL commands.
pub fn default_candidates() -> Vec<String> {
    let mut candidates = Vec::new();
    for k in KEYWORDS {
        candidates.push((*k).to_string());
    }
    for m in MODULES {
        candidates.push((*m).to_string());
    }
    for b in crate::runtime::builtin_names() {
        candidates.push(b.to_string());
    }
    for c in REPL_COMMANDS {
        candidates.push((*c).to_string());
    }
    candidates.sort();
    candidates.dedup();
    candidates
}

/// Completion helper used by the REPL.
///
/// Both [`FlareHelper::new`] and [`FlareHelper::default`] pre-populate the
/// candidate list with [`default_candidates`] (keywords, module names,
/// runtime builtins, and REPL commands).
pub struct FlareHelper {
    candidates: RefCell<Vec<String>>,
    value_methods: Vec<String>,
}

impl FlareHelper {
    pub fn new() -> Self {
        Self {
            candidates: RefCell::new(default_candidates()),
            value_methods: crate::runtime::value_method_names()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    pub fn set_candidates(&self, candidates: Vec<String>) {
        *self.candidates.borrow_mut() = candidates;
    }
}

impl Default for FlareHelper {
    fn default() -> Self {
        Self::new()
    }
}

impl Completer for FlareHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        if pos > line.len() || !line.is_char_boundary(pos) {
            return Ok((pos, Vec::new()));
        }
        let sub = &line[..pos];
        let start = sub
            .strip_suffix('?')
            .unwrap_or(sub)
            .char_indices()
            .rfind(|(_, c)| !c.is_alphanumeric() && *c != '_')
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        let start = if sub[..start].trim_start() == ":" {
            start - 1
        } else {
            start
        };
        let prefix = &sub[start..];
        let before = &sub[..start];
        let receiver = before
            .strip_suffix("&.")
            .or_else(|| before.strip_suffix('.'));
        let methods = receiver.and_then(|receiver| {
            let name = receiver
                .rsplit(|c: char| !c.is_alphanumeric() && c != '_' && c != '.')
                .next()?;
            module_methods(name)
        });
        if prefix.is_empty() && receiver.is_none() {
            return Ok((pos, Vec::new()));
        }
        let globals = self.candidates.borrow();
        let candidates = methods.as_deref().unwrap_or(if receiver.is_some() {
            &self.value_methods
        } else {
            &globals
        });
        let matches: Vec<Pair> = candidates
            .iter()
            .filter(|c| c.starts_with(prefix))
            .map(|c| Pair {
                display: c.clone(),
                replacement: c.clone(),
            })
            .collect();
        Ok((start, matches))
    }
}

impl Hinter for FlareHelper {
    type Hint = String;
}

impl Highlighter for FlareHelper {}

impl Validator for FlareHelper {}

impl Helper for FlareHelper {}

/// Check if the input buffer represents a complete statement or block.
///
/// Returns `false` when the REPL needs another line. A mismatched closing
/// bracket is complete because more input cannot fix it.
pub fn is_complete_input(source: &str) -> bool {
    is_complete_input_with_limits(source, ParserLimits::default())
}

/// Check if the input buffer represents a complete statement or block under the given limits.
pub fn is_complete_input_with_limits(source: &str, limits: ParserLimits) -> bool {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return true;
    }

    let spanned = match lex_spanned_with_limits(source, limits) {
        Ok(tokens) => tokens,
        Err(err) => return !err.to_string().contains("unterminated string"),
    };

    let mut open = Vec::new();
    let mut has_try = false;
    for token in &spanned {
        match token.token {
            Token::LBrace | Token::LParen | Token::LBracket => open.push(&token.token),
            Token::RBrace if !matches!(open.pop(), Some(Token::LBrace)) => return true,
            Token::RParen if !matches!(open.pop(), Some(Token::LParen)) => return true,
            Token::RBracket if !matches!(open.pop(), Some(Token::LBracket)) => return true,
            Token::Try => has_try = true,
            _ => {}
        }
    }

    let last_meaningful = spanned
        .iter()
        .rev()
        .map(|st| &st.token)
        .find(|t| !matches!(t, Token::Newline | Token::Eof));
    // Spec §2: a line ending with `.` or a binary operator continues the
    // expression. Keep this list in sync with the parser's continuation
    // tokens (`Token::Dot` in the postfix chain, each binary-level entry).
    let expression_continues = matches!(
        last_meaningful,
        Some(
            Token::Dot
                | Token::SafeDot
                | Token::Plus
                | Token::Minus
                | Token::Star
                | Token::Slash
                | Token::Percent
                | Token::EqEq
                | Token::Ne
                | Token::Gt
                | Token::Lt
                | Token::Ge
                | Token::Le
                | Token::AndAnd
                | Token::OrOr,
        )
    );
    if !open.is_empty() {
        return false;
    }
    if has_try {
        !Parser::from_spanned_with_limits(spanned, limits)
            .needs_rescue_continuation(expression_continues)
    } else {
        !expression_continues
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplOptions {
    pub history_file: Option<PathBuf>,
    pub no_history: bool,
    /// When true, suppress the `=> <inspect>` result line from both the
    /// interactive REPL and `run_stream`. `puts` output, errors, and the
    /// interactive prompt are not affected.
    pub quiet: bool,
}

impl Default for ReplOptions {
    fn default() -> Self {
        Self::resolve()
    }
}

impl ReplOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_no_history(mut self, no_history: bool) -> Self {
        self.no_history = no_history;
        if no_history {
            self.history_file = None;
        }
        self
    }

    pub fn with_history_file(mut self, path: Option<PathBuf>) -> Self {
        if !self.no_history {
            self.history_file = path;
        }
        self
    }

    pub fn with_quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    pub fn resolve() -> Self {
        Self::resolve_from(|k| std::env::var(k).ok())
    }

    pub fn resolve_from<F>(get_env: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let no_history = match get_env("FL_NO_HISTORY") {
            Some(v) => {
                let v = v.trim();
                v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
            }
            None => false,
        };

        if no_history {
            return Self {
                history_file: None,
                no_history: true,
                quiet: false,
            };
        }

        let history_file = if let Some(custom) = get_env("FL_HISTORY_FILE") {
            let trimmed = custom.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(PathBuf::from(trimmed))
            }
        } else {
            get_env("HOME")
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
                .map(|h| PathBuf::from(h).join(".fl_history"))
        };

        Self {
            history_file,
            no_history: false,
            quiet: false,
        }
    }
}

/// Whether an input may have a password in it.
///
/// This goes by the text, not by its tokens: they can lack a name with a typo,
/// such as `Auth.sign _in`.
fn may_have_password(input: &str) -> bool {
    let text = String::from_iter(input.split_whitespace());
    mentions_sign_in(&text.to_ascii_lowercase())
}

/// Inspect `path` without following symbolic links.
///
/// Returns `Ok(Some(metadata))` for an existing regular file and `Ok(None)`
/// when no entry exists yet. Directories, symbolic links (including dangling
/// ones), and other special files are rejected with a clear error so callers
/// never chmod or write through them.
fn inspect_history_file(path: &std::path::Path) -> std::io::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            let file_type = metadata.file_type();
            let rejection = if file_type.is_symlink() {
                Some("is a symbolic link; refusing to follow it")
            } else if file_type.is_dir() {
                Some("is a directory; refusing to use it")
            } else if !file_type.is_file() {
                Some("is not a regular file; refusing to use it")
            } else {
                None
            };
            match rejection {
                Some(reason) => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("history file {} {reason}", path.display()),
                )),
                None => Ok(Some(metadata)),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(std::io::Error::new(
            err.kind(),
            format!("cannot inspect history file {}: {err}", path.display()),
        )),
    }
}

/// Create any missing parent directories for the history file.
fn create_history_parents(path: &std::path::Path) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(parent).map_err(|err| {
        std::io::Error::new(
            err.kind(),
            format!("create_dir_all failed for {}: {err}", parent.display()),
        )
    })
}

/// Ensure `path` is a regular file with mode 0600.
///
/// An existing regular file is tightened to 0600. A missing path is created
/// with mode 0600 using `create_new`, which fails instead of following a
/// symlink that appears concurrently. Directories, symbolic links, and other
/// special files are rejected and left untouched.
#[cfg(unix)]
pub fn ensure_file_0600(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if inspect_history_file(path)?.is_some() {
        return std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
            |err| {
                std::io::Error::new(
                    err.kind(),
                    format!("set_permissions failed for {}: {err}", path.display()),
                )
            },
        );
    }

    create_history_parents(path)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| {
            std::io::Error::new(
                err.kind(),
                format!("open mode 0600 failed for {}: {err}", path.display()),
            )
        })?;
    Ok(())
}

#[cfg(not(unix))]
pub fn ensure_file_0600(path: &std::path::Path) -> std::io::Result<()> {
    if inspect_history_file(path)?.is_some() {
        return Ok(());
    }
    create_history_parents(path)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| {
            std::io::Error::new(
                err.kind(),
                format!("open history file {} failed: {err}", path.display()),
            )
        })?;
    Ok(())
}

#[cfg(unix)]
pub fn set_file_mode_0600(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if inspect_history_file(path)?.is_none() {
        // Preserve the previous behaviour for a path that does not exist.
        return Ok(());
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|err| {
        std::io::Error::new(
            err.kind(),
            format!("set_file_mode_0600 failed for {}: {err}", path.display()),
        )
    })
}

#[cfg(not(unix))]
pub fn set_file_mode_0600(_path: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// Resolve and prepare the persistent history file for the interactive REPL.
///
/// Returns `None` when history is disabled, no path is configured, or the
/// configured path must be rejected. A rejection (directory, symbolic link,
/// special file, or any creation/chmod failure) writes a `warning:` line to
/// `warn`; the REPL then continues without history and never loads or saves
/// through the rejected path.
pub fn prepare_history_file<W: Write>(options: &ReplOptions, mut warn: W) -> Option<PathBuf> {
    if options.no_history {
        return None;
    }
    let path = options.history_file.as_deref()?;
    match ensure_file_0600(path) {
        Ok(()) => Some(path.to_path_buf()),
        Err(err) => {
            let _ = writeln!(warn, "warning: {err}; continuing without command history");
            None
        }
    }
}

/// Hint for an input that can only continue a previous expression.
///
/// Each REPL submission is evaluated on its own. A buffer starting with `.`
/// is a stray method-chain tail; one starting with `else` / `rescue` is a
/// stray control-flow clause (spec §10).
fn follow_up_hint(input: &str) -> Option<&'static str> {
    let trimmed = input.trim_start();
    if trimmed.starts_with('.') {
        return Some(
            "hint: the previous line has already run; end that line with `.` to continue a method chain",
        );
    }
    if starts_with_keyword(trimmed, "else") {
        return Some(
            "hint: the previous line has already run; keep `} else {` (or `} else if ... {`) on one line",
        );
    }
    if starts_with_keyword(trimmed, "rescue") {
        return Some("hint: `rescue` must follow a `try { ... }` body in the same input");
    }
    None
}

fn starts_with_keyword(s: &str, word: &str) -> bool {
    s.strip_prefix(word).is_some_and(|rest| {
        rest.chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
    })
}

/// Format a REPL result with the same `inspect` string-size limit as the
/// builtin, before any part of the `=> ...` line is written.
fn format_result<F: Firestore, S: Storage>(
    rt: &Runtime<F, S>,
    value: &Value,
) -> Result<String, Box<dyn Error>> {
    value
        .inspect_within(rt.limits().max_string_bytes)
        .map_err(|error| {
            FlareError::budget(error.message)
                .with_span(Span::new(1, 1))
                .into()
        })
}

/// Core REPL loop parameterized by input provider, history recorder, and output streams.
/// This allows comprehensive unit testing of continuation prompts, syntax errors during continuation,
/// Ctrl-C (Interrupted), and Ctrl-D (Eof) behavior.
pub fn run_repl_loop<F, S, InputFn, HistFn, OutW, ErrW>(
    rt: &mut Runtime<F, S>,
    mut readline: InputFn,
    mut add_history: HistFn,
    mut stdout: OutW,
    mut stderr: ErrW,
    quiet: bool,
) -> Result<(), Box<dyn Error>>
where
    F: Firestore,
    S: Storage,
    InputFn: FnMut(&mut Runtime<F, S>, &str) -> Result<String, ReadlineError>,
    HistFn: FnMut(&str),
    OutW: Write,
    ErrW: Write,
{
    rt.set_repl_mode(true);
    let mut buffer = String::new();
    loop {
        let prompt = if buffer.is_empty() { "fl> " } else { "fl* " };
        match readline(rt, prompt) {
            Ok(line) => {
                let (out, err) = (&mut stdout, &mut stderr);
                if !take_line(rt, &mut buffer, &line, &mut add_history, out, err, quiet)? {
                    break;
                }
            }
            Err(ReadlineError::Interrupted) => {
                buffer.clear();
                writeln!(stdout, "^C")?;
            }
            Err(ReadlineError::Eof) if buffer.is_empty() => break,
            Err(ReadlineError::Eof) => {
                buffer.clear();
                writeln!(stdout)?;
            }
            Err(err) => {
                writeln!(stderr, "error: {err}")?;
                break;
            }
        }
    }
    Ok(())
}

/// Add a line to the input in `buffer`. If it is complete then, run it and print
/// the result. Returns `false` if the input says to leave.
fn take_line<F: Firestore, S: Storage>(
    rt: &mut Runtime<F, S>,
    buffer: &mut String,
    line: &str,
    mut add_history: impl FnMut(&str),
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    quiet: bool,
) -> Result<bool, Box<dyn Error>> {
    let fresh = buffer.is_empty();
    if !fresh {
        buffer.push('\n');
    }
    buffer.push_str(line);
    let limits = rt.limits().parser_limits();
    if let Some(max) = limits.max_source_bytes.filter(|max| buffer.len() > *max) {
        buffer.clear();
        writeln!(stderr, "error: source size limit exceeded (max {max})")?;
        return Ok(true);
    }
    if fresh && line.trim_start().starts_with(':') {
        buffer.clear();
        let mut words = line.split_whitespace();
        match (words.next(), words.next(), words.next()) {
            (Some(":help"), None, _) => {
                writeln!(stdout, ":help [module|type]  list commands or methods")?;
                writeln!(stdout, ":vars                list global names")?;
                writeln!(stdout, "exit, quit           end the session")?;
                writeln!(stdout, "Modules  {}", MODULES.join(" "))?;
                let types: Vec<_> = VALUE_TYPE_METHODS.iter().map(|(name, _)| *name).collect();
                writeln!(stdout, "Types    {}", types.join(" "))?;
            }
            (Some(":help"), Some(name), None) => match module_methods(name).or_else(|| {
                type_method_names(name)
                    .map(|methods| methods.into_iter().map(str::to_owned).collect())
            }) {
                Some(methods) => writeln!(stdout, "{}", methods.join(" "))?,
                None => writeln!(stderr, "error: unknown module {name}. Try :help")?,
            },
            (Some(":vars"), None, _) => {
                let mut names = rt.global_variable_names();
                names.sort_unstable();
                if names.is_empty() {
                    names.push("(no bindings)".into());
                }
                writeln!(stdout, "{}", names.join(" "))?;
            }
            _ => writeln!(stderr, "error: invalid REPL command. Try :help")?,
        }
        return Ok(true);
    }
    if !is_complete_input_with_limits(buffer, limits) {
        return Ok(true);
    }
    let input = std::mem::take(buffer);
    let trimmed = input.trim();
    match trimmed {
        "" => return Ok(true),
        "exit" | "quit" => return Ok(false),
        _ => {}
    }
    let result = rt.run(&input);
    // A function can hide the call from the first check.
    if !may_have_password(trimmed) && !rt.took_sensitive_auth_call() {
        add_history(trimmed);
    }
    match result {
        Ok(_) if quiet => {}
        Ok(value) => match format_result(rt, &value) {
            Ok(rendered) => writeln!(stdout, "=> {rendered}")?,
            Err(err) => writeln!(stderr, "error: {err}")?,
        },
        Err(err) if is_output_closed(&*err) => return Err(err),
        Err(err) => {
            writeln!(stderr, "error: {err}")?;
            if let Some(hint) = follow_up_hint(&input) {
                writeln!(stderr, "{hint}")?;
            }
        }
    }
    Ok(true)
}

fn warn_history_load<W: Write + ?Sized>(
    warn: &mut W,
    path: &std::path::Path,
    err: &dyn std::fmt::Display,
) {
    let _ = writeln!(
        warn,
        "warning: cannot load command history from {} ({err}); continuing without command history",
        path.display()
    );
}

fn warn_history_save<W: Write + ?Sized>(
    warn: &mut W,
    path: &std::path::Path,
    err: &dyn std::fmt::Display,
) {
    let _ = writeln!(
        warn,
        "warning: cannot save command history to {}: {err}",
        path.display()
    );
}

/// Load persistent history, warning instead of discarding the error.
///
/// Returns `true` when history stays enabled and `false` when the caller must
/// continue without it.
fn load_history_with_warning<I, W>(
    rl: &mut Editor<FlareHelper, I>,
    path: &std::path::Path,
    warn: &mut W,
) -> bool
where
    I: rustyline::history::History,
    W: Write + ?Sized,
{
    match rl.load_history(path) {
        Ok(()) => true,
        Err(err) => {
            warn_history_load(warn, path, &err);
            false
        }
    }
}

/// Save persistent history, warning instead of discarding the error.
fn save_history_with_warning<I, W>(
    rl: &mut Editor<FlareHelper, I>,
    path: &std::path::Path,
    warn: &mut W,
) where
    I: rustyline::history::History,
    W: Write + ?Sized,
{
    match rl.save_history(path) {
        Ok(()) => {
            if let Err(err) = set_file_mode_0600(path) {
                let _ = writeln!(
                    warn,
                    "warning: cannot tighten permissions of command history {}: {err}",
                    path.display()
                );
            }
        }
        Err(err) => warn_history_save(warn, path, &err),
    }
}

/// Run the interactive REPL using Rustyline for terminal line-editing and history.
pub fn run_interactive<F: Firestore, S: Storage>(
    rt: &mut Runtime<F, S>,
) -> Result<(), Box<dyn Error>> {
    run_interactive_with_options(rt, ReplOptions::resolve())
}

/// Run the interactive REPL with custom options.
pub fn run_interactive_with_options<F: Firestore, S: Storage>(
    rt: &mut Runtime<F, S>,
    options: ReplOptions,
) -> Result<(), Box<dyn Error>> {
    rt.set_repl_mode(true);

    let config = Config::builder().auto_add_history(false).build();
    let helper = FlareHelper::new();
    let mut rl = Editor::<FlareHelper, FileHistory>::with_config(config)?;
    rl.set_helper(Some(helper));

    let mut history_file = prepare_history_file(&options, std::io::stderr());

    if let Some(ref path) = history_file {
        if !load_history_with_warning(&mut rl, path, &mut std::io::stderr()) {
            history_file = None;
        }
    }

    println!("Flare interactive console (type exit or quit to leave)");

    let quiet = options.quiet;
    let rl = RefCell::new(rl);
    let res = run_repl_loop(
        rt,
        |rt, prompt| {
            let mut rl_ref = rl.borrow_mut();
            if let Some(h) = rl_ref.helper() {
                let mut candidates = default_candidates();
                for v in rt.global_variable_names() {
                    candidates.push(v);
                }
                candidates.sort();
                candidates.dedup();
                h.set_candidates(candidates);
            }
            rl_ref.readline(prompt)
        },
        |entry| {
            let _ = rl.borrow_mut().add_history_entry(entry);
        },
        std::io::stdout(),
        std::io::stderr(),
        quiet,
    );

    let mut rl = rl.into_inner();
    if let Some(ref path) = history_file {
        // Re-validate right before writing so a directory or symlink swapped in
        // during the session is never saved through. A setup failure disables
        // history for the rest of the session, so it is not retried here.
        match ensure_file_0600(path) {
            Ok(()) => save_history_with_warning(&mut rl, path, &mut std::io::stderr()),
            Err(err) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "warning: {err}; command history not saved"
                );
            }
        }
    }

    res
}

/// The lines of a stream. A line can be longer than a source may be.
struct StreamLines<R> {
    reader: R,
    /// The last line was too long, and the reader is still in the middle of it.
    in_long_line: bool,
}

impl<R: BufRead> StreamLines<R> {
    /// The next line without its end.
    ///
    /// Of a line that is longer than `max`, this is only the beginning, which is
    /// longer than `max` too. The memory must not grow with such a line, and
    /// nobody should have to wait for its end to get the error.
    fn next_line(&mut self, max: Option<usize>) -> std::io::Result<Option<String>> {
        if std::mem::take(&mut self.in_long_line) {
            self.reader.skip_until(b'\n')?;
        }
        // The longest line that is allowed may end with "\r\n".
        let most = max.map_or(u64::MAX, |max| (max as u64).saturating_add(2));
        let mut line = Vec::new();
        if (&mut self.reader).take(most).read_until(b'\n', &mut line)? == 0 {
            return Ok(None);
        }
        let has_end = line.pop_if(|byte| *byte == b'\n').is_some();
        if has_end {
            line.pop_if(|byte| *byte == b'\r');
        }
        if max.is_some_and(|max| line.len() > max) {
            self.in_long_line = !has_end;
            // The cut can be in the middle of a character.
            return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
        }
        let invalid =
            |_| std::io::Error::new(ErrorKind::InvalidData, "stream did not contain valid UTF-8");
        String::from_utf8(line).map(Some).map_err(invalid)
    }
}

/// Run REPL over a plain input reader and separate output writers (e.g., piped
/// stdin or tests). Evaluation results go to `stdout`; errors go to `stderr`,
/// matching the interactive REPL.
pub fn run_stream<F: Firestore, S: Storage, R: BufRead, W: Write, E: Write>(
    rt: &mut Runtime<F, S>,
    reader: R,
    mut stdout: W,
    mut stderr: E,
    quiet: bool,
) -> Result<(), Box<dyn Error>> {
    rt.set_repl_mode(true);
    let mut buffer = String::new();
    let mut lines = StreamLines {
        reader,
        in_long_line: false,
    };
    while let Some(line) = lines.next_line(rt.limits().max_source_bytes)? {
        let (out, err) = (&mut stdout, &mut stderr);
        if !take_line(rt, &mut buffer, &line, |_| {}, out, err, quiet)? {
            return Ok(());
        }
    }
    if buffer.is_empty() {
        Ok(())
    } else {
        Err("incomplete input at end of stream".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustyline::history::FileHistory;
    use rustyline::Editor;

    #[test]
    fn history_load_failure_is_reported_as_a_warning() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut editor = Editor::<FlareHelper, FileHistory>::new().unwrap();
        let mut warn = Vec::new();

        // A directory is not a readable history file, so loading must fail
        // and disable history instead of silently swallowing the error.
        let keep_history = load_history_with_warning(&mut editor, temp_dir.path(), &mut warn);

        assert!(!keep_history);
        let warning = String::from_utf8(warn).unwrap();
        assert!(warning.starts_with("warning: "), "warning was: {warning}");
        assert!(
            warning.contains("cannot load command history"),
            "warning was: {warning}"
        );
    }

    #[test]
    fn history_load_and_save_failures_are_reported_as_warnings() {
        let path = std::path::Path::new("/tmp/flare-history");
        let err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied");

        let mut warn = Vec::new();
        warn_history_load(&mut warn, path, &err);
        warn_history_save(&mut warn, path, &err);
        let warnings = String::from_utf8(warn).unwrap();
        let lines: Vec<&str> = warnings.lines().collect();

        assert_eq!(lines.len(), 2, "warnings were: {warnings}");
        assert!(lines[0].starts_with("warning: "), "{warnings}");
        assert!(
            lines[0].contains("cannot load command history"),
            "{warnings}"
        );
        assert!(lines[1].starts_with("warning: "), "{warnings}");
        assert!(
            lines[1].contains("cannot save command history"),
            "{warnings}"
        );
        assert!(warnings.contains(path.to_str().unwrap()), "{warnings}");
        assert!(warnings.contains("permission denied"), "{warnings}");
    }

    #[test]
    fn a_line_that_is_too_long_ends_with_the_limit() {
        // Without an end, as if the writer were still busy with it.
        let endless = std::io::repeat(b'a').take(10_000);
        let mut lines = StreamLines {
            reader: std::io::BufReader::with_capacity(64, endless),
            in_long_line: false,
        };
        let line = lines.next_line(Some(1024)).unwrap().unwrap();
        assert_eq!(line.len(), 1026);
        let unread = lines.reader.get_ref().limit();
        assert!(unread >= 10_000 - 1026 - 64, "{unread}");
        assert_eq!(lines.next_line(Some(1024)).unwrap(), None);
    }

    #[test]
    fn lines_have_no_ends() {
        let text = "12345\r\n1234\r\n\r\nééé\n1\r2\n1234567\n1234";
        for (max, expected) in [
            (
                Some(4),
                vec!["12345\r", "1234", "", "ééé", "1\r2", "123456", "1234"],
            ),
            (
                Some(5),
                vec!["12345", "1234", "", "ééé", "1\r2", "1234567", "1234"],
            ),
            (
                None,
                vec!["12345", "1234", "", "ééé", "1\r2", "1234567", "1234"],
            ),
        ] {
            for capacity in 1..8 {
                let mut lines = StreamLines {
                    reader: std::io::BufReader::with_capacity(capacity, text.as_bytes()),
                    in_long_line: false,
                };
                let read: Vec<_> = std::iter::from_fn(|| lines.next_line(max).unwrap()).collect();
                assert_eq!(read, expected, "{max:?} {capacity}");
            }
        }
    }
}
