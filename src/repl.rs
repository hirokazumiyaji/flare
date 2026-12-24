use std::cell::RefCell;
use std::error::Error;
use std::io::{BufRead, Write};
use std::path::PathBuf;

use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::FileHistory;
use rustyline::validate::Validator;
use rustyline::{Config, Context, Editor, Helper};

use crate::error::{BudgetError, Span};
use crate::firestore::Firestore;
use crate::lexer::{lex_spanned_with_limits, Token};
use crate::limits::ParserLimits;
use crate::runtime::Runtime;
use crate::storage::Storage;
use crate::value::Value;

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

pub const REPL_COMMANDS: &[&str] = &["exit", "quit"];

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
}

impl FlareHelper {
    pub fn new() -> Self {
        Self {
            candidates: RefCell::new(default_candidates()),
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
            .char_indices()
            .rfind(|(_, c)| !c.is_alphanumeric() && *c != '_')
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        if start > pos || !line.is_char_boundary(start) {
            return Ok((pos, Vec::new()));
        }
        let prefix = &line[start..pos];
        if prefix.is_empty() {
            return Ok((pos, Vec::new()));
        }
        let candidates = self.candidates.borrow();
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
/// Returns `false` if there are unclosed brackets (`{`, `(`, `[`) or an
/// unterminated string/interpolation, indicating continuation is needed.
pub fn is_complete_input(source: &str) -> bool {
    is_complete_input_with_limits(source, ParserLimits::default())
}

/// Check if the input buffer represents a complete statement or block under the given limits.
pub fn is_complete_input_with_limits(source: &str, limits: ParserLimits) -> bool {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return true;
    }

    if let Some(max) = limits.max_source_bytes {
        if source.len() > max {
            return true;
        }
    }

    let spanned = match lex_spanned_with_limits(source, limits) {
        Ok(tokens) => tokens,
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("source size limit exceeded") {
                return true;
            }
            if msg.contains("unterminated string")
                || msg.contains("unterminated string interpolation")
            {
                return false;
            }
            return true;
        }
    };

    let mut open_delim = 0isize;
    for token in &spanned {
        match token.token {
            Token::LBrace | Token::LParen | Token::LBracket => {
                open_delim += 1;
            }
            Token::RBrace | Token::RParen | Token::RBracket => {
                open_delim -= 1;
            }
            _ => {}
        }
    }
    if open_delim > 0 {
        return false;
    }

    let last_meaningful = spanned
        .iter()
        .rev()
        .map(|st| &st.token)
        .find(|t| !matches!(t, Token::Newline | Token::Eof));
    // Spec §2: a line ending with `.` or a binary operator continues the
    // expression. Keep this list in sync with the parser's continuation
    // tokens (`Token::Dot` in the postfix chain, each binary-level entry).
    if matches!(
        last_meaningful,
        Some(
            Token::Dot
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
    ) {
        return false;
    }

    open_delim <= 0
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

/// Check if the input contains sensitive authentication commands that should not
/// be saved to command history (e.g., auth_sign_in, auth_sign_up, Auth.sign_*).
pub fn is_sensitive_input(input: &str) -> bool {
    // 1. Try tokenizing with lexer for precise AST identifier checks
    if let Ok(spanned) = lex_spanned_with_limits(input, ParserLimits::default()) {
        let tokens: Vec<&Token> = spanned
            .iter()
            .map(|st| &st.token)
            .filter(|t| !matches!(t, Token::Newline))
            .collect();

        for (i, tok) in tokens.iter().enumerate() {
            if let Token::Ident(name) = tok {
                if name.eq_ignore_ascii_case("auth_sign_up")
                    || name.eq_ignore_ascii_case("auth_sign_in")
                    || name.eq_ignore_ascii_case("sign_up")
                    || name.eq_ignore_ascii_case("sign_in")
                {
                    return true;
                }
                if name.eq_ignore_ascii_case("Auth") && i + 2 < tokens.len() {
                    if let (Token::Dot, Token::Ident(method)) = (tokens[i + 1], tokens[i + 2]) {
                        if is_sensitive_auth_method(method) {
                            return true;
                        }
                    }
                }
            }
        }
    }

    // 2. Fallback in case lexing failed on partial or malformed input
    let lower = input.to_ascii_lowercase();
    if contains_ident_word(&lower, "auth_sign_up")
        || contains_ident_word(&lower, "auth_sign_in")
        || contains_ident_word(&lower, "sign_up")
        || contains_ident_word(&lower, "sign_in")
    {
        return true;
    }

    let stripped: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
    stripped.contains("auth.sign_in")
        || stripped.contains("auth.sign_up")
        || stripped.contains("auth.auth_sign_in")
        || stripped.contains("auth.auth_sign_up")
}

fn is_sensitive_auth_method(method: &str) -> bool {
    let m = method.to_ascii_lowercase();
    m.starts_with("sign_in")
        || m.starts_with("sign_up")
        || m.starts_with("auth_sign_in")
        || m.starts_with("auth_sign_up")
}

fn contains_ident_word(text: &str, word: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = text[start..].find(word) {
        let abs_pos = start + pos;
        let before_ok = abs_pos == 0 || {
            let prev = text[..abs_pos].chars().next_back().unwrap();
            !prev.is_alphanumeric() && prev != '_'
        };
        let end_pos = abs_pos + word.len();
        let after_ok = end_pos == text.len() || {
            let next = text[end_pos..].chars().next().unwrap();
            !next.is_alphanumeric() && next != '_'
        };
        if before_ok && after_ok {
            return true;
        }
        start = abs_pos + word.len();
    }
    false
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
///
/// On Unix the previous 0700 fix-up is preserved, but only for a real
/// directory: a symlinked parent (for example `/tmp` on macOS) is followed as
/// usual and is never chmodded.
fn create_history_parents(path: &std::path::Path) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    if !parent.exists() {
        std::fs::create_dir_all(parent).map_err(|err| {
            std::io::Error::new(
                err.kind(),
                format!("create_dir_all failed for {}: {err}", parent.display()),
            )
        })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::symlink_metadata(parent) {
            if metadata.file_type().is_dir() {
                let mode = metadata.permissions().mode();
                // If the directory lacks user execute permission (e.g. created while
                // another thread temporarily set a restrictive umask), ensure the
                // user has 0700.
                if mode & 0o100 == 0 {
                    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(mode | 0o700))
                        .map_err(|err| {
                            std::io::Error::new(
                                err.kind(),
                                format!("set_permissions failed for {}: {err}", parent.display()),
                            )
                        })?;
                }
            }
        }
    }
    Ok(())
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
/// stray control-flow clause. The previous line has already run, so spell
/// out how to keep the construct on one line (spec §10).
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
        return Some("hint: the previous line has already run; keep `} rescue |e| {` on one line");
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
    let max_bytes = rt.limits().max_string_bytes.unwrap_or(usize::MAX);
    value
        .inspect_bounded(usize::MAX, max_bytes)
        .map_err(|limit| {
            BudgetError::new(format!("string size limit exceeded (max {limit})"))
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
        let readline = readline(rt, prompt);

        match readline {
            Ok(line) => {
                let trimmed = line.trim();
                if buffer.is_empty() && (trimmed == "exit" || trimmed == "quit") {
                    break;
                }

                let parser_limits = rt.limits().parser_limits();
                if let Some(max) = parser_limits.max_source_bytes {
                    let next_len = if buffer.is_empty() {
                        line.len()
                    } else {
                        buffer.len() + 1 + line.len()
                    };
                    if next_len > max {
                        writeln!(stderr, "error: source size limit exceeded (max {max})")?;
                        buffer.clear();
                        continue;
                    }
                }

                // Multiline commands are buffered until complete. Continuation lines are
                // not added individually to history; instead, the entire completed input
                // is checked with `is_sensitive_input` before deciding whether to persist it.
                if !buffer.is_empty() {
                    buffer.push('\n');
                }
                buffer.push_str(&line);

                if !is_complete_input_with_limits(&buffer, parser_limits) {
                    continue;
                }

                let input = std::mem::take(&mut buffer);
                let trimmed_input = input.trim();
                if trimmed_input.is_empty() {
                    continue;
                }

                let lex_sensitive = is_sensitive_input(trimmed_input);
                let result = rt.run(&input);
                let runtime_sensitive = rt.took_sensitive_auth_call();
                if !lex_sensitive && !runtime_sensitive {
                    add_history(trimmed_input);
                }
                match result {
                    Ok(val) => {
                        if !quiet {
                            match format_result(rt, &val) {
                                Ok(rendered) => writeln!(stdout, "=> {rendered}")?,
                                Err(err) => writeln!(stderr, "error: {err}")?,
                            }
                        }
                    }
                    Err(err) => {
                        writeln!(stderr, "error: {err}")?;
                        if let Some(hint) = follow_up_hint(&input) {
                            writeln!(stderr, "{hint}")?;
                        }
                    }
                }
            }
            Err(ReadlineError::Interrupted) => {
                if buffer.is_empty() {
                    writeln!(stdout, "^C")?;
                } else {
                    buffer.clear();
                    writeln!(stdout, "^C")?;
                }
            }
            Err(ReadlineError::Eof) => {
                if !buffer.is_empty() {
                    buffer.clear();
                    writeln!(stdout)?;
                } else {
                    break;
                }
            }
            Err(err) => {
                writeln!(stderr, "error: {err}")?;
                break;
            }
        }
    }

    Ok(())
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
            if !is_sensitive_input(entry) {
                let _ = rl.borrow_mut().add_history_entry(entry);
            }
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

enum StreamLine {
    Line(String),
    TooLong,
    Eof,
}

/// Read physical lines without letting a single over-budget line grow the
/// process memory past the source budget.
///
/// `next_line` returns [`StreamLine::TooLong`] as soon as more than the
/// allowed number of bytes has arrived, without waiting for a newline or EOF.
/// The unread remainder of that physical line is drained in constant memory
/// before another line is returned. With no source limit (`--unlimited`) this
/// delegates to `BufRead::read_line` and keeps the historical unbounded read.
struct BoundedStreamLines<R> {
    reader: R,
    discard_until_newline: bool,
}

impl<R: BufRead> BoundedStreamLines<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            discard_until_newline: false,
        }
    }

    fn next_line(&mut self, max_source_bytes: Option<usize>) -> std::io::Result<StreamLine> {
        if self.discard_until_newline {
            self.drain_physical_line()?;
            self.discard_until_newline = false;
        }
        match max_source_bytes {
            Some(max) => self.read_bounded_line(max),
            None => self.read_unlimited_line(),
        }
    }

    /// Consume the rest of an over-budget physical line, including its newline,
    /// using only `BufRead`'s own fixed-size buffer.
    fn drain_physical_line(&mut self) -> std::io::Result<()> {
        loop {
            let available = self.reader.fill_buf()?;
            if available.is_empty() {
                return Ok(());
            }
            if let Some(newline) = available.iter().position(|&byte| byte == b'\n') {
                self.reader.consume(newline + 1);
                return Ok(());
            }
            let consumed = available.len();
            self.reader.consume(consumed);
        }
    }

    fn read_unlimited_line(&mut self) -> std::io::Result<StreamLine> {
        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            return Ok(StreamLine::Eof);
        }
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        Ok(StreamLine::Line(line))
    }

