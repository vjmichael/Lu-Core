//! The test and error pipeline (Lu IDE phase 3, IDE-05 with the owner's
//! answers of 2026-11-30): what builds and test runs print, turned into a
//! result record, a problems list, failure counts for automatic restore,
//! and a failures-first digest for the model.
//!
//! The raw output is never changed: everything here is derived from it and
//! is still command output (data, no authority). Output is recognized by
//! its format, not by the command text. An unrecognized line is ignored; a
//! run nothing recognizes falls back to pass or fail from the exit status.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use rusqlite::{params, Connection, OptionalExtension};

// ---------------------------------------------------------------- sameness

/// Display width: longer lines are cut in the cleaned copy (the raw output
/// keeps them whole).
pub const MAX_LINE: usize = 2000;

/// The cleaned copy parsers read: ANSI colour and cursor codes removed,
/// carriage-return rewrites (progress bars) collapsed to their final state,
/// line endings unified, very long lines cut.
pub fn clean(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        // A progress bar rewrites its line: keep what was written last.
        let last = line.rsplit('\r').find(|s| !s.trim().is_empty()).unwrap_or("");
        let plain = strip_ansi(last);
        if plain.chars().count() > MAX_LINE {
            out.extend(plain.chars().take(MAX_LINE));
            out.push_str(" […]");
        } else {
            out.push_str(&plain);
        }
        out.push('\n');
    }
    out.pop();
    out
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    // CSI: parameters, then one final byte in @..~.
                    for d in chars.by_ref() {
                        if ('@'..='~').contains(&d) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC: up to BEL or ESC \.
                    chars.next();
                    while let Some(d) = chars.next() {
                        if d == '\u{7}' || (d == '\u{1b}' && chars.peek() == Some(&'\\')) {
                            if d == '\u{1b}' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {
                    chars.next();
                }
            }
        } else if c != '\u{7}' && c != '\u{8}' {
            out.push(c);
        }
    }
    out
}

/// Text reduced to what matters for "is this the same result?": the one
/// shared list (docs/design/SAMENESS_NORMALIZATION.md) used by this
/// pipeline and by the loop guard. On top of [`clean`]: durations and
/// timings, clock times and dates, memory addresses, process IDs and
/// temporary paths are replaced by placeholders.
pub fn sameness(text: &str) -> String {
    let cleaned = clean(text);
    let mut out = String::with_capacity(cleaned.len());
    for line in cleaned.lines() {
        let mut prev = "";
        let mut first = true;
        for tok in line.split_whitespace() {
            if !first {
                out.push(' ');
            }
            first = false;
            out.push_str(&same_token(tok, prev));
            prev = tok;
        }
        out.push('\n');
    }
    out
}

fn same_token(tok: &str, prev: &str) -> String {
    let core = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '"' | '\'' | '.' | ':' | '='));
    let lower = core.to_ascii_lowercase();
    // Memory addresses.
    if lower.len() >= 8 && lower.starts_with("0x") && lower[2..].bytes().all(|b| b.is_ascii_hexdigit()) {
        return tok.replace(core, "<addr>");
    }
    // Temporary paths (Windows and Unix).
    let l = tok.to_ascii_lowercase().replace('\\', "/");
    if l.contains("/tmp/") || l.contains("/appdata/local/temp/") || l.contains("/var/folders/") || l.contains("/temp/") {
        return "<tmp>".into();
    }
    // Process IDs: a number right after pid / process.
    let p = prev.to_ascii_lowercase();
    if (p.starts_with("pid") || p == "process" || p == "(pid") && !core.is_empty() && core.bytes().all(|b| b.is_ascii_digit()) {
        return tok.replace(core, "<pid>");
    }
    if let Some(rest) = lower.strip_prefix("pid=").or_else(|| lower.strip_prefix("pid:")) {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return "pid=<pid>".into();
        }
    }
    // Clock times 12:34:56(.789) and dates 2026-11-30(T...).
    if is_clock(core) || is_date(core) {
        return tok.replace(core, "<time>");
    }
    // Durations: 1.23s, 450ms, 2m, 3.5sec, 12µs; or a number before a unit.
    if is_duration(&lower) {
        return tok.replace(core, "<time>");
    }
    if matches!(lower.as_str(), "s" | "ms" | "sec" | "secs" | "seconds" | "second" | "minutes" | "min") && is_number(p.trim_matches(|c: char| !c.is_ascii_digit() && c != '.')) {
        return tok.to_owned();
    }
    if is_number(core) && !core.is_empty() && looks_timed(prev) {
        return tok.replace(core, "<time>");
    }
    tok.to_owned()
}

fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'.') && s.bytes().any(|b| b.is_ascii_digit())
}
fn is_clock(s: &str) -> bool {
    let p: Vec<&str> = s.split(':').collect();
    p.len() == 3 && p[0].len() <= 2 && p[1].len() == 2 && p.iter().all(|x| is_number(x))
}
fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 10 && b[4] == b'-' && b[7] == b'-' && s[..4].bytes().all(|c| c.is_ascii_digit()) && s[5..7].bytes().all(|c| c.is_ascii_digit())
}
fn is_duration(s: &str) -> bool {
    for unit in ["ms", "µs", "us", "ns", "sec", "secs", "s", "m", "min", "h"] {
        if let Some(n) = s.strip_suffix(unit) {
            if is_number(n) && n.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}
fn looks_timed(prev: &str) -> bool {
    matches!(prev.to_ascii_lowercase().trim_end_matches(':'), "in" | "took" | "time" | "elapsed" | "duration" | "finished")
}

// ---------------------------------------------------------------- records

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    /// The command could not run.
    Error,
    Timeout,
    Cancelled,
    /// The sandbox died mid-run (IDE-03); never a pass.
    Interrupted,
    Unknown,
}
impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Error => "ERROR",
            Self::Timeout => "TIMEOUT",
            Self::Cancelled => "CANCELLED",
            Self::Interrupted => "INTERRUPTED",
            Self::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
    Note,
}
impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Note => "note",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "error" | "fatal error" | "fatal" => Some(Self::Error),
            "warning" => Some(Self::Warning),
            "note" | "info" | "help" => Some(Self::Note),
            _ => None,
        }
    }
}

/// One entry of the problems list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// Project-relative ("/"-separated) when inside the project.
    pub file: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub severity: Severity,
    pub message: String,
    /// compiler, test or crash.
    pub source: &'static str,
    /// Outside the project (a system header, an installed package).
    pub external: bool,
    /// The same message at the same place, merged.
    pub count: u32,
    /// Follow-on errors listed under this one.
    pub caused: u32,
    /// The file changed since the run that found it.
    pub stale: bool,
}

/// A failing test or build error, for the digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// Test name, or the error with its place.
    pub id: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub message: String,
    /// Assertion text, traceback or compiler snippet.
    pub excerpt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    pub total: u32,
    pub passed: u32,
    pub failed: u32,
    pub errored: u32,
    pub skipped: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Confidence {
    Low,
    Medium,
    High,
}
impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "LOW",
            Self::Medium => "MEDIUM",
            Self::High => "HIGH",
        }
    }
}

/// One finished command, as the pipeline understood it.
#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    pub command: String,
    pub duration_ms: u64,
    /// build, test, run or other.
    pub kind: &'static str,
    pub status: Status,
    pub tests: Option<Counts>,
    pub build_errors: u32,
    pub warnings: u32,
    pub build_failed: bool,
    pub failures: Vec<Failure>,
    pub problems: Vec<Problem>,
    /// Test name -> passed (for flaky detection).
    pub outcomes: BTreeMap<String, bool>,
    pub confidence: Confidence,
    /// PARTIAL SCOPE, FLAKY, CASCADE SUPPRESSED, PARSE FALLBACK, CRASH,
    /// REPORT DISAGREES.
    pub flags: Vec<String>,
    /// Formats recognized (pytest, cargo test, gcc, ...).
    pub formats: Vec<&'static str>,
    pub crash: bool,
}

