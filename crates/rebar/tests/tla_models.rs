//! Fail-closed TLA+ model-checking gate for the suites under `specs/`.
//!
//! The ignored `tla_models` test runs every selected suite configuration
//! through the pinned `everystate 0.4.5` checker and maps each exit code and
//! JSON verdict onto the expectations in the suite's `meta.json`. A missing or
//! mismatched checker, an empty selection, an unregistered suite directory, a
//! timeout, a vacuous pass, or any unexpected verdict fails the run. Entry
//! points: `scripts/verify-tla.sh` and `cargo tla`.
//!
//! The non-ignored tests check metadata, cfg parsing, discovery, result
//! mapping, and checker-resolution policy without the external binary, so a
//! plain `cargo test` catches stale or misspelled suite metadata.
//!
//! Policy: `docs/internals/formal-verification.md`; schema: `specs/README.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

const EXPECTED_VERSION: &str = "everystate 0.4.5";
const INSTALL_HINT: &str = "install it with `npm i -g everystate@0.4.5` or \
`cargo install everystate --version 0.4.5 --locked`, or set EVERYSTATE_BIN \
(see docs/internals/formal-verification.md)";
const MIN_TIMEOUT_MS: u64 = 30_000;
const TIMEOUT_BUDGET_FACTOR: u64 = 5;
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const PREVIEW_CHARS: usize = 2_000;
const ORIGINS: [&str; 4] = ["mutation", "model-probe", "harness", "assumption"];
const SETUP_ERROR_CODES: [i32; 2] = [150, 151];

// Section keywords of everystate 0.4.5's cfg grammar (`src/cfg.rs`).
const CFG_SECTIONS: [&str; 24] = [
    "CONSTANT",
    "CONSTANTS",
    "INIT",
    "NEXT",
    "SPECIFICATION",
    "INVARIANT",
    "INVARIANTS",
    "PROPERTY",
    "PROPERTIES",
    "CONSTRAINT",
    "CONSTRAINTS",
    "ACTION_CONSTRAINT",
    "ACTION_CONSTRAINTS",
    "SYMMETRY",
    "VIEW",
    "CHECK_DEADLOCK",
    "ALIAS",
    "POSTCONDITION",
    "POSTCONDITIONS",
    "_POSSIBLE",
    "_PERIODIC",
    "_RL_REWARD",
    "TYPE",
    "TYPE_CONSTRAINT",
];
const SINGLE_NAME_SECTIONS: [&str; 7] = [
    "INIT",
    "NEXT",
    "SPECIFICATION",
    "SYMMETRY",
    "VIEW",
    "ALIAS",
    "CHECK_DEADLOCK",
];

// ---------------------------------------------------------------------------
// Environment
// ---------------------------------------------------------------------------

type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn env_lookup(key: &str) -> Option<String> {
    std::env::var_os(key).map(|value| value.to_string_lossy().into_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Selection {
    All,
    Only(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Timing {
    Soft,
    Strict,
}

#[derive(Debug)]
struct Settings {
    bin: Option<PathBuf>,
    workers: String,
    selection: Selection,
    allow_partial: bool,
    allow_missing: bool,
    timing: Timing,
    timeout_override_ms: Option<u64>,
    notes: Vec<String>,
}

impl Settings {
    fn from_env(lookup: Lookup<'_>) -> Result<Self, String> {
        let required = flag(lookup, "REBAR_TLA_REQUIRED")?;
        let mut allow_missing = flag(lookup, "REBAR_TLA_ALLOW_MISSING")?;
        let mut allow_partial = flag(lookup, "REBAR_TLA_ALLOW_PARTIAL")?;
        let mut notes = Vec::new();
        if required {
            // Required mode (set by scripts/verify-tla.sh) disables both
            // escape hatches.
            for (name, set) in [
                ("REBAR_TLA_ALLOW_MISSING", allow_missing),
                ("REBAR_TLA_ALLOW_PARTIAL", allow_partial),
            ] {
                if set {
                    notes.push(format!("REBAR_TLA_REQUIRED=1 ignores {name}=1"));
                }
            }
            allow_missing = false;
            allow_partial = false;
        }
        Ok(Self {
            bin: lookup("EVERYSTATE_BIN")
                .filter(|bin| !bin.is_empty())
                .map(PathBuf::from),
            workers: parse_workers(lookup("EVERYSTATE_WORKERS").as_deref())?,
            selection: parse_selection(lookup("REBAR_TLA_SUITES").as_deref())?,
            allow_partial,
            allow_missing,
            timing: parse_timing(lookup("REBAR_TLA_TIMING").as_deref())?,
            timeout_override_ms: parse_timeout(lookup("REBAR_TLA_TIMEOUT_MS").as_deref())?,
            notes,
        })
    }
}

fn flag(lookup: Lookup<'_>, key: &str) -> Result<bool, String> {
    match lookup(key).as_deref() {
        None | Some("" | "0") => Ok(false),
        Some("1") => Ok(true),
        Some(other) => Err(format!(
            "{key}={other:?}: expected 1 to enable, or 0/unset to disable"
        )),
    }
}

fn parse_workers(raw: Option<&str>) -> Result<String, String> {
    match raw {
        None | Some("" | "auto") => Ok("auto".to_owned()),
        Some(count) if count.parse::<u32>().is_ok_and(|n| n > 0) => Ok(count.to_owned()),
        Some(other) => Err(format!(
            "EVERYSTATE_WORKERS={other:?}: expected `auto` or a positive integer"
        )),
    }
}

fn parse_selection(raw: Option<&str>) -> Result<Selection, String> {
    let Some(raw) = raw else {
        return Ok(Selection::All);
    };
    let mut names: Vec<String> = Vec::new();
    for name in raw
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        if names.iter().any(|seen| seen == name) {
            return Err(format!("REBAR_TLA_SUITES lists `{name}` more than once"));
        }
        names.push(name.to_owned());
    }
    if names.is_empty() {
        return Err(format!(
            "REBAR_TLA_SUITES={raw:?} selects zero suites; the TLA+ gate cannot pass with zero checks"
        ));
    }
    Ok(Selection::Only(names))
}

fn parse_timing(raw: Option<&str>) -> Result<Timing, String> {
    match raw {
        None | Some("" | "soft") => Ok(Timing::Soft),
        Some("strict") => Ok(Timing::Strict),
        Some(other) => Err(format!(
            "REBAR_TLA_TIMING={other:?}: expected `strict` (or unset for soft budgets)"
        )),
    }
}

fn parse_timeout(raw: Option<&str>) -> Result<Option<u64>, String> {
    match raw {
        None | Some("") => Ok(None),
        Some(ms) if ms.parse::<u64>().is_ok_and(|n| n > 0) => Ok(ms.parse().ok()),
        Some(other) => Err(format!(
            "REBAR_TLA_TIMEOUT_MS={other:?}: expected a positive number of milliseconds"
        )),
    }
}

// Per-config timeout: REBAR_TLA_TIMEOUT_MS, else meta.json `timeout_ms`, else
// max(5 * wall_budget_ms, 30 s).
fn effective_timeout_ms(env_override: Option<u64>, meta: Option<u64>, wall_budget_ms: u64) -> u64 {
    env_override.or(meta).unwrap_or_else(|| {
        wall_budget_ms
            .saturating_mul(TIMEOUT_BUDGET_FACTOR)
            .max(MIN_TIMEOUT_MS)
    })
}

fn repo_root() -> Result<PathBuf, String> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| "cannot locate the repository root from CARGO_MANIFEST_DIR".to_owned())
}

// ---------------------------------------------------------------------------
// Checker resolution (fail-closed)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum Checker {
    Run(PathBuf),
    Skip(String),
}

fn resolve_checker(
    settings: &Settings,
    probe: &dyn Fn(&Path) -> io::Result<String>,
) -> Result<Checker, String> {
    let Some(bin) = &settings.bin else {
        let bin = PathBuf::from("everystate");
        return match probe(&bin) {
            Ok(version) => check_version(&version)
                .map(|()| Checker::Run(bin))
                .map_err(|error| format!("everystate on PATH: {error}")),
            Err(error) if error.kind() == io::ErrorKind::NotFound && settings.allow_missing => {
                Ok(Checker::Skip(format!(
                    "everystate not found and REBAR_TLA_ALLOW_MISSING=1: no TLA+ model was checked ({INSTALL_HINT})"
                )))
            }
            Err(error) => Err(format!(
                "everystate is not runnable from PATH ({error}); the dedicated TLA+ gate is fail-closed: {INSTALL_HINT}"
            )),
        };
    };
    // An explicit EVERYSTATE_BIN is never skipped: a bad path is misconfiguration.
    match probe(bin) {
        Ok(version) => check_version(&version)
            .map(|()| Checker::Run(bin.clone()))
            .map_err(|error| format!("EVERYSTATE_BIN={}: {error}", bin.display())),
        Err(error) => Err(format!(
            "EVERYSTATE_BIN={} cannot be executed ({error}); {INSTALL_HINT}",
            bin.display()
        )),
    }
}