    fn read_bounded_line(&mut self, max_source_bytes: usize) -> std::io::Result<StreamLine> {
        // One extra byte is kept to recognize a trailing `\r` that may be part
        // of a CRLF terminator rather than content. The budget counts the
        // decoded line bytes excluding the terminator, matching `lines()`.
        let max_raw_bytes = max_source_bytes.saturating_add(1);
        let mut bytes = Vec::new();
        loop {
            let available = self.reader.fill_buf()?;
            if available.is_empty() {
                if bytes.is_empty() {
                    return Ok(StreamLine::Eof);
                }
                if bytes.len() > max_source_bytes {
                    return Ok(StreamLine::TooLong);
                }
                return stream_line_from_bytes(bytes);
            }

            if let Some(newline) = available.iter().position(|&byte| byte == b'\n') {
                let raw_len = bytes.len().saturating_add(newline);
                let trailing_cr = if newline > 0 {
                    available[newline - 1] == b'\r'
                } else {
                    bytes.last() == Some(&b'\r')
                };
                let content_len = raw_len.saturating_sub(usize::from(trailing_cr));
                if content_len > max_source_bytes {
                    self.reader.consume(newline + 1);
                    return Ok(StreamLine::TooLong);
                }
                bytes.extend_from_slice(&available[..newline]);
                if trailing_cr {
                    bytes.pop();
                }
                self.reader.consume(newline + 1);
                return stream_line_from_bytes(bytes);
            }

            let allowance = max_raw_bytes.saturating_sub(bytes.len());
            if available.len() <= allowance {
                bytes.extend_from_slice(available);
                let consumed = available.len();
                self.reader.consume(consumed);
                if bytes.len() == max_raw_bytes && bytes.last() != Some(&b'\r') {
                    self.discard_until_newline = true;
                    return Ok(StreamLine::TooLong);
                }
                continue;
            }

            // There is no newline in this buffer and it contains more bytes
            // than the line may still hold. Retain at most the budget (+ one
            // lookahead byte) and discard the remainder on the next call.
            bytes.extend_from_slice(&available[..allowance]);
            self.reader.consume(allowance);
            self.discard_until_newline = true;
            return Ok(StreamLine::TooLong);
        }
    }
}