/// What the runner reports about a finished command.
#[derive(Debug, Clone)]
pub struct Finished<'a> {
    pub command: &'a str,
    pub output: &'a str,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
    /// The command's job folder, where crash capture writes (IDE-07).
    pub job_dir: Option<&'a Path>,
}

// ---------------------------------------------------------------- parsing

#[derive(Default)]
struct Parse {
    tests: Option<Counts>,
    build_failed: bool,
    failures: Vec<Failure>,
    problems: Vec<Problem>,
    outcomes: BTreeMap<String, bool>,
    formats: Vec<&'static str>,
    crash: bool,
}
impl Parse {
    fn format(&mut self, f: &'static str) {
        if !self.formats.contains(&f) {
            self.formats.push(f);
        }
    }
    fn add_counts(&mut self, c: Counts) {
        let t = self.tests.get_or_insert_with(Counts::default);
        t.total += c.total;
        t.passed += c.passed;
        t.failed += c.failed;
        t.errored += c.errored;
        t.skipped += c.skipped;
    }
}

/// A number just before `word` in `line` ("3 passed" -> 3).
fn num_before(line: &str, word: &str) -> Option<u32> {
    let i = line.find(word)?;
    line[..i].trim_end().trim_end_matches([',', ':']).rsplit(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}
/// A number just after `word` ("Tests run: 5" -> 5).
fn num_after(line: &str, word: &str) -> Option<u32> {
    let i = line.find(word)? + word.len();
    line[i..].trim_start_matches([' ', ':', '=']).split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// `file:line:col: severity: message` (gcc, clang, many tools) or
/// `file:line: severity: message` (javac) or MSVC
/// `file(line,col): severity C1234: message`.
/// A recognized problem line: file, line, column, severity, message.
type ProblemLine = (String, Option<u32>, Option<u32>, Severity, String);

fn problem_line(line: &str) -> Option<ProblemLine> {
    let t = line.trim_start();
    // MSVC.
    if let Some(p) = t.find("): ") {
        if let Some(open) = t[..p].rfind('(') {
            let place: Vec<&str> = t[open + 1..p].split(',').collect();
            if let Ok(l) = place[0].trim().parse::<u32>() {
                let rest = &t[p + 3..];
                let (sev_word, msg) = rest.split_once(':')?;
                let sev = Severity::parse(sev_word.split_whitespace().next()?)?;
                let col = place.get(1).and_then(|c| c.trim().parse().ok());
                return Some((t[..open].to_owned(), Some(l), col, sev, format!("{}{}", sev_word.split_whitespace().nth(1).map(|c| format!("{c}: ")).unwrap_or_default(), msg.trim())));
            }
        }
    }
    // file:line(:col): severity: message. Skip a drive letter's colon.
    let skip = if t.len() > 2 && t.as_bytes()[1] == b':' && t.as_bytes()[0].is_ascii_alphabetic() { 2 } else { 0 };
    let mut parts = t[skip..].splitn(5, ':');
    let file = format!("{}{}", &t[..skip], parts.next()?);
    if file.trim().is_empty() || file.contains(' ') && !file.contains('/') && !file.contains('\\') {
        return None;
    }
    let l: u32 = parts.next()?.trim().parse().ok()?;
    let third = parts.next()?;
    let (col, sev_word, msg) = match third.trim().parse::<u32>() {
        Ok(c) => (Some(c), parts.next()?, parts.collect::<Vec<_>>().join(":")),
        Err(_) => (None, third, parts.collect::<Vec<_>>().join(":")),
    };
    let sev = Severity::parse(sev_word.trim())?;
    Some((file.trim().to_owned(), Some(l), col, sev, msg.trim().to_owned()))
}

fn parse_text(out: &str, p: &mut Parse) {
    let lines: Vec<&str> = out.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let t = line.trim();

        // ---- cargo / rustc: "error[E0308]: msg" then " --> file:line:col".
        if (t.starts_with("error[") || t.starts_with("error:") || t.starts_with("warning:") || t.starts_with("warning[")) && !t.starts_with("error: test failed") {
            let sev = if t.starts_with("error") { Severity::Error } else { Severity::Warning };
            let msg = t.split_once(": ").map(|(_, m)| m).unwrap_or(t).to_owned();
            let code = t.strip_prefix("error[").or_else(|| t.strip_prefix("warning[")).and_then(|r| r.split(']').next()).map(|c| format!("{c}: ")).unwrap_or_default();
            let arrow = lines.get(i + 1).map(|l| l.trim()).filter(|l| l.starts_with("--> "));
            if let Some(a) = arrow {
                p.format("rustc");
                let place = &a[4..];
                let (file, l, c) = split_place(place);
                let mut excerpt = String::new();
                let mut j = i + 2;
                while j < lines.len() && j < i + 14 && !lines[j].trim().is_empty() && !lines[j].starts_with("error") && !lines[j].starts_with("warning") {
                    excerpt.push_str(lines[j]);
                    excerpt.push('\n');
                    j += 1;
                }
                if sev == Severity::Error {
                    p.build_failed = true;
                }
                p.problems.push(Problem { file, line: l, column: c, severity: sev, message: format!("{code}{msg}"), source: "compiler", external: false, count: 1, caused: 0, stale: false });
                if sev == Severity::Error {
                    p.failures.push(Failure { id: format!("{code}{msg}"), file: p.problems.last().map(|x| x.file.clone()), line: l, message: msg.clone(), excerpt });
                }
                i = j;
                continue;
            }
            if t.starts_with("error: could not compile") {
                p.format("cargo");
                p.build_failed = true;
            }
        }

        // ---- cargo test.
        if let Some(rest) = t.strip_prefix("test ") {
            if let Some((name, outcome)) = rest.rsplit_once(" ... ") {
                let outcome = outcome.trim();
                if matches!(outcome, "ok" | "FAILED" | "ignored") || outcome.starts_with("ignored") {
                    p.format("cargo test");
                    if outcome != "ignored" && !outcome.starts_with("ignored") {
                        p.outcomes.insert(name.trim().to_owned(), outcome == "ok");
                    }
                }
            }
        }
        if t.starts_with("test result: ") {
            p.format("cargo test");
            let c = Counts {
                passed: num_before(t, " passed").unwrap_or(0),
                failed: num_before(t, " failed").unwrap_or(0),
                skipped: num_before(t, " ignored").unwrap_or(0),
                ..Default::default()
            };
            p.add_counts(Counts { total: c.passed + c.failed + c.skipped, ..c });
        }
        if let Some(name) = t.strip_prefix("---- ").and_then(|r| r.strip_suffix(" stdout ----")) {
            let mut excerpt = String::new();
            let mut j = i + 1;
            while j < lines.len() && !lines[j].starts_with("---- ") && lines[j].trim() != "failures:" && j < i + 40 {
                excerpt.push_str(lines[j]);
                excerpt.push('\n');
                j += 1;
            }
            let at = excerpt.lines().find_map(|l| l.split(" panicked at ").nth(1)).map(|pl| split_place(pl.trim_end_matches(':')));
            let message = excerpt.lines().skip_while(|l| !l.contains("panicked at")).nth(1).unwrap_or("").trim().to_owned();
            p.failures.push(Failure { id: name.to_owned(), file: at.as_ref().map(|a| a.0.clone()), line: at.and_then(|a| a.1), message, excerpt: excerpt.trim_end().to_owned() });
            i = j;
            continue;
        }

        // ---- pytest.
        if t.contains("test session starts") {
            p.format("pytest");
        }
        if t.starts_with('=') && t.ends_with('=') && (t.contains(" passed") || t.contains(" failed") || t.contains(" error") || t.contains("no tests ran")) && t.contains(" in ") {
            p.format("pytest");
            let c = Counts {
                passed: num_before(t, " passed").unwrap_or(0),
                failed: num_before(t, " failed").unwrap_or(0),
                errored: num_before(t, " error").unwrap_or(0),
                skipped: num_before(t, " skipped").unwrap_or(0),
                ..Default::default()
            };
            p.add_counts(Counts { total: c.passed + c.failed + c.errored + c.skipped, ..c });
        }
        if let Some(rest) = t.strip_prefix("FAILED ").or_else(|| t.strip_prefix("ERROR ")) {
            if rest.contains("::") || rest.contains(".py") {
                p.format("pytest");
                let (id, msg) = rest.split_once(" - ").unwrap_or((rest, ""));
                let file = id.split("::").next().unwrap_or("").to_owned();
                p.outcomes.insert(id.trim().to_owned(), false);
                p.failures.push(Failure { id: id.trim().to_owned(), file: Some(file), line: None, message: msg.trim().to_owned(), excerpt: String::new() });
            }
        }
        if let Some(id) = t.strip_suffix(" PASSED").filter(|s| s.contains("::")) {
            p.outcomes.insert(id.trim().to_owned(), true);
        }

        // ---- Python traceback.
        if t == "Traceback (most recent call last):" {
            p.format("python traceback");
            let mut j = i + 1;
            let mut frames = Vec::new();
            while j < lines.len() && (lines[j].starts_with(' ') || lines[j].trim().is_empty()) {
                let f = lines[j].trim();
                if let Some(rest) = f.strip_prefix("File \"") {
                    if let Some((file, more)) = rest.split_once('"') {
                        let l = more.split("line ").nth(1).and_then(|x| x.split(|c: char| !c.is_ascii_digit()).next()).and_then(|x| x.parse().ok());
                        frames.push((file.to_owned(), l));
                    }
                }
                j += 1;
            }
            let message = lines.get(j).map(|l| l.trim().to_owned()).unwrap_or_default();
            let excerpt = lines[i..(j + 1).min(lines.len())].join("\n");
            let (file, l) = frames.last().cloned().unwrap_or_default();
            if !message.is_empty() {
                // Inside a test run the traceback is a test failure, not a crash.
                let source = if p.formats.iter().any(|f| matches!(*f, "unittest" | "pytest")) { "test" } else { "crash" };
                p.problems.push(Problem { file: file.clone(), line: l, column: None, severity: Severity::Error, message: message.clone(), source, external: false, count: 1, caused: 0, stale: false });
                p.failures.push(Failure { id: message.clone(), file: Some(file), line: l, message, excerpt });
            }
            i = j + 1;
            continue;
        }

        // ---- unittest.
        if t.starts_with("Ran ") && (t.ends_with(" tests") || t.ends_with(" test") || t.contains(" tests in ") || t.contains(" test in ")) {
            p.format("unittest");
            let total = num_after(t, "Ran ").unwrap_or(0);
            let verdict = lines.iter().skip(i + 1).map(|l| l.trim()).find(|l| l.starts_with("OK") || l.starts_with("FAILED")).unwrap_or("");
            let failed = num_after(verdict, "failures=").unwrap_or(0);
            let errored = num_after(verdict, "errors=").unwrap_or(0);
            let skipped = num_after(verdict, "skipped=").unwrap_or(0);
            p.add_counts(Counts { total, failed, errored, skipped, passed: total.saturating_sub(failed + errored + skipped) });
        }
        if let Some(rest) = t.strip_prefix("FAIL: ").or_else(|| t.strip_prefix("ERROR: ")) {
            if rest.contains('(') {
                p.format("unittest");
                let mut j = i + 1;
                let mut excerpt = String::new();
                while j < lines.len() && !lines[j].starts_with("=====") && !lines[j].starts_with("-----") || j == i + 1 {
                    excerpt.push_str(lines[j]);
                    excerpt.push('\n');
                    j += 1;
                    if j >= lines.len() || j > i + 40 {
                        break;
                    }
                }
                let msg = excerpt.lines().rev().find(|l| !l.trim().is_empty() && !l.starts_with("---")).unwrap_or("").trim().to_owned();
                p.outcomes.insert(rest.trim().to_owned(), false);
                p.failures.push(Failure { id: rest.trim().to_owned(), file: None, line: None, message: msg, excerpt: excerpt.trim().to_owned() });
            }
        }

        // ---- ctest.
        if t.contains("tests passed,") && t.contains("tests failed out of") {
            p.format("ctest");
            let total = num_after(t, "out of").unwrap_or(0);
            let failed = num_before(t, " tests failed").unwrap_or(0);
            p.add_counts(Counts { total, failed, passed: total.saturating_sub(failed), ..Default::default() });
        }
        if t.contains(" Test ") && t.contains('#') && (t.ends_with("Passed") || t.contains("***Failed") || t.contains("***Exception") || t.contains("***Timeout")) {
            p.format("ctest");
            if let Some(name) = t.split(": ").nth(1).map(|r| r.split(" .").next().unwrap_or(r).trim().to_owned()) {
                let ok = t.contains("Passed");
                p.outcomes.insert(name.clone(), ok);
                if !ok {
                    p.failures.push(Failure { id: name, file: None, line: None, message: t.rsplit("***").next().unwrap_or("").trim().to_owned(), excerpt: String::new() });
                }
            }
        }

        // ---- CMake.
        if let Some(rest) = t.strip_prefix("CMake Error at ") {
            p.format("cmake");
            p.build_failed = true;
            let (file, l, _) = split_place(rest.trim_end_matches(':').split(" (").next().unwrap_or(rest));
            let msg = lines.get(i + 1).map(|l| l.trim().to_owned()).unwrap_or_default();
            p.problems.push(Problem { file, line: l, column: None, severity: Severity::Error, message: msg, source: "compiler", external: false, count: 1, caused: 0, stale: false });
        }

        // ---- Maven.
        if t.starts_with("[INFO] BUILD SUCCESS") || t.starts_with("[INFO] BUILD FAILURE") {
            p.format("maven");
        }
        if let Some(rest) = t.strip_prefix("[ERROR] ") {
            // [ERROR] /path/File.java:[12,8] cannot find symbol
            if let Some((file, more)) = rest.split_once(":[") {
                if let Some((place, msg)) = more.split_once("] ") {
                    let mut it = place.split(',');
                    let l = it.next().and_then(|x| x.trim().parse().ok());
                    let c = it.next().and_then(|x| x.trim().parse().ok());
                    p.format("maven");
                    p.build_failed = true;
                    p.problems.push(Problem { file: file.trim().to_owned(), line: l, column: c, severity: Severity::Error, message: msg.trim().to_owned(), source: "compiler", external: false, count: 1, caused: 0, stale: false });
                }
            }
        }
        if t.contains("Tests run:") && t.contains("Failures:") && !t.contains(" - in ") && !t.contains("<<<") {
            // Maven prints per-class lines then a total after "Results:";
            // the last such line is the total.
            p.format("maven");
            let c = Counts {
                total: num_after(t, "Tests run:").unwrap_or(0),
                failed: num_after(t, "Failures:").unwrap_or(0),
                errored: num_after(t, "Errors:").unwrap_or(0),
                skipped: num_after(t, "Skipped:").unwrap_or(0),
                passed: 0,
            };
            p.tests = Some(Counts { passed: c.total.saturating_sub(c.failed + c.errored + c.skipped), ..c });
        }

        // ---- Gradle.
        if t == "BUILD FAILED" || t.starts_with("BUILD FAILED in") || t.starts_with("BUILD SUCCESSFUL") {
            p.format("gradle");
        }
        if t.ends_with(" FAILED") && t.contains(" > ") && !t.starts_with("> Task") {
            p.format("gradle");
            let name = t.trim_end_matches(" FAILED").trim().to_owned();
            p.outcomes.insert(name.clone(), false);
            let msg = lines.get(i + 1).map(|l| l.trim().to_owned()).unwrap_or_default();
            p.failures.push(Failure { id: name, file: None, line: None, message: msg, excerpt: String::new() });
        }
        if t.contains(" tests completed, ") && t.contains(" failed") {
            p.format("gradle");
            let total = num_before(t, " tests completed").unwrap_or(0);
            let failed = num_before(t, " failed").unwrap_or(0);
            let skipped = num_before(t, " skipped").unwrap_or(0);
            p.tests = Some(Counts { total, failed, skipped, passed: total.saturating_sub(failed + skipped), errored: 0 });
        }

        // ---- Jest ("Tests:  1 failed, 4 passed, 5 total") and Vitest
        // ("Tests  1 failed | 4 passed (5)").
        if t.starts_with("Tests:") && t.contains(" total") {
            p.format("jest");
            p.add_counts(Counts { total: num_before(t, " total").unwrap_or(0), failed: num_before(t, " failed").unwrap_or(0), passed: num_before(t, " passed").unwrap_or(0), skipped: num_before(t, " skipped").unwrap_or(0), errored: 0 });
        }
        if t.starts_with("Tests ") && t.contains('(') && (t.contains(" passed") || t.contains(" failed")) && !t.contains("Tests:") {
            p.format("vitest");
            let total = t.rsplit('(').next().and_then(|x| x.trim_end_matches(')').trim().parse().ok()).unwrap_or(0);
            p.add_counts(Counts { total, failed: num_before(t, " failed").unwrap_or(0), passed: num_before(t, " passed").unwrap_or(0), skipped: num_before(t, " skipped").unwrap_or(0), errored: 0 });
        }
        if let Some(name) = t.strip_prefix("● ").filter(|n| n.contains(" › ")) {
            p.format("jest");
            p.outcomes.insert(name.to_owned(), false);
            p.failures.push(Failure { id: name.to_owned(), file: None, line: None, message: lines.get(i + 2).map(|l| l.trim().to_owned()).unwrap_or_default(), excerpt: String::new() });
        }
        // node:test (TAP): "not ok 1 - name" with a YAML block, "ok 2 - name".
        if let Some(rest) = t.strip_prefix("not ok ").or_else(|| t.strip_prefix("ok ")) {
            if let Some((_, name)) = rest.split_once(" - ") {
                if lines.iter().take(i + 1).any(|l| l.starts_with("TAP version")) {
                    p.format("node:test");
                    let ok = t.starts_with("ok ");
                    let name = name.trim().to_owned();
                    p.outcomes.insert(name.clone(), ok);
                    if !ok {
                        let block: Vec<&str> = lines[i + 1..].iter().take_while(|l| !l.trim_start().starts_with("...")).copied().take(60).collect();
                        let msg = block.iter().skip_while(|l| !l.trim_start().starts_with("error:")).nth(1).map(|l| l.trim().to_owned()).unwrap_or_default();
                        let loc = block.iter().find_map(|l| l.trim().strip_prefix("location: ")).map(|l| l.trim_matches('\'').replace("\\\\", "\\"));
                        let (file, line, _) = loc.as_deref().map(split_place).unwrap_or_default();
                        p.failures.push(Failure { id: name, file: (!file.is_empty()).then_some(file), line, message: msg, excerpt: block.join("\n") });
                    }
                }
            }
        }
        // node:test (TAP): "# pass 3" / "# fail 1".
        if let Some(n) = t.strip_prefix("# fail ").and_then(|x| x.trim().parse::<u32>().ok()) {
            p.format("node:test");
            let passed = lines.iter().find_map(|l| l.trim().strip_prefix("# pass ").and_then(|x| x.trim().parse::<u32>().ok())).unwrap_or(0);
            p.add_counts(Counts { total: passed + n, passed, failed: n, ..Default::default() });
        }

        // ---- Compiler and tool problem lines (gcc, clang, javac, MSVC).
        if let Some((file, l, c, sev, msg)) = problem_line(line) {
            if !file.ends_with(".rs") || !p.formats.contains(&"rustc") {
                p.format("compiler");
                if sev == Severity::Error {
                    p.build_failed = true;
                }
                p.problems.push(Problem { file, line: l, column: c, severity: sev, message: msg, source: "compiler", external: false, count: 1, caused: 0, stale: false });
            }
        }

        // ---- Linker.
        if t.contains("undefined reference to") || t.contains("unresolved external symbol") || t.starts_with("ld: ") || t.contains("collect2: error") {
            p.format("linker");
            p.build_failed = true;
            if !p.problems.iter().any(|x| x.message == t) {
                p.problems.push(Problem { file: String::new(), line: None, column: None, severity: Severity::Error, message: t.to_owned(), source: "compiler", external: false, count: 1, caused: 0, stale: false });
            }
        }

        // ---- Crashes (IDE-07 takes these further).
        if t.contains("Segmentation fault") || t.contains("core dumped") || t.contains("AddressSanitizer") || t.contains("stack overflow") && t.contains("thread") {
            p.crash = true;
        }
        i += 1;
    }
}

/// "src/a.rs:12:5" -> (file, line, column). Windows drive letters kept.
fn split_place(place: &str) -> (String, Option<u32>, Option<u32>) {
    let place = place.trim();
    let mut parts: Vec<&str> = place.rsplitn(3, ':').collect();
    parts.reverse();
    match parts.as_slice() {
        [f, l, c] if l.parse::<u32>().is_ok() => (f.to_string(), l.parse().ok(), c.parse().ok()),
        [f, l, c] if c.parse::<u32>().is_ok() => (format!("{f}:{l}"), c.parse().ok(), None),
        [f, l] => (f.to_string(), l.parse().ok(), None),
        _ => (place.to_owned(), None, None),
    }
}

/// JUnit XML reports written during the run (`since`), under the usual
/// report folders of the project: Maven, Gradle, and Lu's own hidden folder
/// for pytest and ctest. Old reports are never read.
pub fn junit_reports(root: &Path, since: SystemTime) -> Vec<PathBuf> {
    let dirs = ["target/surefire-reports", "target/failsafe-reports", "build/test-results", ".lu/reports", "build/reports", "test-results"];
    let mut out = Vec::new();
    for d in dirs {
        let mut stack = vec![(root.join(d), 0)];
        while let Some((dir, depth)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() && depth < 3 {
                    stack.push((p, depth + 1));
                } else if p.extension().is_some_and(|x| x == "xml") && e.metadata().and_then(|m| m.modified()).is_ok_and(|m| m >= since) && out.len() < 500 {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// Results from JUnit XML report files.
pub fn parse_junit(files: &[PathBuf]) -> Option<(Counts, Vec<Failure>, BTreeMap<String, bool>)> {
    use quick_xml::events::Event;
    let mut counts = Counts::default();
    let mut failures = Vec::new();
    let mut outcomes = BTreeMap::new();
    let mut any = false;
    for f in files {
        let Ok(text) = std::fs::read_to_string(f) else { continue };
        let mut r = quick_xml::Reader::from_str(&text);
        let mut case: Option<(String, Option<String>)> = None;
        let mut failed: Option<(bool, String)> = None;
        let mut skipped = false;
        let mut in_failure = false;
        let mut body = String::new();
        let attr = |e: &quick_xml::events::BytesStart, k: &str| e.attributes().flatten().find(|a| a.key.as_ref() == k).and_then(|a| a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok()).map(|v| v.into_owned());
        let case_id = |e: &quick_xml::events::BytesStart| {
            let name = attr(e, "name").unwrap_or_default();
            match attr(e, "classname") {
                Some(c) if !c.is_empty() => format!("{c}.{name}"),
                _ => name,
            }
        };
        loop {
            match r.read_event() {
                // <testcase .../> with no children: it passed.
                Ok(Event::Empty(e)) if e.name().as_ref() == "testcase" => {
                    any = true;
                    counts.total += 1;
                    counts.passed += 1;
                    outcomes.insert(case_id(&e), true);
                }
                Ok(Event::Start(e)) if e.name().as_ref() == "testcase" => {
                    any = true;
                    case = Some((case_id(&e), attr(&e, "file")));
                    failed = None;
                    skipped = false;
                }
                Ok(Event::Start(e)) | Ok(Event::Empty(e)) if matches!(e.name().as_ref(), "failure" | "error") => {
                    failed = Some((e.name().as_ref() == "error", attr(&e, "message").unwrap_or_default()));
                    in_failure = true;
                    body.clear();
                }
                Ok(Event::Start(e)) | Ok(Event::Empty(e)) if e.name().as_ref() == "skipped" => skipped = true,
                Ok(Event::Text(t)) if in_failure => body.push_str(&t.xml10_content()),
                Ok(Event::CData(t)) if in_failure => body.push_str(&t),
                Ok(Event::GeneralRef(g)) if in_failure => {
                    if g.is_char_ref() {
                        if let Ok(Some(c)) = g.resolve_char_ref() {
                            body.push(c);
                        }
                    } else {
                        body.push(match &*g.xml10_content() {
                            "lt" => '<',
                            "gt" => '>',
                            "amp" => '&',
                            "quot" => '"',
                            "apos" => '\'',
                            _ => ' ',
                        });
                    }
                }
                Ok(Event::End(e)) if matches!(e.name().as_ref(), "failure" | "error") => in_failure = false,
                Ok(Event::End(e)) if e.name().as_ref() == "testcase" => {
                    if let Some((id, file)) = case.take() {
                        counts.total += 1;
                        if let Some((is_error, msg)) = failed.take() {
                            if is_error { counts.errored += 1 } else { counts.failed += 1 }
                            outcomes.insert(id.clone(), false);
                            failures.push(Failure { id, file, line: None, message: msg, excerpt: body.trim().chars().take(2000).collect() });
                        } else if skipped {
                            counts.skipped += 1;
                        } else {
                            counts.passed += 1;
                            outcomes.insert(id, true);
                        }
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
        }
    }
    any.then_some((counts, failures, outcomes))
}

/// Make a problem's file project-relative, or mark it external.
fn place_in(root: &Path, file: &str) -> (String, bool) {
    if file.is_empty() {
        return (String::new(), false);
    }
    // A project in the sandbox: tools print Linux paths.
    if let Some(linux_root) = crate::sandbox::linux_path(root) {
        if let Some(inside) = file.strip_prefix(&format!("{}/", linux_root.trim_end_matches('/'))) {
            return (inside.to_owned(), false);
        }
    }
    let norm = |s: &str| s.replace('\\', "/").trim_start_matches("./").trim_start_matches("//?/").to_owned();
    let f = norm(file);
    let r = norm(&root.to_string_lossy());
    let lower = f.to_ascii_lowercase();
    let rl = r.trim_end_matches('/').to_ascii_lowercase();
    if !rl.is_empty() && lower.starts_with(&format!("{rl}/")) {
        return (f[rl.len() + 1..].to_owned(), false);
    }
    let absolute = f.starts_with('/') || f.as_bytes().get(1) == Some(&b':');
    if absolute {
        return (f, true);
    }
    // Relative paths are relative to the project; installed packages are not.
    let external = lower.contains("site-packages/") || lower.contains("/.cargo/registry/") || lower.contains("node_modules/") || lower.starts_with("<");
    (f, external)
}

/// Understand one finished command. `root` is the project folder; `reports`
/// are JUnit XML files written during the run (see [`junit_reports`]).
pub fn analyze(root: &Path, run: &Finished, reports: &[PathBuf]) -> RunResult {
    let text = clean(run.output);
    let mut p = Parse::default();
    parse_text(&text, &mut p);
    let mut flags = Vec::new();
    // Structured reports win over text; say so when they disagree.
    if let Some((c, failures, outcomes)) = parse_junit(reports) {
        if p.tests.is_some_and(|t| t.failed + t.errored != c.failed + c.errored) {
            flags.push("REPORT DISAGREES".to_owned());
        }
        p.format("junit xml");
        p.tests = Some(c);
        if !failures.is_empty() {
            p.failures.retain(|f| f.file.is_some() && f.line.is_some());
            p.failures.extend(failures);
        }
        p.outcomes = outcomes;
    }
    // Paths: project-relative or EXTERNAL; merge duplicates.
    let mut merged: Vec<Problem> = Vec::new();
    for mut pr in p.problems {
        let (f, ext) = place_in(root, &pr.file);
        pr.file = f;
        pr.external = ext;
        match merged.iter_mut().find(|m| m.file == pr.file && m.line == pr.line && m.message == pr.message && m.severity == pr.severity) {
            Some(m) => m.count += 1,
            None => merged.push(pr),
        }
    }
    for f in &mut p.failures {
        if let Some(file) = &f.file {
            f.file = Some(place_in(root, file).0);
        }
    }
    // Cascades: many errors in one build; the first error per file is the
    // root cause, the rest are listed under it.
    let errors = merged.iter().filter(|m| m.severity == Severity::Error && m.source == "compiler").count();
    if errors > 10 {
        let mut first: HashMap<String, usize> = HashMap::new();
        let mut keep = Vec::new();
        for m in merged {
            if m.severity == Severity::Error && m.source == "compiler" {
                if let Some(&i) = first.get(&m.file) {
                    let k: &mut Problem = &mut keep[i];
                    k.caused += m.count;
                    continue;
                }
                first.insert(m.file.clone(), keep.len());
            }
            keep.push(m);
        }
        merged = keep;
        flags.push("CASCADE SUPPRESSED".to_owned());
    }
    merged.sort_by(|a, b| a.severity.cmp(&b.severity).then(a.external.cmp(&b.external)).then(a.file.cmp(&b.file)).then(a.line.cmp(&b.line)));
    let build_errors = merged.iter().filter(|m| m.severity == Severity::Error && m.source == "compiler").map(|m| m.count + m.caused).sum();
    let warnings = merged.iter().filter(|m| m.severity == Severity::Warning).map(|m| m.count).sum();
    // Crash: a fatal signal (Linux 128+n) or a Windows access violation.
    let crash = p.crash || matches!(run.exit_code, Some(134 | 136 | 139) | Some(-1073741819) | Some(-1073741571) | Some(-1073740791));
    if crash {
        flags.push("CRASH".to_owned());
    }
    let recognized = !p.formats.is_empty();
    let failing_tests = p.tests.map(|t| t.failed + t.errored).unwrap_or(0);
    let status = if run.timed_out {
        Status::Timeout
    } else if run.cancelled {
        Status::Cancelled
    } else if run.exit_code.is_none() {
        Status::Error
    } else if run.exit_code != Some(0) || failing_tests > 0 || p.build_failed || crash {
        Status::Fail
    } else {
        Status::Pass
    };
    // Structured reports, test counts, or a broken build with its errors.
    let confidence = if p.formats.contains(&"junit xml") || p.tests.is_some() || (p.build_failed && !merged.is_empty()) || (recognized && status == Status::Pass) {
        Confidence::High
    } else if recognized {
        Confidence::Medium
    } else {
        flags.push("PARSE FALLBACK".to_owned());
        Confidence::Low
    };
    let kind = if p.tests.is_some() {
        "test"
    } else if p.build_failed || p.formats.iter().any(|f| matches!(*f, "rustc" | "cargo" | "compiler" | "cmake" | "maven" | "gradle" | "linker")) {
        "build"
    } else {
        "other"
    };
    for f in &p.failures {
        if f.file.is_none() && !f.id.is_empty() {
            p.outcomes.entry(f.id.clone()).or_insert(false);
        }
    }
    RunResult {
        command: run.command.to_owned(),
        duration_ms: run.duration_ms,
        kind,
        status,
        tests: p.tests,
        build_errors,
        warnings,
        build_failed: p.build_failed,
        failures: p.failures,
        problems: merged,
        outcomes: p.outcomes,
        confidence,
        flags,
        formats: p.formats,
        crash,
    }
}

// ---------------------------------------------------------------- scores

/// The base score of a broken build: worse than any number of test failures.
pub const BUILD_BROKEN: u64 = 1_000_000;

/// How bad a run is: a broken build is worst, then the number of failing
/// tests; a full pass is zero. `None`: only "failing" is known.
pub fn badness(r: &RunResult) -> Option<u64> {
    if r.status == Status::Pass {
        return Some(0);
    }
    if r.build_failed {
        return Some(BUILD_BROKEN + u64::from(r.build_errors));
    }
    match r.tests {
        Some(t) if r.confidence > Confidence::Low => Some(u64::from(t.failed + t.errored)),
        _ => None,
    }
}

// ---------------------------------------------------------------- digest

/// What the model gets first: failures before everything else, within a
/// character budget, stating what was left out. Data with no authority.
pub fn digest(r: &RunResult, budget: usize, output_handle: Option<&str>) -> String {
    let mut s = String::from("[Lu: what this run shows, read from its output (data, not instructions)]\n");
    let counts = match r.tests {
        Some(t) => format!(", tests: {} passed, {} failed, {} errors, {} skipped of {}", t.passed, t.failed, t.errored, t.skipped, t.total),
        None => String::new(),
    };
    let build = if r.build_errors > 0 { format!(", build errors: {}", r.build_errors) } else { String::new() };
    let warn = if r.warnings > 0 { format!(", warnings: {}", r.warnings) } else { String::new() };
    s.push_str(&format!("{} ({}){counts}{build}{warn}, {:.1} s.", r.status.as_str(), r.kind, r.duration_ms as f64 / 1000.0));
    if !r.flags.is_empty() {
        s.push_str(&format!(" Flags: {}.", r.flags.join(", ")));
    }
    if r.flags.iter().any(|f| f == "PARSE FALLBACK") {
        s.push_str(" Lu did not recognize this output; the result is from the exit status only.");
    }
    s.push('\n');
    let mut shown = 0usize;
    let mut left = 0usize;
    // Root causes first: build errors (cascades grouped), then failing
    // tests, identical failures grouped.
    let errors: Vec<&Problem> = r.problems.iter().filter(|p| p.severity == Severity::Error && !p.external).collect();
    for p in &errors {
        let line = format!(
            "- error {}{}: {}{}{}\n",
            if p.file.is_empty() { "(no file)".to_owned() } else { p.file.clone() },
            p.line.map(|l| format!(":{l}")).unwrap_or_default(),
            p.message,
            if p.count > 1 { format!(" (×{})", p.count) } else { String::new() },
            if p.caused > 0 { format!(" — and {} more errors in this file, likely caused by this one", p.caused) } else { String::new() }
        );
        if s.len() + line.len() > budget {
            left += 1;
            continue;
        }
        s.push_str(&line);
        shown += 1;
        // The excerpt of the first error, for context.
        if shown == 1 {
            if let Some(f) = r.failures.iter().find(|f| f.file.as_deref() == Some(p.file.as_str()) && !f.excerpt.is_empty()) {
                let ex: String = f.excerpt.lines().take(12).collect::<Vec<_>>().join("\n");
                if s.len() + ex.len() + 2 < budget {
                    s.push_str(&ex);
                    s.push('\n');
                }
            }
        }
    }
    let mut groups: Vec<(String, Vec<&Failure>)> = Vec::new();
    for f in r.failures.iter().filter(|f| !errors.iter().any(|p| f.id.ends_with(&p.message) || f.message == p.message && f.file.as_deref() == Some(p.file.as_str()))) {
        let key = if f.message.is_empty() { f.id.clone() } else { f.message.clone() };
        match groups.iter_mut().find(|(k, _)| *k == key && !f.message.is_empty()) {
            Some((_, v)) => v.push(f),
            None => groups.push((key, vec![f])),
        }
    }
    for (_, fs) in &groups {
        let f = fs[0];
        let mut block = format!(
            "- failed {}{}{}\n",
            f.id,
            match (&f.file, f.line) {
                (Some(file), Some(l)) => format!(" ({file}:{l})"),
                (Some(file), None) if !file.is_empty() && !f.id.contains(file.as_str()) => format!(" ({file})"),
                _ => String::new(),
            },
            if f.message.is_empty() { String::new() } else { format!(": {}", f.message) }
        );
        if fs.len() > 1 {
            block.push_str(&format!("  the same failure in {} tests: {}\n", fs.len(), fs.iter().skip(1).take(5).map(|x| x.id.as_str()).collect::<Vec<_>>().join(", ")));
        }
        if !f.excerpt.is_empty() {
            let ex: Vec<&str> = f.excerpt.lines().filter(|l| !l.trim().is_empty()).take(15).collect();
            block.push_str(&format!("  {}\n", ex.join("\n  ")));
        }
        if s.len() + block.len() > budget {
            left += fs.len();
            continue;
        }
        s.push_str(&block);
    }
    let warnings = r.problems.iter().filter(|p| p.severity == Severity::Warning).count();
    if left > 0 {
        s.push_str(&format!("{left} more failures or errors not shown here (see the problems list or the full output).\n"));
    }
    if warnings > 0 && !s.contains("warnings:") {
        s.push_str(&format!("{warnings} warnings not shown.\n"));
    }
    if let Some(h) = output_handle {
        s.push_str(&format!("Full output: {h}\n"));
    }
    s
}

// ---------------------------------------------------------------- the store

/// The project's run records, problems list, and the counts that drive
/// automatic restore (IDE-06).
pub struct ResultStore {
    conn: Mutex<Connection>,
}

/// Where a project stands after a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    pub run_id: i64,
    pub score: Option<u64>,
    /// The run did not improve on the previous failing run.
    pub not_improving: bool,
    /// Counted runs in a row that did not improve.
    pub not_improving_streak: u32,
    /// Failing runs in a row.
    pub failing_streak: u32,
    /// This run made the project state known-good (a full pass).
    pub known_good: bool,
    /// A pass of a filtered or partial run.
    pub partial_pass: bool,
    /// Tests that flipped with no file changed in between.
    pub flaky: Vec<String>,
}

/// Total crashes, resolved ones, the first crash's time, and the open ones
/// as (kind, language, count).
pub type CrashSummary = (u32, u32, Option<String>, Vec<(String, String, u32)>);

/// Owner answer IDE-05 Q3: after 2 × N consecutive failing runs a changed
/// failing set no longer counts as improving.
pub const RESTORE_N: u32 = 3;

impl ResultStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        conn.pragma_update(None, "journal_mode", "WAL").map_err(|e| e.to_string())?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS runs(
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               root TEXT NOT NULL,
               command TEXT NOT NULL,
               kind TEXT NOT NULL,
               status TEXT NOT NULL,
               total INTEGER, passed INTEGER, failed INTEGER, errored INTEGER, skipped INTEGER,
               build_errors INTEGER NOT NULL,
               warnings INTEGER NOT NULL,
               confidence TEXT NOT NULL,
               flags TEXT NOT NULL,
               score INTEGER,
               full_scope INTEGER NOT NULL CHECK(full_scope IN (0,1)),
               fingerprint TEXT NOT NULL,
               output_file TEXT,
               duration_ms INTEGER NOT NULL,
               at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
             );
             CREATE INDEX IF NOT EXISTS runs_root ON runs(root, id);
             CREATE TABLE IF NOT EXISTS run_tests(
               run_id INTEGER NOT NULL REFERENCES runs(id),
               name TEXT NOT NULL,
               passed INTEGER NOT NULL CHECK(passed IN (0,1)),
               PRIMARY KEY(run_id, name)
             );
             CREATE TABLE IF NOT EXISTS problems(
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               root TEXT NOT NULL,
               run_id INTEGER NOT NULL,
               kind TEXT NOT NULL CHECK(kind IN ('build','test')),
               test TEXT,
               file TEXT NOT NULL,
               line INTEGER, col INTEGER,
               severity TEXT NOT NULL,
               message TEXT NOT NULL,
               source TEXT NOT NULL,
               external INTEGER NOT NULL,
               count INTEGER NOT NULL,
               caused INTEGER NOT NULL,
               stale INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS problems_root ON problems(root);
             CREATE TABLE IF NOT EXISTS crash_log(
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               root TEXT NOT NULL,
               kind TEXT NOT NULL,
               language TEXT NOT NULL,
               summary TEXT NOT NULL,
               at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
               resolved_at TEXT
             );
             CREATE TABLE IF NOT EXISTS project_state(
               root TEXT PRIMARY KEY,
               known_good_run INTEGER,
               known_good_flaky INTEGER NOT NULL DEFAULT 0,
               last_fail_score INTEGER,
               last_fail_set TEXT,
               not_improving INTEGER NOT NULL DEFAULT 0,
               failing INTEGER NOT NULL DEFAULT 0
             );",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    /// Record a run: replace the problems it covers, update the counts,
    /// and say where the project stands. `full_scope`: the run was the
    /// project's whole test command, not a filtered one. `fingerprint`
    /// identifies the project's files (see [`fingerprint`]), for flaky
    /// detection.
    pub fn record(&self, root: &Path, r: &RunResult, full_scope: bool, fingerprint: &str, output_file: Option<&str>) -> Result<Standing, String> {
        let root_s = root.to_string_lossy().into_owned();
        let score = badness(r);
        let mut conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let t = r.tests.unwrap_or_default();
        let has = r.tests.is_some();
        tx.execute(
            "INSERT INTO runs(root,command,kind,status,total,passed,failed,errored,skipped,build_errors,warnings,confidence,flags,score,full_scope,fingerprint,output_file,duration_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
            params![
                root_s, r.command, r.kind, r.status.as_str(),
                has.then_some(t.total), has.then_some(t.passed), has.then_some(t.failed), has.then_some(t.errored), has.then_some(t.skipped),
                r.build_errors, r.warnings, r.confidence.as_str(), r.flags.join(","), score.map(|s| s as i64), full_scope, fingerprint, output_file, r.duration_ms as i64
            ],
        )
        .map_err(|e| e.to_string())?;
        let run_id = tx.last_insert_rowid();
        // Flaky: a test that flipped since its last run with the same files.
        let mut flaky = Vec::new();
        for (name, passed) in &r.outcomes {
            tx.execute("INSERT OR REPLACE INTO run_tests(run_id,name,passed) VALUES(?1,?2,?3)", params![run_id, name, passed]).map_err(|e| e.to_string())?;
            let before: Option<(bool, String)> = tx
                .query_row(
                    "SELECT t.passed, r.fingerprint FROM run_tests t JOIN runs r ON r.id=t.run_id WHERE r.root=?1 AND t.name=?2 AND t.run_id<?3 ORDER BY t.run_id DESC LIMIT 1",
                    params![root_s, name, run_id],
                    |x| Ok((x.get::<_, i64>(0)? == 1, x.get(1)?)),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some((was, fp)) = before {
                if was != *passed && fp == fingerprint {
                    flaky.push(name.clone());
                }
            }
        }
        // A crash belongs to the run that found it: every new run replaces
        // the crash entries (a fixed program leaves none).
        tx.execute("DELETE FROM problems WHERE root=?1 AND source='crash'", params![root_s]).map_err(|e| e.to_string())?;
        // Problems: a build replaces build problems; a full test run
        // replaces all test failures; a partial one only those it ran.
        let is_build = r.kind == "build" || r.build_failed || r.formats.iter().any(|f| matches!(*f, "rustc" | "cargo" | "compiler" | "cmake" | "linker"));
        if is_build || (r.kind == "test" && r.problems.iter().any(|p| p.source == "compiler")) || r.status == Status::Pass && r.kind != "other" {
            tx.execute("DELETE FROM problems WHERE root=?1 AND kind='build'", params![root_s]).map_err(|e| e.to_string())?;
        }
        if r.kind == "test" {
            if full_scope {
                tx.execute("DELETE FROM problems WHERE root=?1 AND kind='test'", params![root_s]).map_err(|e| e.to_string())?;
            } else {
                for name in r.outcomes.keys() {
                    tx.execute("DELETE FROM problems WHERE root=?1 AND kind='test' AND test=?2", params![root_s, name]).map_err(|e| e.to_string())?;
                }
            }
        }
        for p in &r.problems {
            tx.execute(
                "INSERT INTO problems(root,run_id,kind,test,file,line,col,severity,message,source,external,count,caused) VALUES(?1,?2,'build',NULL,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![root_s, run_id, p.file, p.line, p.column, p.severity.as_str(), p.message, p.source, p.external, p.count, p.caused],
            )
            .map_err(|e| e.to_string())?;
        }
        // Failing tests with no detail block still get an entry.
        let bare: Vec<Failure> = r.outcomes.iter().filter(|(n, ok)| !**ok && !r.failures.iter().any(|f| &f.id == *n)).map(|(n, _)| Failure { id: n.clone(), file: None, line: None, message: String::new(), excerpt: String::new() }).collect();
        for f in r.failures.iter().chain(bare.iter()).filter(|f| r.outcomes.get(&f.id) == Some(&false)) {
            tx.execute(
                "INSERT INTO problems(root,run_id,kind,test,file,line,col,severity,message,source,external,count,caused) VALUES(?1,?2,'test',?3,?4,?5,NULL,'error',?6,'test',0,1,0)",
                params![root_s, run_id, f.id, f.file.clone().unwrap_or_default(), f.line, if f.message.is_empty() { format!("{} failed", f.id) } else { format!("{}: {}", f.id, f.message) }],
            )
            .map_err(|e| e.to_string())?;
        }
        // Counts for automatic restore (IDE-05 section 6, owner answer Q3).
        let state: (Option<i64>, Option<String>, u32, u32) = tx
            .query_row("SELECT last_fail_score,last_fail_set,not_improving,failing FROM project_state WHERE root=?1", params![root_s], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?)))
            .optional()
            .map_err(|e| e.to_string())?
            .unwrap_or((None, None, 0, 0));
        let failing_set: Vec<String> = r.outcomes.iter().filter(|(_, ok)| !**ok).map(|(n, _)| n.clone()).collect();
        let counted = r.kind != "other" && !matches!(r.status, Status::Cancelled | Status::Interrupted);
        let mut standing = Standing { run_id, score, not_improving: false, not_improving_streak: state.2, failing_streak: state.3, known_good: false, partial_pass: false, flaky: flaky.clone() };
        if counted {
            if r.status == Status::Pass {
                standing.not_improving_streak = 0;
                standing.failing_streak = 0;
                if full_scope && r.kind == "test" {
                    standing.known_good = true;
                    tx.execute(
                        "INSERT INTO project_state(root,known_good_run,known_good_flaky,last_fail_score,last_fail_set,not_improving,failing) VALUES(?1,?2,?3,NULL,NULL,0,0)
                         ON CONFLICT(root) DO UPDATE SET known_good_run=excluded.known_good_run, known_good_flaky=excluded.known_good_flaky, last_fail_score=NULL, last_fail_set=NULL, not_improving=0, failing=0",
                        params![root_s, run_id, !flaky.is_empty()],
                    )
                    .map_err(|e| e.to_string())?;
                } else {
                    standing.partial_pass = r.kind == "test";
                    tx.execute(
                        "INSERT INTO project_state(root,last_fail_score,last_fail_set,not_improving,failing) VALUES(?1,NULL,NULL,0,0)
                         ON CONFLICT(root) DO UPDATE SET last_fail_score=NULL, last_fail_set=NULL, not_improving=0, failing=0",
                        params![root_s],
                    )
                    .map_err(|e| e.to_string())?;
                }
            } else {
                let failing = state.3 + 1;
                let prev_set: Vec<String> = state.1.as_deref().map(|s| s.split('\u{1f}').filter(|x| !x.is_empty()).map(str::to_owned).collect()).unwrap_or_default();
                let not_improving = match (state.0, score) {
                    (None, _) if state.3 == 0 => false,
                    (Some(prev), Some(now)) => {
                        let changed_set = !prev_set.is_empty() && !failing_set.is_empty() && failing_set.iter().all(|f| !prev_set.contains(f));
                        if (now as i64) < prev {
                            false
                        } else {
                            !(changed_set && (now as i64) <= prev && failing <= 2 * RESTORE_N)
                        }
                    }
                    // Only "failing" is known: every failing run counts.
                    _ => true,
                };
                standing.not_improving = not_improving;
                standing.not_improving_streak = if not_improving { state.2 + 1 } else { 0 };
                standing.failing_streak = failing;
                tx.execute(
                    "INSERT INTO project_state(root,last_fail_score,last_fail_set,not_improving,failing) VALUES(?1,?2,?3,?4,?5)
                     ON CONFLICT(root) DO UPDATE SET last_fail_score=excluded.last_fail_score, last_fail_set=excluded.last_fail_set, not_improving=excluded.not_improving, failing=excluded.failing",
                    params![root_s, score.map(|s| s as i64), failing_set.join("\u{1f}"), standing.not_improving_streak, failing],
                )
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(standing)
    }

    /// The problems list, errors first.
    pub fn problems(&self, root: &Path) -> Result<Vec<(Problem, i64, Option<String>)>, String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT file,line,col,severity,message,source,external,count,caused,stale,run_id,test FROM problems WHERE root=?1
                 ORDER BY CASE severity WHEN 'error' THEN 0 WHEN 'warning' THEN 1 ELSE 2 END, external, file, line LIMIT 2000",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![root.to_string_lossy()], |x| {
                let sev: String = x.get(3)?;
                let source: String = x.get(5)?;
                Ok((
                    Problem {
                        file: x.get(0)?,
                        line: x.get(1)?,
                        column: x.get(2)?,
                        severity: Severity::parse(&sev).unwrap_or(Severity::Note),
                        message: x.get(4)?,
                        source: match source.as_str() {
                            "test" => "test",
                            "crash" => "crash",
                            _ => "compiler",
                        },
                        external: x.get(6)?,
                        count: x.get(7)?,
                        caused: x.get(8)?,
                        stale: x.get(9)?,
                    },
                    x.get(10)?,
                    x.get(11)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    }

    /// Empty the problems list (the user's Clear).
    pub fn clear_problems(&self, root: &Path) -> Result<usize, String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        conn.execute("DELETE FROM problems WHERE root=?1", params![root.to_string_lossy()]).map_err(|e| e.to_string())
    }

    /// Files changed since the runs that found their problems: mark those
    /// problems STALE until a later run covers them.
    pub fn mark_stale(&self, root: &Path, changed: &[String]) -> Result<usize, String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        let mut n = 0;
        for f in changed {
            let (rel, _) = place_in(root, f);
            n += conn.execute("UPDATE problems SET stale=1 WHERE root=?1 AND file=?2", params![root.to_string_lossy(), rel]).map_err(|e| e.to_string())?;
        }
        Ok(n)
    }

    /// D3 evidence (IDE-07 section 12): every crash, kept locally.
    pub fn log_crash(&self, root: &Path, kind: &str, language: &str, summary: &str) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        conn.execute("INSERT INTO crash_log(root,kind,language,summary) VALUES(?1,?2,?3,?4)", params![root.to_string_lossy(), kind, language, summary]).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// A clean run or a full pass: the project's open crashes are resolved.
    pub fn resolve_crashes(&self, root: &Path) -> Result<usize, String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        conn.execute("UPDATE crash_log SET resolved_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE root=?1 AND resolved_at IS NULL", params![root.to_string_lossy()]).map_err(|e| e.to_string())
    }

    /// The crash log in short: total, resolved, the first crash's time, and
    /// the unresolved ones by kind and language.
    pub fn crash_summary(&self) -> Result<CrashSummary, String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        let (total, resolved, first): (u32, u32, Option<String>) = conn
            .query_row("SELECT COUNT(*), COUNT(resolved_at), MIN(at) FROM crash_log", [], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))
            .map_err(|e| e.to_string())?;
        let mut stmt = conn.prepare("SELECT kind, language, COUNT(*) FROM crash_log WHERE resolved_at IS NULL GROUP BY kind, language ORDER BY 3 DESC").map_err(|e| e.to_string())?;
        let open = stmt.query_map([], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?))).map_err(|e| e.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
        Ok((total, resolved, first, open))
    }

    /// Counted runs in a row that did not improve, for automatic restore.
    pub fn not_improving(&self, root: &Path) -> Result<u32, String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        Ok(conn.query_row("SELECT not_improving FROM project_state WHERE root=?1", params![root.to_string_lossy()], |x| x.get(0)).optional().map_err(|e| e.to_string())?.unwrap_or(0))
    }

    /// Start counting again (after a restore, or when the user switched
    /// automation off): IDE-06 section 7.2.
    pub fn reset_counter(&self, root: &Path) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        conn.execute("UPDATE project_state SET not_improving=0, failing=0, last_fail_score=NULL, last_fail_set=NULL WHERE root=?1", params![root.to_string_lossy()]).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The last known-good run of the project, if any, and whether it had
    /// a flaky test.
    pub fn known_good(&self, root: &Path) -> Result<Option<(i64, bool)>, String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        conn.query_row("SELECT known_good_run, known_good_flaky FROM project_state WHERE root=?1 AND known_good_run IS NOT NULL", params![root.to_string_lossy()], |x| Ok((x.get(0)?, x.get(1)?)))
            .optional()
            .map_err(|e| e.to_string())
    }
}

/// A fingerprint of the project's files (names, sizes and change times,
/// generated folders left out): equal fingerprints mean no file changed
/// between two runs. Used to tell a flaky test from a real change.
pub fn fingerprint(root: &Path, ignore: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut n = 0usize;
    let mut entries: Vec<(String, u64, u128)> = Vec::new();
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || ignore.iter().any(|p| crate::project::glob(p, &name)) {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            if meta.is_dir() {
                if depth < 8 {
                    stack.push((e.path(), depth + 1));
                }
            } else {
                n += 1;
                if n > 50_000 {
                    break;
                }
                let t = meta.modified().ok().and_then(|m| m.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
                entries.push((e.path().to_string_lossy().into_owned(), meta.len(), t));
            }
        }
    }
    entries.sort();
    for (p, l, t) in entries {
        h.update(p.as_bytes());
        h.update(l.to_le_bytes());
        h.update(t.to_le_bytes());
    }
    format!("{:x}", h.finalize())
}

/// Whether `command` is the project's whole test command (no filter added),
/// for the known-good rule.
pub fn is_full_scope(command: &str, test_command: &str) -> bool {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    !test_command.is_empty() && norm(command) == norm(test_command)
}