fn check_version(output: &str) -> Result<(), String> {
    let found = output.trim();
    if found == EXPECTED_VERSION {
        Ok(())
    } else {
        Err(format!(
            "checker version mismatch: expected `{EXPECTED_VERSION}`, `--version` printed {:?}; {INSTALL_HINT}",
            preview(found)
        ))
    }
}

fn probe_version(bin: &Path) -> io::Result<String> {
    let mut command = Command::new(bin);
    command.arg("--version");
    let outcome = run_with_timeout(&mut command, VERSION_PROBE_TIMEOUT)?;
    if outcome.timed_out {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "`--version` did not finish in time",
        ));
    }
    Ok(outcome.stdout)
}

// ---------------------------------------------------------------------------
// Process execution with a hard timeout
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    wall: Duration,
    timed_out: bool,
}

fn run_with_timeout(command: &mut Command, timeout: Duration) -> io::Result<Outcome> {
    let started = Instant::now();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    // Poll quickly at first so short checks report a meaningful wall time,
    // then back off to POLL_INTERVAL.
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            let wall = started.elapsed();
            return Ok(Outcome {
                code: status.code(),
                stdout: collect(stdout),
                stderr: collect(stderr),
                wall,
                timed_out: false,
            });
        }
        if started.elapsed() >= timeout {
            // The child may exit between `try_wait` and `kill`; `wait` reaps
            // it either way. Readers are not joined: a grandchild could hold
            // the pipes open indefinitely.
            let _ = child.kill();
            let status = child.wait()?;
            return Ok(Outcome {
                code: status.code(),
                stdout: String::new(),
                stderr: String::new(),
                wall: started.elapsed(),
                timed_out: true,
            });
        }
        thread::sleep(pause);
        pause = (pause * 2).min(POLL_INTERVAL);
    }
}

fn drain<R: Read + Send + 'static>(mut pipe: R) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        // On a read error, keep whatever arrived before it.
        let _ = pipe.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

fn collect(reader: Option<thread::JoinHandle<String>>) -> String {
    reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// cfg parsing (port of everystate 0.4.5 `src/cfg.rs` tokenizer/sections)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq, Eq)]
struct CfgNames {
    invariants: BTreeSet<String>,
    properties: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Ident,
    Number,
    Str,
    Symbol,
}

#[derive(Debug)]
struct Token {
    kind: TokenKind,
    text: String,
    line: usize,
}

impl Token {
    fn is_section(&self) -> bool {
        self.kind == TokenKind::Ident && CFG_SECTIONS.contains(&self.text.as_str())
    }

    fn is_name(&self) -> bool {
        self.kind == TokenKind::Ident && !self.is_section()
    }
}

struct Lexer {
    chars: Vec<char>,
    pos: usize,
    line: usize,
}

impl Lexer {
    fn new(src: &str) -> Self {
        Self {
            chars: src.chars().collect(),
            pos: 0,
            line: 1,
        }
    }

    fn peek(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn tokens(mut self) -> Result<Vec<Token>, String> {
        let mut tokens = Vec::new();
        while let Some(c) = self.peek(0) {
            match (c, self.peek(1)) {
                ('\n', _) => {
                    self.line += 1;
                    self.pos += 1;
                }
                (c, _) if c.is_whitespace() => self.pos += 1,
                ('\\', Some('*')) => {
                    while self.peek(0).is_some_and(|c| c != '\n') {
                        self.pos += 1;
                    }
                }
                ('(', Some('*')) => self.skip_block_comment()?,
                ('"', _) => tokens.push(self.string()?),
                _ => tokens.push(self.word_or_symbol()),
            }
        }
        Ok(tokens)
    }

    fn skip_block_comment(&mut self) -> Result<(), String> {
        let opened = self.line;
        let mut depth = 0_usize;
        loop {
            match (self.peek(0), self.peek(1)) {
                (None, _) => return Err(format!("line {opened}: unterminated `(*` comment")),
                (Some('('), Some('*')) => {
                    depth += 1;
                    self.pos += 2;
                }
                (Some('*'), Some(')')) => {
                    depth -= 1;
                    self.pos += 2;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                (Some(c), _) => {
                    self.line += usize::from(c == '\n');
                    self.pos += 1;
                }
            }
        }
    }

    // everystate swallows the rest of the file on an unterminated string
    // (and can then report `ok` with zero states); reject it instead.
    fn string(&mut self) -> Result<Token, String> {
        let line = self.line;
        let mut text = String::new();
        self.pos += 1;
        loop {
            match self.peek(0) {
                None => return Err(format!("line {line}: unterminated string")),
                Some('"') => {
                    self.pos += 1;
                    return Ok(Token {
                        kind: TokenKind::Str,
                        text,
                        line,
                    });
                }
                Some('\\') => {
                    self.pos += 1;
                    if let Some(escaped) = self.peek(0) {
                        text.push(escaped);
                        self.pos += 1;
                    }
                }
                Some(c) => {
                    self.line += usize::from(c == '\n');
                    text.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    // `-?\d+` not followed by a letter or `_` (with everystate's one-digit
    // backtrack), else an identifier run, else `<-`, else one symbol char.
    fn word_or_symbol(&mut self) -> Token {
        let sign = usize::from(self.peek(0) == Some('-'));
        let mut end = sign;
        while self.peek(end).is_some_and(|c| c.is_ascii_digit()) {
            end += 1;
        }
        if end > sign
            && self
                .peek(end)
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            end -= 1;
        }
        if end > sign {
            return self.take(end, TokenKind::Number);
        }
        let mut end = 0;
        while self
            .peek(end)
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '!')
        {
            end += 1;
        }
        if end > 0 {
            return self.take(end, TokenKind::Ident);
        }
        if self.peek(0) == Some('<') && self.peek(1) == Some('-') {
            return self.take(2, TokenKind::Symbol);
        }
        self.take(1, TokenKind::Symbol)
    }

    fn take(&mut self, len: usize, kind: TokenKind) -> Token {
        let text = self.chars[self.pos..self.pos + len].iter().collect();
        self.pos += len;
        Token {
            kind,
            text,
            line: self.line,
        }
    }
}

// Extracts INVARIANT(S)/PROPERTY(IES) names exactly as everystate collects
// them, and requires a behavior spec: without SPECIFICATION or INIT+NEXT,
// everystate 0.4.5 reports `ok` with zero states.
fn parse_cfg(src: &str) -> Result<CfgNames, String> {
    let tokens = Lexer::new(src).tokens()?;
    let mut names = CfgNames::default();
    let mut seen = BTreeSet::new();
    let mut pos = 0;
    while let Some(keyword) = tokens.get(pos) {
        if !keyword.is_section() {
            return Err(format!(
                "line {}: unexpected token `{}`; expected a configuration keyword",
                keyword.line, keyword.text
            ));
        }
        let section = keyword.text.as_str();
        seen.insert(section);
        pos += 1;
        if SINGLE_NAME_SECTIONS.contains(&section) {
            if !tokens.get(pos).is_some_and(Token::is_name) {
                return Err(format!(
                    "line {}: expected an identifier after {section}",
                    keyword.line
                ));
            }
            pos += 1;
        } else if matches!(section, "CONSTANT" | "CONSTANTS") {
            // Constant values are not interpreted: skip to the next section.
            while tokens.get(pos).is_some_and(|token| !token.is_section()) {
                pos += 1;
            }
        } else {
            let target = match section {
                "INVARIANT" | "INVARIANTS" => Some(&mut names.invariants),
                "PROPERTY" | "PROPERTIES" => Some(&mut names.properties),
                _ => None,
            };
            let start = pos;
            while tokens.get(pos).is_some_and(Token::is_name) {
                pos += 1;
            }
            if let Some(target) = target {
                target.extend(tokens[start..pos].iter().map(|token| token.text.clone()));
            }
        }
    }
    let has_spec =
        seen.contains("SPECIFICATION") || (seen.contains("INIT") && seen.contains("NEXT"));
    if !has_spec {
        return Err(
            "declares no behavior spec (SPECIFICATION, or INIT and NEXT); \
            everystate would report `ok` with zero states"
                .to_owned(),
        );
    }
    Ok(names)
}

// ---------------------------------------------------------------------------
// Suite metadata (`specs/<suite>/meta.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum Expect {
    Pass {
        invariants: Vec<String>,
        properties: Vec<String>,
    },
    Invariant(String),
    Liveness(String),
    SetupError(Vec<i32>),
}

impl Expect {
    const fn kind(&self) -> &'static str {
        match self {
            Self::Pass { .. } => "pass",
            Self::Invariant(_) => "invariant",
            Self::Liveness(_) => "liveness",
            Self::SetupError(_) => "setup-error",
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Pass { .. } => "pass (exit 0, status ok)".to_owned(),
            Self::Invariant(name) => format!("invariant `{name}` (exit 12)"),
            Self::Liveness(name) => format!("liveness `{name}` (exit 13)"),
            Self::SetupError(codes) => format!("setup-error (exit {codes:?})"),
        }
    }
}

#[derive(Debug)]
struct Check {
    cfg: String,
    expect: Expect,
    origin: Option<String>,
}

#[derive(Debug)]
struct Suite {
    name: String,
    dir: PathBuf,
    module: String,
    distinct_cap: u64,
    wall_budget_ms: u64,
    timeout_ms: Option<u64>,
    checks: Vec<Check>,
}

fn load_suite(dir: &Path, name: &str, repo_root: &Path) -> Result<Suite, String> {
    let meta_path = dir.join("meta.json");
    let context = |detail: String| format!("suite `{name}` ({}): {detail}", meta_path.display());
    let text = fs::read_to_string(&meta_path).map_err(|error| context(error.to_string()))?;
    let meta: Value =
        serde_json::from_str(&text).map_err(|error| context(format!("invalid JSON: {error}")))?;
    let Some(obj) = meta.as_object() else {
        return Err(context("meta.json must be a JSON object".to_owned()));
    };
    let mut errs = Vec::new();
    match obj.get("name").and_then(Value::as_str) {
        Some(found) if found == name => {}
        found => errs.push(format!(
            "`name` must equal the directory name {name:?}, found {found:?}"
        )),
    }
    let distinct_cap = positive(obj, "distinct_cap", true, &mut errs);
    let wall_budget_ms = positive(obj, "wall_budget_ms", true, &mut errs);
    let timeout_ms = positive(obj, "timeout_ms", false, &mut errs);
    check_rust_sources(obj, repo_root, &mut errs);
    let module = module_file(name);
    check_module(dir, &module, &mut errs);
    let checks = parse_checks(obj, &mut errs);
    let cfgs = check_cfg_files(dir, &checks, &mut errs);
    check_expectations(&checks, &cfgs, &mut errs);
    check_property_table(obj, &checks, &cfgs, &mut errs);
    match (distinct_cap, wall_budget_ms) {
        (Some(distinct_cap), Some(wall_budget_ms)) if errs.is_empty() => Ok(Suite {
            name: name.to_owned(),
            dir: dir.to_path_buf(),
            module,
            distinct_cap,
            wall_budget_ms,
            timeout_ms,
            checks,
        }),
        _ => Err(context(format!("\n  - {}", errs.join("\n  - ")))),
    }
}

fn positive(
    obj: &Map<String, Value>,
    key: &str,
    required: bool,
    errs: &mut Vec<String>,
) -> Option<u64> {
    match obj.get(key) {
        None if !required => None,
        Some(value) if value.as_u64().is_some_and(|n| n > 0) => value.as_u64(),
        other => {
            errs.push(format!(
                "`{key}` must be a positive integer, found {other:?}"
            ));
            None
        }
    }
}

fn array<'a>(obj: &'a Map<String, Value>, key: &str, errs: &mut Vec<String>) -> &'a [Value] {
    let Some(items) = obj.get(key).and_then(Value::as_array) else {
        errs.push(format!("`{key}` must be an array"));
        return &[];
    };
    items
}

// A missing list is empty; a present list must hold only strings.
fn string_list(
    obj: &Map<String, Value>,
    key: &str,
    ctx: &str,
    errs: &mut Vec<String>,
) -> Vec<String> {
    let Some(value) = obj.get(key) else {
        return Vec::new();
    };
    let list = value.as_array().and_then(|items| {
        items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
    });
    let Some(list) = list else {
        errs.push(format!("{ctx}: `{key}` must be an array of strings"));
        return Vec::new();
    };
    list
}

fn check_rust_sources(obj: &Map<String, Value>, repo_root: &Path, errs: &mut Vec<String>) {
    let sources = string_list(obj, "rust_sources", "meta.json", errs);
    if sources.is_empty() {
        errs.push("`rust_sources` must list at least one repository file".to_owned());
    }
    for source in &sources {
        let path = Path::new(source);
        if path.is_absolute() || !repo_root.join(path).is_file() {
            errs.push(format!(
                "rust_sources entry {source:?} is not a file under the repository root"
            ));
        }
    }
}

fn module_file(suite: &str) -> String {
    let mut chars = suite.chars();
    chars.next().map_or_else(String::new, |first| {
        format!("{}{}.tla", first.to_ascii_uppercase(), chars.as_str())
    })
}

fn module_header_name(text: &str) -> Option<&str> {
    text.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("----")?;
        let rest = rest
            .trim_start_matches('-')
            .trim_start()
            .strip_prefix("MODULE")?;
        let rest = rest.trim_start();
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        Some(&rest[..end])
    })
}