fn stream_line_from_bytes(bytes: Vec<u8>) -> std::io::Result<StreamLine> {
    String::from_utf8(bytes).map(StreamLine::Line).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )
    })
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
    let mut lines = BoundedStreamLines::new(reader);
    loop {
        let parser_limits = rt.limits().parser_limits();
        let line = match lines.next_line(parser_limits.max_source_bytes)? {
            StreamLine::Line(line) => line,
            StreamLine::TooLong => {
                let max = parser_limits
                    .max_source_bytes
                    .expect("a source limit is present when a line is too long");
                writeln!(stderr, "error: source size limit exceeded (max {max})")?;
                buffer.clear();
                continue;
            }
            StreamLine::Eof => break,
        };
        let trimmed = line.trim();
        if buffer.is_empty() && (trimmed == "exit" || trimmed == "quit") {
            break;
        }

        if let Some(max) = parser_limits.max_source_bytes {
            let next_len = if buffer.is_empty() {
                line.len()
            } else {
                buffer.len() + 1 + line.len()
            };
            if next_len > max {
                writeln!(stderr, "error: source size limit exceeded (max {max})")?;
                buffer.clear();
                continue;
            }
        }

        if !buffer.is_empty() {
            buffer.push('\n');
        }
        buffer.push_str(&line);

        if !is_complete_input_with_limits(&buffer, parser_limits) {
            continue;
        }

        let input = std::mem::take(&mut buffer);
        if input.trim().is_empty() {
            continue;
        }

        match rt.run(&input) {
            Ok(val) => {
                if !quiet {
                    match format_result(rt, &val) {
                        Ok(rendered) => writeln!(stdout, "=> {rendered}")?,
                        Err(err) => writeln!(stderr, "error: {err}")?,
                    }
                }
            }
            Err(err) => {
                writeln!(stderr, "error: {err}")?;
                if let Some(hint) = follow_up_hint(&input) {
                    writeln!(stderr, "{hint}")?;
                }
            }
        }
    }

    if !buffer.is_empty() {
        return Err("incomplete input at end of stream".into());
    }

    Ok(())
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
    fn bounded_stream_lines_reports_over_budget_without_waiting_for_eof() {
        struct CountingReader {
            remaining: usize,
            bytes_read: usize,
        }

        impl std::io::Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.remaining == 0 {
                    return Ok(0);
                }
                let count = buf.len().min(self.remaining).min(64);
                buf[..count].fill(b'a');
                self.remaining -= count;
                self.bytes_read += count;
                Ok(count)
            }
        }

        let reader = CountingReader {
            remaining: 10_000,
            bytes_read: 0,
        };
        let mut lines = BoundedStreamLines::new(std::io::BufReader::with_capacity(64, reader));

        // The input is a single 10,000-byte physical line with no newline and
        // no EOF yet. The budget breach must be reported after reading only
        // the budget plus a bounded amount of buffered lookahead.
        assert!(matches!(
            lines.next_line(Some(1024)).unwrap(),
            StreamLine::TooLong
        ));
        let bytes_read = lines.reader.get_ref().bytes_read;
        assert!(
            (1025..=1024 + 64 + 1).contains(&bytes_read),
            "over-budget line should stop near the budget, read {bytes_read} bytes"
        );

        // The next call drains the unread remainder without allocating it,
        // reaches EOF, and reports no further physical line.
        assert!(matches!(
            lines.next_line(Some(1024)).unwrap(),
            StreamLine::Eof
        ));
        assert_eq!(lines.reader.get_ref().bytes_read, 10_000);
        assert!(!lines.discard_until_newline);
    }

    #[test]
    fn bounded_stream_lines_drains_over_budget_line_and_preserves_line_endings() {
        let input = b"aaaaa\r\n1234\r\n\r\n";
        let mut lines = BoundedStreamLines::new(std::io::BufReader::with_capacity(3, &input[..]));

        assert!(matches!(
            lines.next_line(Some(4)).unwrap(),
            StreamLine::TooLong
        ));
        match lines.next_line(Some(4)).unwrap() {
            StreamLine::Line(line) => assert_eq!(line, "1234"),
            _ => panic!("expected the exact-limit CRLF line after draining the overlong line"),
        }
        match lines.next_line(Some(4)).unwrap() {
            StreamLine::Line(line) => assert_eq!(line, ""),
            _ => panic!("expected the trailing empty CRLF line"),
        }
        assert!(matches!(lines.next_line(Some(4)).unwrap(), StreamLine::Eof));

        // An exact-limit physical line at EOF is accepted without a terminator.
        let mut at_eof =
            BoundedStreamLines::new(std::io::BufReader::with_capacity(2, &b"1234"[..]));
        match at_eof.next_line(Some(4)).unwrap() {
            StreamLine::Line(line) => assert_eq!(line, "1234"),
            _ => panic!("exact-limit line at EOF must be accepted"),
        }
        assert!(matches!(
            at_eof.next_line(Some(4)).unwrap(),
            StreamLine::Eof
        ));
    }

    #[test]
    fn bounded_stream_lines_keeps_unlimited_lines_unbounded() {
        let long = "x".repeat(5_000);
        let input = format!("{long}\r\n");
        let mut lines = BoundedStreamLines::new(std::io::Cursor::new(input));
        match lines.next_line(None).unwrap() {
            StreamLine::Line(line) => assert_eq!(line, long),
            _ => panic!("unlimited mode should keep the complete physical line"),
        }
        assert!(matches!(lines.next_line(None).unwrap(), StreamLine::Eof));
    }
}