fn check_module(dir: &Path, module: &str, errs: &mut Vec<String>) {
    let stem = Path::new(module).file_stem().and_then(|stem| stem.to_str());
    match fs::read_to_string(dir.join(module)) {
        Err(error) => errs.push(format!("root module {module} is unreadable ({error})")),
        Ok(text) if module_header_name(&text) == stem => {}
        Ok(text) => errs.push(format!(
            "{module}: MODULE header names {:?}, expected {stem:?}",
            module_header_name(&text)
        )),
    }
}

fn parse_checks(obj: &Map<String, Value>, errs: &mut Vec<String>) -> Vec<Check> {
    let mut checks = Vec::new();
    let pass = array(obj, "pass", errs);
    if pass.is_empty() {
        errs.push("`pass` must declare at least one configuration".to_owned());
    }
    for (index, entry) in pass.iter().enumerate() {
        let ctx = format!("pass[{index}]");
        let Some(entry) = entry.as_object() else {
            errs.push(format!("{ctx} must be an object"));
            continue;
        };
        let Some(cfg) = cfg_field(entry, &ctx, errs) else {
            continue;
        };
        let invariants = string_list(entry, "invariants", &ctx, errs);
        let properties = string_list(entry, "properties", &ctx, errs);
        checks.push(Check {
            cfg,
            expect: Expect::Pass {
                invariants,
                properties,
            },
            origin: None,
        });
    }
    for (index, entry) in array(obj, "failures", errs).iter().enumerate() {
        let ctx = format!("failures[{index}]");
        let Some(entry) = entry.as_object() else {
            errs.push(format!("{ctx} must be an object"));
            continue;
        };
        checks.extend(parse_failure(entry, &ctx, errs));
    }
    checks
}

fn cfg_field(entry: &Map<String, Value>, ctx: &str, errs: &mut Vec<String>) -> Option<String> {
    let cfg = entry.get("cfg").and_then(Value::as_str).unwrap_or_default();
    if !cfg.contains(['/', '\\']) && has_extension(Path::new(cfg), "cfg") {
        Some(cfg.to_owned())
    } else {
        errs.push(format!(
            "{ctx}: `cfg` must be a .cfg file name inside the suite directory, found {cfg:?}"
        ));
        None
    }
}

fn parse_failure(entry: &Map<String, Value>, ctx: &str, errs: &mut Vec<String>) -> Option<Check> {
    let cfg = cfg_field(entry, ctx, errs)?;
    let origin = entry.get("origin").and_then(Value::as_str);
    let Some(origin) = origin.filter(|origin| ORIGINS.contains(origin)) else {
        errs.push(format!(
            "{ctx}: `origin` must be one of {ORIGINS:?}, found {origin:?}"
        ));
        return None;
    };
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let has_codes = entry.contains_key("codes");
    let expect = match entry.get("kind").and_then(Value::as_str) {
        Some("invariant") if name.is_some() && !has_codes => Expect::Invariant(name?.to_owned()),
        Some("liveness") if name.is_some() && !has_codes => Expect::Liveness(name?.to_owned()),
        Some("setup-error") if !entry.contains_key("name") => {
            Expect::SetupError(setup_codes(entry.get("codes"), ctx, errs)?)
        }
        Some(kind @ ("invariant" | "liveness")) => {
            errs.push(format!(
                "{ctx}: kind `{kind}` needs a non-empty `name` and no `codes`"
            ));
            return None;
        }
        Some("setup-error") => {
            errs.push(format!(
                "{ctx}: kind `setup-error` takes `codes`, not `name`"
            ));
            return None;
        }
        other => {
            errs.push(format!(
                "{ctx}: `kind` must be invariant, liveness, or setup-error, found {other:?}"
            ));
            return None;
        }
    };
    Some(Check {
        cfg,
        expect,
        origin: Some(origin.to_owned()),
    })
}

fn setup_codes(value: Option<&Value>, ctx: &str, errs: &mut Vec<String>) -> Option<Vec<i32>> {
    let codes = value.and_then(Value::as_array).and_then(|items| {
        items
            .iter()
            .map(|item| item.as_i64().and_then(|code| i32::try_from(code).ok()))
            .collect::<Option<Vec<_>>>()
    });
    let valid = codes.as_ref().is_some_and(|codes| {
        !codes.is_empty()
            && codes.iter().all(|code| SETUP_ERROR_CODES.contains(code))
            && codes.iter().collect::<BTreeSet<_>>().len() == codes.len()
    });
    if !valid {
        errs.push(format!(
            "{ctx}: setup-error `codes` must be a non-empty, duplicate-free subset of {SETUP_ERROR_CODES:?}"
        ));
        return None;
    }
    codes
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|found| found == extension)
}

// Every declared cfg exists and is declared once; every `*.cfg` in the suite
// directory is declared. Returns the parsed names of non-setup-error cfgs.
fn check_cfg_files(
    dir: &Path,
    checks: &[Check],
    errs: &mut Vec<String>,
) -> BTreeMap<String, CfgNames> {
    let mut declared = BTreeSet::new();
    let mut parsed = BTreeMap::new();
    for check in checks {
        if !declared.insert(check.cfg.as_str()) {
            errs.push(format!("{} is declared more than once", check.cfg));
            continue;
        }
        let text = match fs::read_to_string(dir.join(&check.cfg)) {
            Ok(text) => text,
            Err(error) => {
                errs.push(format!("{}: {error}", check.cfg));
                continue;
            }
        };
        if matches!(check.expect, Expect::SetupError(_)) {
            continue;
        }
        match parse_cfg(&text) {
            Ok(names) => {
                parsed.insert(check.cfg.clone(), names);
            }
            Err(error) => errs.push(format!("{}: {error}", check.cfg)),
        }
    }
    let mut undeclared = Vec::new();
    match fs::read_dir(dir) {
        Ok(entries) => {
            for path in entries.flatten().map(|entry| entry.path()) {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                if has_extension(&path, "cfg") && !declared.contains(name) {
                    undeclared.push(name.to_owned());
                }
            }
        }
        Err(error) => errs.push(format!("cannot list {}: {error}", dir.display())),
    }
    undeclared.sort();
    for name in undeclared {
        errs.push(format!("{name} is not declared in `pass` or `failures`"));
    }
    parsed
}

fn check_expectations(checks: &[Check], cfgs: &BTreeMap<String, CfgNames>, errs: &mut Vec<String>) {
    for check in checks {
        let Some(names) = cfgs.get(&check.cfg) else {
            continue;
        };
        match &check.expect {
            Expect::Pass {
                invariants,
                properties,
            } => {
                compare_names(&check.cfg, "INVARIANT", invariants, &names.invariants, errs);
                compare_names(&check.cfg, "PROPERTY", properties, &names.properties, errs);
            }
            Expect::Invariant(name) if !names.invariants.contains(name) => errs.push(format!(
                "{}: expected invariant `{name}` is not checked under INVARIANT",
                check.cfg
            )),
            Expect::Liveness(name) if !names.properties.contains(name) => errs.push(format!(
                "{}: expected liveness property `{name}` is not checked under PROPERTY",
                check.cfg
            )),
            _ => {}
        }
    }
}

fn compare_names(
    cfg: &str,
    section: &str,
    listed: &[String],
    checked: &BTreeSet<String>,
    errs: &mut Vec<String>,
) {
    let mut unique = BTreeSet::new();
    for name in listed {
        if !unique.insert(name) {
            errs.push(format!("{cfg}: meta.json lists {section} `{name}` twice"));
        }
    }
    let missing: Vec<&String> = checked
        .iter()
        .filter(|name| !unique.contains(name))
        .collect();
    let extra: Vec<&String> = unique
        .iter()
        .copied()
        .filter(|name| !checked.contains(*name))
        .collect();
    if !missing.is_empty() {
        errs.push(format!(
            "{cfg}: {section} {missing:?} checked by the cfg but missing from meta.json"
        ));
    }
    if !extra.is_empty() {
        errs.push(format!(
            "{cfg}: {section} {extra:?} listed in meta.json but not checked by the cfg"
        ));
    }
}

// The canonical property -> Rust table: every expected name has exactly one
// `properties` entry of the matching kind, and every entry is expected.
fn check_property_table(
    obj: &Map<String, Value>,
    checks: &[Check],
    cfgs: &BTreeMap<String, CfgNames>,
    errs: &mut Vec<String>,
) {
    let mut usage: BTreeMap<&str, &str> = BTreeMap::new();
    for check in checks {
        let uses: Vec<(&str, &str)> = match &check.expect {
            Expect::Pass {
                invariants,
                properties,
            } => invariants
                .iter()
                .map(|name| (name.as_str(), "invariant"))
                .chain(properties.iter().map(|name| (name.as_str(), "liveness")))
                .collect(),
            Expect::Invariant(name) => vec![(name.as_str(), "invariant")],
            Expect::Liveness(name) => vec![(name.as_str(), "liveness")],
            Expect::SetupError(_) => Vec::new(),
        };
        for (name, kind) in uses {
            if let Some(previous) = usage.insert(name, kind)
                && previous != kind
            {
                errs.push(format!(
                    "`{name}` is expected both as {previous} and as {kind}"
                ));
            }
        }
    }
    let mut mapped = BTreeSet::new();
    for (index, entry) in array(obj, "properties", errs).iter().enumerate() {
        let ctx = format!("properties[{index}]");
        let Some(entry) = entry.as_object() else {
            errs.push(format!("{ctx} must be an object"));
            continue;
        };
        let text = |key: &str| {
            entry
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        };
        let (Some(name), Some(kind), Some(cfg), Some(_rust)) =
            (text("name"), text("kind"), text("cfg"), text("rust"))
        else {
            errs.push(format!(
                "{ctx}: `name`, `kind`, `cfg`, and `rust` must be non-empty strings"
            ));
            continue;
        };
        if !mapped.insert(name) {
            errs.push(format!("{ctx}: `{name}` has more than one entry"));
        }
        match usage.get(name) {
            None => errs.push(format!(
                "{ctx}: `{name}` is not expected by any pass or failure entry"
            )),
            Some(expected) if *expected != kind => errs.push(format!(
                "{ctx}: `{name}` has kind `{kind}` but is expected as `{expected}`"
            )),
            Some(_) => {}
        }
        let declared = cfgs.get(cfg).is_some_and(|names| match kind {
            "invariant" => names.invariants.contains(name),
            "liveness" => names.properties.contains(name),
            _ => false,
        });
        if !declared {
            errs.push(format!(
                "{ctx}: `{name}` ({kind}) is not checked by its `cfg` {cfg:?}"
            ));
        }
    }
    for name in usage.keys().filter(|name| !mapped.contains(*name)) {
        errs.push(format!(
            "`{name}` has no `properties` entry mapping it to Rust"
        ));
    }
}

// ---------------------------------------------------------------------------
// Discovery (M6: unregistered suite directories fail by default)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Discovery {
    suites: Vec<Suite>,
    skipped: Vec<String>,
}

struct Scan {
    registered: BTreeMap<String, PathBuf>,
    unregistered: BTreeSet<String>,
}

fn scan_specs(specs: &Path) -> Result<Scan, String> {
    let unreadable = |error: io::Error| format!("cannot read {}: {error}", specs.display());
    let mut scan = Scan {
        registered: BTreeMap::new(),
        unregistered: BTreeSet::new(),
    };
    for entry in fs::read_dir(specs).map_err(unreadable)? {
        let path = entry.map_err(unreadable)?.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            return Err(format!("suite directory {} is not UTF-8", path.display()));
        };
        if path.join("meta.json").is_file() {
            scan.registered.insert(name, path);
        } else if has_model_files(&path)? {
            scan.unregistered.insert(name);
        }
    }
    Ok(scan)
}

fn has_model_files(dir: &Path) -> Result<bool, String> {
    let unreadable = |error: io::Error| format!("cannot read {}: {error}", dir.display());
    for entry in fs::read_dir(dir).map_err(unreadable)? {
        let path = entry.map_err(unreadable)?.path();
        if has_extension(&path, "tla") || has_extension(&path, "cfg") {
            return Ok(true);
        }
    }
    Ok(false)
}

struct Picked {
    suites: Vec<(String, PathBuf)>,
    skipped: Vec<String>,
}

fn select(scan: &Scan, selection: &Selection, allow_partial: bool) -> Result<Picked, String> {
    let Selection::Only(names) = selection else {
        if !scan.unregistered.is_empty() && !allow_partial {
            let dirs: Vec<&String> = scan.unregistered.iter().collect();
            return Err(format!(
                "unregistered suite directories {dirs:?} contain .tla/.cfg files but no meta.json; \
                 register them (specs/README.md), select suites with REBAR_TLA_SUITES, or set \
                 REBAR_TLA_ALLOW_PARTIAL=1 during a parallel wave (never in the dedicated gate)"
            ));
        }
        let skipped = scan
            .unregistered
            .iter()
            .map(|name| format!("{name} (unregistered: no meta.json; REBAR_TLA_ALLOW_PARTIAL=1)"))
            .collect();
        let suites = scan
            .registered
            .iter()
            .map(|(name, dir)| (name.clone(), dir.clone()))
            .collect();
        return Ok(Picked { suites, skipped });
    };
    let mut suites = Vec::new();
    for name in names {
        let Some(dir) = scan.registered.get(name) else {
            let known: Vec<&String> = scan.registered.keys().collect();
            return Err(if scan.unregistered.contains(name) {
                format!("REBAR_TLA_SUITES selects `{name}`, but specs/{name} has no meta.json")
            } else {
                format!("REBAR_TLA_SUITES selects unknown suite `{name}` (registered: {known:?})")
            });
        };
        suites.push((name.clone(), dir.clone()));
    }
    suites.sort();
    let skipped = scan
        .registered
        .keys()
        .filter(|name| !names.contains(name))
        .map(|name| format!("{name} (not selected by REBAR_TLA_SUITES)"))
        .chain(scan.unregistered.iter().map(|name| {
            format!("{name} (not selected by REBAR_TLA_SUITES; unregistered: no meta.json)")
        }))
        .collect();
    Ok(Picked { suites, skipped })
}

fn discover(
    specs: &Path,
    selection: &Selection,
    allow_partial: bool,
    repo_root: &Path,
) -> Result<Discovery, String> {
    let scan = scan_specs(specs)?;
    let picked = select(&scan, selection, allow_partial)?;
    if picked.suites.is_empty() {
        return Err(format!(
            "no registered TLA+ suite under {}; the gate cannot pass with zero checks",
            specs.display()
        ));
    }
    let mut suites = Vec::new();
    let mut errors = Vec::new();
    for (name, dir) in picked.suites {
        match load_suite(&dir, &name, repo_root) {
            Ok(suite) => suites.push(suite),
            Err(error) => errors.push(error),
        }
    }
    if errors.is_empty() {
        Ok(Discovery {
            suites,
            skipped: picked.skipped,
        })
    } else {
        Err(errors.join("\n"))
    }
}

// ---------------------------------------------------------------------------
// Result mapping (exit code + last non-empty stdout line as JSON)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Ok,
    Invariant(String),
    Liveness(String),
    SetupError(i32),
}

const fn exit_meaning(code: i32) -> &'static str {
    match code {
        0 => "ok",
        10 => "assumption/postcondition",
        11 => "deadlock",
        12 => "invariant",
        13 => "liveness/action property",
        75 => "incomplete successor",
        76 => "evaluation error",
        150 => "parse error",
        151 => "config error",
        255 => "other/internal",
        _ => "unknown",
    }
}

fn exit_text(code: Option<i32>) -> String {
    code.map_or_else(|| "signal".to_owned(), |code| code.to_string())
}

fn last_line(stdout: &str) -> Option<&str> {
    stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
}

fn parse_last_json(stdout: &str) -> Result<Value, String> {
    let line = last_line(stdout).ok_or("the checker printed no JSON result line")?;
    let value: Value = serde_json::from_str(line)
        .map_err(|error| format!("the last stdout line is not JSON ({error})"))?;
    if value.is_object() {
        Ok(value)
    } else {
        Err("the last stdout line is not a JSON object".to_owned())
    }
}

// everystate 0.4.5 reports an invariant broken by an initial state as
// `invariant-init` (also exit 12).
fn classify(code: Option<i32>, json: &Value) -> Result<Verdict, String> {
    let status = json.get("status").and_then(Value::as_str);
    let name = json.get("name").and_then(Value::as_str);
    match (code, status, name) {
        (Some(0), Some("ok"), _) => Ok(Verdict::Ok),
        (Some(12), Some("invariant" | "invariant-init"), Some(name)) => {
            Ok(Verdict::Invariant(name.to_owned()))
        }
        (Some(13), Some("liveness"), Some(name)) => Ok(Verdict::Liveness(name.to_owned())),
        (Some(code @ (150 | 151)), Some("setup-error"), _) => Ok(Verdict::SetupError(code)),
        (Some(code @ (0 | 12 | 13 | 150 | 151)), status, name) => Err(format!(
            "rejected checker result: exit {code} ({}) with status {status:?} and name {name:?}",
            exit_meaning(code)
        )),
        (Some(code), status, _) => Err(format!(
            "checker exit {code} ({}) with status {status:?}: {}",
            exit_meaning(code),
            json.get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message")
        )),
        (None, status, _) => Err(format!("checker killed by a signal (status {status:?})")),
    }
}

fn judge(expect: &Expect, verdict: &Verdict) -> Result<(), String> {
    let matched = match (expect, verdict) {
        (Expect::Pass { .. }, Verdict::Ok) => true,
        (Expect::Invariant(want), Verdict::Invariant(got))
        | (Expect::Liveness(want), Verdict::Liveness(got)) => want == got,
        (Expect::SetupError(codes), Verdict::SetupError(code)) => codes.contains(code),
        _ => false,
    };
    if matched {
        Ok(())
    } else {
        Err(format!("expected {}, got {verdict:?}", expect.describe()))
    }
}

fn check_states(suite: &Suite, expect: &Expect, json: &Value) -> Result<(), String> {
    if matches!(expect, Expect::SetupError(_)) {
        return Ok(());
    }
    let distinct = json
        .get("distinct")
        .and_then(Value::as_u64)
        .ok_or("the checker JSON has no `distinct` count")?;
    if distinct > suite.distinct_cap {
        return Err(format!(
            "distinct={distinct} exceeds the suite cap {}",
            suite.distinct_cap
        ));
    }
    if matches!(expect, Expect::Pass { .. }) {
        if distinct == 0 {
            return Err("vacuous pass: zero distinct states explored".to_owned());
        }
        let queue = json.get("queue").and_then(Value::as_u64);
        if queue != Some(0) {
            return Err(format!(
                "incomplete pass: queue={queue:?}, an exhaustive search ends with an empty queue"
            ));
        }
    }
    Ok(())
}

struct Evaluation {
    line: String,
    failure: Option<String>,
    wall_ms: u64,
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn preview(text: &str) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}...[truncated]")
    } else {
        head
    }
}

fn check_prefix(suite: &Suite, check: &Check) -> String {
    let mut line = format!(
        "tla suite={} cfg={} kind={}",
        suite.name,
        check.cfg,
        check.expect.kind()
    );
    if let Some(origin) = &check.origin {
        let _ = write!(line, " origin={origin}");
    }
    line
}

fn verify(
    suite: &Suite,
    check: &Check,
    outcome: &Outcome,
    timing: Timing,
    line: &mut String,
) -> Result<(), String> {
    let wall_ms = millis(outcome.wall);
    let _ = write!(line, " exit={}", exit_text(outcome.code));
    let json = parse_last_json(&outcome.stdout)?;
    let status = json.get("status").and_then(Value::as_str);
    let _ = write!(line, " status={}", status.unwrap_or("<missing>"));
    if let Some(name) = json.get("name").and_then(Value::as_str) {
        let _ = write!(line, " name={name}");
    }
    for key in ["generated", "distinct", "queue", "depth"] {
        if let Some(count) = json.get(key).and_then(Value::as_u64) {
            let _ = write!(line, " {key}={count}");
        }
    }
    judge(&check.expect, &classify(outcome.code, &json)?)?;
    check_states(suite, &check.expect, &json)?;
    if wall_ms > suite.wall_budget_ms {
        if timing == Timing::Strict {
            return Err(format!(
                "wall_ms={wall_ms} exceeds the {} ms budget (REBAR_TLA_TIMING=strict)",
                suite.wall_budget_ms
            ));
        }
        line.push_str(" over_budget=soft");
    }
    Ok(())
}

fn evaluate(
    suite: &Suite,
    check: &Check,
    outcome: &Outcome,
    timeout_ms: u64,
    timing: Timing,
) -> Evaluation {
    let wall_ms = millis(outcome.wall);
    let mut line = check_prefix(suite, check);
    let result = if outcome.timed_out {
        Err(format!(
            "timed out: killed after {wall_ms} ms (limit {timeout_ms} ms; REBAR_TLA_TIMEOUT_MS overrides)"
        ))
    } else {
        verify(suite, check, outcome, timing, &mut line)
    };
    let _ = write!(
        line,
        " wall_ms={wall_ms} budget_ms={} cap={}",
        suite.wall_budget_ms, suite.distinct_cap
    );
    let failure = result.err().map(|detail| {
        let _ = write!(line, " FAILED: {detail}");
        format!(
            "suite={} cfg={} expected={}: {detail}\n    exit={} last_json={}\n    stderr={}",
            suite.name,
            check.cfg,
            check.expect.describe(),
            exit_text(outcome.code),
            preview(last_line(&outcome.stdout).unwrap_or("<none>")),
            preview(outcome.stderr.trim())
        )
    });
    Evaluation {
        line,
        failure,
        wall_ms,
    }
}

// ---------------------------------------------------------------------------
// Dedicated run
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Tally {
    pass: usize,
    invariant: usize,
    liveness: usize,
    setup_error: usize,
    failed: usize,
    wall_ms: u64,
}

impl Tally {
    fn record(&mut self, expect: &Expect, evaluation: &Evaluation) {
        match expect {
            Expect::Pass { .. } => self.pass += 1,
            Expect::Invariant(_) => self.invariant += 1,
            Expect::Liveness(_) => self.liveness += 1,
            Expect::SetupError(_) => self.setup_error += 1,
        }
        self.failed += usize::from(evaluation.failure.is_some());
        self.wall_ms = self.wall_ms.saturating_add(evaluation.wall_ms);
    }

    const fn checks(&self) -> usize {
        self.pass + self.invariant + self.liveness + self.setup_error
    }

    fn summary(&self, suites: usize, skipped: usize) -> String {
        format!(
            "tla: suites={suites} pass={} invariant={} liveness={} setup-error={} skipped={skipped} failed={} total_wall_ms={}",
            self.pass, self.invariant, self.liveness, self.setup_error, self.failed, self.wall_ms
        )
    }
}

fn run_check(bin: &Path, settings: &Settings, suite: &Suite, check: &Check) -> Evaluation {
    let timeout_ms = effective_timeout_ms(
        settings.timeout_override_ms,
        suite.timeout_ms,
        suite.wall_budget_ms,
    );
    let mut command = Command::new(bin);
    command.current_dir(&suite.dir).args([
        "-workers",
        settings.workers.as_str(),
        "-json",
        "-config",
        check.cfg.as_str(),
        suite.module.as_str(),
    ]);
    match run_with_timeout(&mut command, Duration::from_millis(timeout_ms)) {
        Ok(outcome) => evaluate(suite, check, &outcome, timeout_ms, settings.timing),
        Err(error) => {
            let detail = format!("cannot run {}: {error}", bin.display());
            Evaluation {
                line: format!("{} FAILED: {detail}", check_prefix(suite, check)),
                failure: Some(format!("suite={} cfg={}: {detail}", suite.name, check.cfg)),
                wall_ms: 0,
            }
        }
    }
}

fn run_dedicated(lookup: Lookup<'_>) -> Result<(), String> {
    let settings = Settings::from_env(lookup)?;
    for note in &settings.notes {
        println!("tla: note: {note}");
    }
    let root = repo_root()?;
    let discovery = discover(
        &root.join("specs"),
        &settings.selection,
        settings.allow_partial,
        &root,
    )?;
    for skipped in &discovery.skipped {
        println!("tla: skip {skipped}");
    }
    let bin = match resolve_checker(&settings, &probe_version)? {
        Checker::Run(bin) => bin,
        Checker::Skip(notice) => {
            println!("tla: SKIPPED: {notice}");
            return Ok(());
        }
    };
    let names: Vec<&str> = discovery
        .suites
        .iter()
        .map(|suite| suite.name.as_str())
        .collect();
    println!(
        "tla: checker=\"{EXPECTED_VERSION}\" bin={} workers={} suites={}",
        bin.display(),
        settings.workers,
        names.join(",")
    );
    let mut tally = Tally::default();
    let mut failures = Vec::new();
    for suite in &discovery.suites {
        for check in &suite.checks {
            let evaluation = run_check(&bin, &settings, suite, check);
            println!("{}", evaluation.line);
            tally.record(&check.expect, &evaluation);
            failures.extend(evaluation.failure);
        }
    }
    println!(
        "{}",
        tally.summary(discovery.suites.len(), discovery.skipped.len())
    );
    if tally.checks() == 0 {
        return Err("zero checks ran; the TLA+ gate cannot pass vacuously".to_owned());
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} of {} TLA+ checks failed:\n{}",
            failures.len(),
            tally.checks(),
            failures.join("\n")
        ))
    }
}

#[test]
#[ignore = "requires everystate 0.4.5"]
fn tla_models() {
    if let Err(error) = run_dedicated(&env_lookup) {
        panic!("TLA+ verification failed:\n{error}");
    }
}

// ---------------------------------------------------------------------------
// Metadata and policy tests (no checker required)
// ---------------------------------------------------------------------------

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rebar-tla-models-{}-{tag}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn root() -> PathBuf {
    repo_root().expect("repository root")
}

fn copy_smoke(specs: &Path) -> PathBuf {
    let source = root().join("specs").join("smoke");
    let target = specs.join("smoke");
    fs::create_dir_all(&target).expect("create smoke copy");
    for entry in fs::read_dir(&source).expect("read specs/smoke") {
        let path = entry.expect("smoke entry").path();
        if path.is_file() {
            let name = path.file_name().expect("smoke file name");
            fs::copy(&path, target.join(name)).expect("copy smoke file");
        }
    }
    target
}

fn settings_from(pairs: &[(&str, &str)]) -> Result<Settings, String> {
    let vars: BTreeMap<String, String> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    Settings::from_env(&|key| vars.get(key).cloned())
}

fn suite_names(discovery: &Discovery) -> Vec<&str> {
    discovery
        .suites
        .iter()
        .map(|suite| suite.name.as_str())
        .collect()
}

fn smoke_suite() -> Suite {
    let root = root();
    load_suite(&root.join("specs").join("smoke"), "smoke", &root)
        .unwrap_or_else(|error| panic!("{error}"))
}

fn drift_error(tag: &str, mutate: impl FnOnce(&mut Value, &Path)) -> String {
    let temp = TempDir::new(tag);
    let dir = copy_smoke(temp.path());
    let meta_path = dir.join("meta.json");
    let mut meta: Value = serde_json::from_str(&fs::read_to_string(&meta_path).expect("read meta"))
        .expect("parse meta");
    mutate(&mut meta, &dir);
    fs::write(&meta_path, meta.to_string()).expect("write meta");
    match discover(temp.path(), &Selection::All, false, &root()) {
        Ok(_) => panic!("{tag}: drifted metadata was accepted"),
        Err(error) => error,
    }
}

#[test]
fn cfg_expected_names_match_metadata() {
    // Honors REBAR_TLA_SUITES / REBAR_TLA_ALLOW_PARTIAL so slices can run
    // while sibling suites are being written; unset, it scans every suite.
    let settings = Settings::from_env(&env_lookup).unwrap_or_else(|error| panic!("{error}"));
    let root = root();
    match discover(
        &root.join("specs"),
        &settings.selection,
        settings.allow_partial,
        &root,
    ) {
        Ok(discovery) => assert!(!discovery.suites.is_empty()),
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn smoke_suite_exercises_every_result_path() {
    let kinds: BTreeSet<&str> = smoke_suite()
        .checks
        .iter()
        .map(|check| check.expect.kind())
        .collect();
    assert_eq!(
        kinds,
        BTreeSet::from(["pass", "invariant", "liveness", "setup-error"])
    );
}

#[test]
fn missing_binary_policy_is_fail_closed() {
    let not_found = |_: &Path| -> io::Result<String> { Err(io::ErrorKind::NotFound.into()) };
    let pinned = |_: &Path| -> io::Result<String> { Ok(format!("{EXPECTED_VERSION}\n")) };
    let resolve = |pairs: &[(&str, &str)], probe: &dyn Fn(&Path) -> io::Result<String>| {
        resolve_checker(&settings_from(pairs).expect("valid settings"), probe)
    };

    // Default (dedicated) mode: a missing checker fails.
    assert!(resolve(&[], &not_found).is_err());
    // The emergency escape hatch is explicit...
    assert!(matches!(
        resolve(&[("REBAR_TLA_ALLOW_MISSING", "1")], &not_found),
        Ok(Checker::Skip(_))
    ));
    // ...and ignored in required mode (scripts/verify-tla.sh).
    assert!(
        resolve(
            &[
                ("REBAR_TLA_ALLOW_MISSING", "1"),
                ("REBAR_TLA_REQUIRED", "1")
            ],
            &not_found
        )
        .is_err()
    );
    // An explicit EVERYSTATE_BIN that cannot run is misconfiguration, never a skip.
    assert!(
        resolve(
            &[
                ("EVERYSTATE_BIN", "/nonexistent/everystate"),
                ("REBAR_TLA_ALLOW_MISSING", "1")
            ],
            &not_found
        )
        .is_err()
    );
    assert_eq!(
        resolve(&[("EVERYSTATE_BIN", "/opt/everystate")], &pinned),
        Ok(Checker::Run(PathBuf::from("/opt/everystate")))
    );
    assert_eq!(
        resolve(&[], &pinned),
        Ok(Checker::Run(PathBuf::from("everystate")))
    );
    // The real probe reports a missing binary as NotFound, which the
    // policy above depends on.
    let error = probe_version(Path::new("/nonexistent/rebar-tla/everystate"))
        .expect_err("a missing binary cannot be probed");
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[test]
fn checker_version_pin_is_exact_in_every_mode() {
    for printed in [
        "everystate 0.4.6\n",
        "everystate 0.4.50",
        "everystate 0.4.5-rc1",
        "everystate 0.4.4",
        "true (GNU coreutils) 9.4",
        "",
    ] {
        let probe = |_: &Path| -> io::Result<String> { Ok(printed.to_owned()) };
        for pairs in [
            &[][..],
            &[("REBAR_TLA_ALLOW_MISSING", "1")][..],
            &[("EVERYSTATE_BIN", "/opt/everystate")][..],
        ] {
            let settings = settings_from(pairs).expect("valid settings");
            assert!(
                resolve_checker(&settings, &probe).is_err(),
                "{printed:?} accepted with {pairs:?}"
            );
        }
    }
    assert_eq!(check_version("  everystate 0.4.5\n"), Ok(()));
}

#[test]
fn environment_policy_rejects_ambiguous_values() {
    for pairs in [
        &[("REBAR_TLA_REQUIRED", "true")][..],
        &[("REBAR_TLA_ALLOW_MISSING", "yes")][..],
        &[("REBAR_TLA_ALLOW_PARTIAL", "2")][..],
        &[("EVERYSTATE_WORKERS", "0")][..],
        &[("EVERYSTATE_WORKERS", "all")][..],
        &[("REBAR_TLA_TIMING", "strcit")][..],
        &[("REBAR_TLA_TIMEOUT_MS", "0")][..],
        &[("REBAR_TLA_TIMEOUT_MS", "30s")][..],
        &[("REBAR_TLA_SUITES", "")][..],
    ] {
        assert!(settings_from(pairs).is_err(), "{pairs:?} accepted");
    }
    let required = settings_from(&[
        ("REBAR_TLA_REQUIRED", "1"),
        ("REBAR_TLA_ALLOW_PARTIAL", "1"),
        ("REBAR_TLA_ALLOW_MISSING", "1"),
    ])
    .expect("valid settings");
    assert!(!required.allow_partial && !required.allow_missing);
    let tuned = settings_from(&[
        ("EVERYSTATE_WORKERS", "4"),
        ("REBAR_TLA_TIMING", "strict"),
        ("REBAR_TLA_TIMEOUT_MS", "100"),
    ])
    .expect("valid settings");
    assert_eq!(tuned.workers, "4");
    assert_eq!(tuned.timing, Timing::Strict);
    assert_eq!(tuned.timeout_override_ms, Some(100));
}

#[test]
fn timeout_policy_prefers_env_then_meta_then_budget() {
    assert_eq!(effective_timeout_ms(None, None, 250), 30_000);
    assert_eq!(effective_timeout_ms(None, None, 10_000), 50_000);
    assert_eq!(effective_timeout_ms(None, Some(5_000), 10_000), 5_000);
    assert_eq!(effective_timeout_ms(Some(100), Some(5_000), 10_000), 100);
}

#[cfg(unix)]
#[test]
fn overrunning_checker_is_killed_at_the_timeout() {
    let started = Instant::now();
    let outcome = run_with_timeout(Command::new("sleep").arg("30"), Duration::from_millis(100))
        .expect("spawn sleep");
    assert!(outcome.timed_out);
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn unregistered_suite_dir_is_an_error() {
    let temp = TempDir::new("unregistered");
    copy_smoke(temp.path());
    let orphan = temp.path().join("orphan");
    fs::create_dir_all(&orphan).expect("create orphan");
    fs::write(orphan.join("Orphan.tla"), "---- MODULE Orphan ----\n====\n").expect("write orphan");
    let notes = temp.path().join("notes");
    fs::create_dir_all(&notes).expect("create notes");
    fs::write(notes.join("README.md"), "not a suite").expect("write notes");
    let root = root();

    let error = discover(temp.path(), &Selection::All, false, &root)
        .expect_err("strict discovery must reject the orphan");
    assert!(
        error.contains("orphan") && error.contains("meta.json"),
        "{error}"
    );

    let partial =
        discover(temp.path(), &Selection::All, true, &root).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(suite_names(&partial), ["smoke"]);
    assert_eq!(partial.skipped.len(), 1);
    assert!(partial.skipped[0].starts_with("orphan"));

    let only = Selection::Only(vec!["smoke".to_owned()]);
    let selected = discover(temp.path(), &only, false, &root).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(suite_names(&selected), ["smoke"]);
    assert!(
        selected
            .skipped
            .iter()
            .any(|skip| skip.starts_with("orphan"))
    );

    // Explicitly selecting an unregistered suite fails even with allow-partial.
    let orphan_only = Selection::Only(vec!["orphan".to_owned()]);
    assert!(discover(temp.path(), &orphan_only, true, &root).is_err());

    // A cfg-only directory is a partial suite too.
    fs::remove_file(orphan.join("Orphan.tla")).expect("remove orphan module");
    fs::write(orphan.join("Orphan.cfg"), "SPECIFICATION Spec\n").expect("write orphan cfg");
    assert!(discover(temp.path(), &Selection::All, false, &root).is_err());
}

#[test]
fn zero_selected_suites_fails() {
    assert_eq!(parse_selection(None), Ok(Selection::All));
    assert_eq!(
        parse_selection(Some(" smoke ,")),
        Ok(Selection::Only(vec!["smoke".to_owned()]))
    );
    for raw in ["", " , ", "smoke,smoke"] {
        assert!(parse_selection(Some(raw)).is_err(), "{raw:?} accepted");
    }
    let temp = TempDir::new("zero");
    let root = root();
    assert!(discover(temp.path(), &Selection::All, true, &root).is_err());
    assert!(discover(&temp.path().join("missing"), &Selection::All, true, &root).is_err());
    copy_smoke(temp.path());
    let unknown = Selection::Only(vec!["nosuch".to_owned()]);
    assert!(discover(temp.path(), &unknown, true, &root).is_err());
}

#[test]
fn metadata_drift_is_rejected() {
    let error = drift_error("omitted", |meta, _| {
        meta["pass"][0]["invariants"] = json!([]);
    });
    assert!(error.contains("InRange"), "{error}");
    let error = drift_error("extra", |meta, _| {
        meta["pass"][0]["invariants"] = json!(["InRange", "Ghost"]);
    });
    assert!(error.contains("Ghost"), "{error}");
    let error = drift_error("unreferenced", |_, dir| {
        fs::write(dir.join("Smoke.extra.cfg"), "SPECIFICATION Spec\n").expect("write cfg");
    });
    assert!(error.contains("Smoke.extra.cfg"), "{error}");
    let error = drift_error("unmapped", |meta, _| {
        meta["properties"]
            .as_array_mut()
            .expect("properties array")
            .retain(|entry| entry["name"] != "NeverOne");
    });
    assert!(error.contains("NeverOne"), "{error}");
    let error = drift_error("undeclared", |meta, _| {
        meta["failures"][0]["name"] = json!("Ghost");
    });
    assert!(error.contains("Ghost"), "{error}");
    let error = drift_error("renamed", |meta, _| meta["name"] = json!("smoky"));
    assert!(error.contains("smoky"), "{error}");
    let error = drift_error("missing-cfg", |meta, _| {
        meta["failures"][1]["cfg"] = json!("Smoke.gone.cfg");
    });
    assert!(error.contains("Smoke.gone.cfg"), "{error}");
    let error = drift_error("bad-origin", |meta, _| {
        meta["failures"][0]["origin"] = json!("guess");
    });
    assert!(error.contains("origin"), "{error}");
}

#[test]
fn cfg_parser_follows_the_everystate_grammar() {
    let names = parse_cfg(
        r#"\* comment: INVARIANT Ghost
(* block (* nested: INVARIANT Ghost2 *) still a comment *)
CONSTANTS Mode = "INVARIANT Fake" Nodes = {1, 2} Low = -1
SPECIFICATION Spec
INVARIANT A B
INVARIANTS
  C
PROPERTY Live
PROPERTIES Live2
CHECK_DEADLOCK FALSE
"#,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        names.invariants,
        BTreeSet::from(["A", "B", "C"].map(str::to_owned))
    );
    assert_eq!(
        names.properties,
        BTreeSet::from(["Live", "Live2"].map(str::to_owned))
    );
    assert!(parse_cfg("INIT Init NEXT Next").is_ok());
    for bad in [
        "SPECIFICATION",
        "SPECIFICATION Spec INVARIANT 123",
        "SPECIFICATION Spec Extra",
        "CONSTANT Mode = \"none\nSPECIFICATION Spec",
        "(* open\nSPECIFICATION Spec",
        "INVARIANT Inv",
        "INIT Init INVARIANT Inv",
    ] {
        assert!(parse_cfg(bad).is_err(), "{bad:?} accepted");
    }
}

const OK_JSON: &str = r#"{"status":"ok","generated":3,"distinct":2,"queue":0,"depth":2}"#;

// (cfg, exit code, stdout) results the smoke expectations must reject.
const REJECTED_RESULTS: [(&str, i32, &str); 20] = [
    // exit 0 with a non-ok status
    (
        "Smoke.cfg",
        0,
        r#"{"status":"invariant","name":"InRange","distinct":2,"queue":0}"#,
    ),
    // vacuous pass (no behavior spec)
    (
        "Smoke.cfg",
        0,
        r#"{"status":"ok","generated":0,"distinct":0,"queue":0,"depth":0}"#,
    ),
    // over the suite cap
    (
        "Smoke.cfg",
        0,
        r#"{"status":"ok","distinct":5001,"queue":0}"#,
    ),
    // incomplete search
    ("Smoke.cfg", 0, r#"{"status":"ok","distinct":2,"queue":4}"#),
    // no distinct count
    ("Smoke.cfg", 0, r#"{"status":"ok","queue":0}"#),
    ("Smoke.cfg", 0, "not json"),
    ("Smoke.cfg", 0, ""),
    ("Smoke.cfg", 11, r#"{"status":"deadlock","distinct":2}"#),
    (
        "Smoke.cfg",
        75,
        r#"{"status":"incomplete","message":"successor not specified"}"#,
    ),
    (
        "Smoke.cfg",
        76,
        r#"{"status":"error","message":"evaluation"}"#,
    ),
    (
        "Smoke.cfg",
        151,
        r#"{"status":"setup-error","kind":"config","message":"m"}"#,
    ),
    // the mutant was not detected
    ("Smoke.mutant.cfg", 0, OK_JSON),
    (
        "Smoke.mutant.cfg",
        12,
        r#"{"status":"invariant","name":"Other","distinct":3}"#,
    ),
    (
        "Smoke.mutant.cfg",
        12,
        r#"{"status":"invariant","distinct":3}"#,
    ),
    (
        "Smoke.mutant.cfg",
        12,
        r#"{"status":"invariant","name":"InRange","distinct":9000}"#,
    ),
    (
        "Smoke.livefail.cfg",
        12,
        r#"{"status":"invariant","name":"NeverOne","distinct":2}"#,
    ),
    (
        "Smoke.livefail.cfg",
        13,
        r#"{"status":"action-property","name":"NeverOne","distinct":2}"#,
    ),
    (
        "Smoke.broken.cfg",
        12,
        r#"{"status":"invariant","name":"InRange","distinct":3}"#,
    ),
    (
        "Smoke.broken.cfg",
        151,
        r#"{"status":"ok","distinct":2,"queue":0}"#,
    ),
    (
        "Smoke.broken.cfg",
        255,
        r#"{"status":"error","message":"internal"}"#,
    ),
];

fn checker_outcome(code: i32, stdout: &str) -> Outcome {
    Outcome {
        code: Some(code),
        stdout: stdout.to_owned(),
        stderr: String::new(),
        wall: Duration::from_millis(5),
        timed_out: false,
    }
}

fn smoke_failure(suite: &Suite, cfg: &str, outcome: &Outcome, timing: Timing) -> Option<String> {
    let check = suite
        .checks
        .iter()
        .find(|check| check.cfg == cfg)
        .expect("smoke cfg");
    evaluate(suite, check, outcome, 1_000, timing).failure
}

#[test]
fn declared_checker_results_are_accepted() {
    let suite = smoke_suite();
    let printed_then_ok = format!("\"printed\"\n{OK_JSON}\n\n");
    for (cfg, code, stdout) in [
        ("Smoke.cfg", 0, printed_then_ok.as_str()),
        (
            "Smoke.mutant.cfg",
            12,
            r#"{"status":"invariant","name":"InRange","distinct":3,"queue":0}"#,
        ),
        (
            "Smoke.mutant.cfg",
            12,
            r#"{"status":"invariant-init","name":"InRange","distinct":1,"queue":1}"#,
        ),
        (
            "Smoke.livefail.cfg",
            13,
            r#"{"status":"liveness","name":"NeverOne","distinct":2,"queue":0}"#,
        ),
        (
            "Smoke.broken.cfg",
            150,
            r#"{"status":"setup-error","kind":"parse","message":"m"}"#,
        ),
        (
            "Smoke.broken.cfg",
            151,
            r#"{"status":"setup-error","kind":"config","message":"m"}"#,
        ),
    ] {
        let outcome = checker_outcome(code, stdout);
        assert_eq!(
            smoke_failure(&suite, cfg, &outcome, Timing::Soft),
            None,
            "{cfg} exit {code}"
        );
    }
}

#[test]
fn undeclared_or_inconsistent_checker_results_fail() {
    let suite = smoke_suite();
    for (cfg, code, stdout) in REJECTED_RESULTS {
        let outcome = checker_outcome(code, stdout);
        assert!(
            smoke_failure(&suite, cfg, &outcome, Timing::Soft).is_some(),
            "{cfg} exit {code} accepted: {stdout}"
        );
    }
}

#[test]
fn timeouts_signals_and_strict_budgets_fail() {
    let suite = smoke_suite();
    let mut killed = checker_outcome(0, OK_JSON);
    killed.timed_out = true;
    assert!(smoke_failure(&suite, "Smoke.cfg", &killed, Timing::Soft).is_some());
    let mut signalled = checker_outcome(0, OK_JSON);
    signalled.code = None;
    assert!(smoke_failure(&suite, "Smoke.cfg", &signalled, Timing::Soft).is_some());
    let mut slow = checker_outcome(0, OK_JSON);
    slow.wall = Duration::from_millis(suite.wall_budget_ms + 1);
    assert!(smoke_failure(&suite, "Smoke.cfg", &slow, Timing::Strict).is_some());
    assert_eq!(
        smoke_failure(&suite, "Smoke.cfg", &slow, Timing::Soft),
        None
    );
}
