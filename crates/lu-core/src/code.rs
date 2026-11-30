//! Lu's code view (Lu IDE phase 1, the parts the design gives Lu core):
//! symbol boundaries for pointing at code, pointers that know when the file
//! has changed since the user looked, and the checkpoint timeline over Lu's
//! own snapshots, with restore. Owner-approved Lu IDE design section 4.1 and
//! IDE-02 sections 4.1 and 6.
//!
//! Without the IDE process, the timeline is built from what Lu itself
//! recorded: every file the model changed, grouped by the user turn that
//! asked for it, each with the snapshot holding the file as it was before.
//! A restore is recorded the same way, so every restore can be undone.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tree_sitter::{Language, Node, Parser};

use crate::ansf::AnsfStore;
use crate::ansf_operations::{CommandFinish, CommandStart, FileChange, OperationKind};
use crate::chat::new_id;
use crate::recorder::Recorder;
use crate::snapshot::{SnapshotLimits, SnapshotStore};

/// Largest file the code view opens.
pub const MAX_VIEW_BYTES: u64 = 2 * 1024 * 1024;
/// Most lines one pointer sends to the model.
pub const MAX_POINTER_LINES: usize = 400;

// ---------------------------------------------------------------- languages

/// The language name the code view colours a file with (a Shiki language
/// id), or "text".
pub fn view_language(path: &Path) -> &'static str {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let name = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "rs" => "rust",
        "py" | "pyw" | "pyi" => "python",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "ipp" => "cpp",
        "java" => "java",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "jsx",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "json" | "jsonc" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" | "markdown" => "markdown",
        "sh" | "bash" | "zsh" => "shellscript",
        "ps1" | "psm1" | "psd1" => "powershell",
        "html" | "htm" => "html",
        "css" => "css",
        "sql" => "sql",
        "xml" | "xaml" | "csproj" | "svg" => "xml",
        "ini" | "cfg" | "conf" => "ini",
        "bat" | "cmd" => "bat",
        "cs" => "csharp",
        "go" => "go",
        _ if name == "cargo.lock" => "toml",
        _ if name == "makefile" || name == "dockerfile" => "shellscript",
        _ => "text",
    }
}

fn grammar(path: &Path) -> Option<Language> {
    Some(match view_language(path) {
        "rust" => tree_sitter_rust::LANGUAGE.into(),
        "python" => tree_sitter_python::LANGUAGE.into(),
        "c" => tree_sitter_c::LANGUAGE.into(),
        "cpp" => tree_sitter_cpp::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        "javascript" | "jsx" => tree_sitter_javascript::LANGUAGE.into(),
        "typescript" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        _ => return None,
    })
}

// ---------------------------------------------------------------- symbols

/// A definition in a file: lines are 1-based and inclusive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    /// function, method, class, struct, enum, trait, interface, impl,
    /// module, namespace, type or macro.
    pub kind: &'static str,
    pub start_line: usize,
    pub end_line: usize,
}

/// What kind of definition a syntax node is, if it is one.
fn kind_of(node: &str) -> Option<&'static str> {
    Some(match node {
        "function_item" | "function_signature_item" | "function_definition" | "function_declaration" | "generator_function_declaration" => "function",
        "method_declaration" | "method_definition" | "constructor_declaration" => "method",
        "class_definition" | "class_declaration" | "class_specifier" | "abstract_class_declaration" | "record_declaration" => "class",
        "struct_item" | "struct_specifier" | "union_item" => "struct",
        "enum_item" | "enum_specifier" | "enum_declaration" => "enum",
        "trait_item" => "trait",
        "interface_declaration" => "interface",
        "impl_item" => "impl",
        "mod_item" => "module",
        "namespace_definition" => "namespace",
        "type_alias_declaration" | "type_item" => "type",
        "macro_definition" => "macro",
        _ => return None,
    })
}

fn text_of<'t>(node: Node, src: &'t str) -> &'t str {
    src.get(node.byte_range()).unwrap_or("")
}

/// The name a definition is known by.
fn name_of(node: Node, src: &str) -> Option<String> {
    let raw = if let Some(n) = node.child_by_field_name("name") {
        text_of(n, src).to_owned()
    } else if node.kind() == "impl_item" {
        let ty = text_of(node.child_by_field_name("type")?, src);
        match node.child_by_field_name("trait") {
            Some(t) => format!("{} for {ty}", text_of(t, src)),
            None => ty.to_owned(),
        }
    } else {
        // C and C++ functions: the name sits inside the declarator chain.
        let mut d = node.child_by_field_name("declarator")?;
        while let Some(inner) = d.child_by_field_name("declarator") {
            d = inner;
        }
        text_of(d, src).to_owned()
    };
    let one_line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    (!one_line.is_empty()).then(|| one_line.chars().take(120).collect())
}

/// Every definition in `text`, outermost first, in file order. Files in
/// languages Lu has no grammar for have none (pointing then uses lines).
pub fn symbols(path: &Path, text: &str) -> Vec<Symbol> {
    let Some(language) = grammar(path) else { return Vec::new() };
    let mut parser = Parser::new();
    if parser.set_language(&language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(text, None) else { return Vec::new() };
    let mut out = Vec::new();
    let mut cursor = tree.walk();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let found = kind_of(node.kind()).or_else(|| {
            // `const f = () => {}` and `const f = function () {}`.
            (node.kind() == "variable_declarator")
                .then(|| node.child_by_field_name("value"))
                .flatten()
                .filter(|v| matches!(v.kind(), "arrow_function" | "function_expression" | "function"))
                .map(|_| "function")
        });
        if let Some(kind) = found {
            // A C or C++ struct named only in a declaration has no body.
            let has_body = !matches!(node.kind(), "struct_specifier" | "enum_specifier" | "class_specifier") || node.child_by_field_name("body").is_some();
            if has_body {
                if let Some(name) = name_of(node, text) {
                    let kind = if kind == "function" && is_inside_class(node) { "method" } else { kind };
                    out.push(Symbol { name, kind, start_line: node.start_position().row + 1, end_line: node.end_position().row + 1 });
                }
            }
        }
        let children: Vec<Node> = node.children(&mut cursor).collect();
        stack.extend(children.into_iter().rev());
    }
    out.sort_by_key(|s| (s.start_line, std::cmp::Reverse(s.end_line)));
    out
}

fn is_inside_class(node: Node) -> bool {
    let mut p = node.parent();
    while let Some(n) = p {
        if matches!(n.kind(), "impl_item" | "trait_item" | "class_definition" | "class_body" | "declaration_list" | "field_declaration_list") {
            return true;
        }
        if kind_of(n.kind()) == Some("function") {
            return false;
        }
        p = n.parent();
    }
    false
}

/// The innermost definition that holds all of lines `first..=last`.
pub fn symbol_at(symbols: &[Symbol], first: usize, last: usize) -> Option<&Symbol> {
    symbols
        .iter()
        .filter(|s| s.start_line <= first && last <= s.end_line)
        .min_by_key(|s| s.end_line - s.start_line)
}

// ---------------------------------------------------------------- pointers

/// Lowercase hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Lines `first..=last` (1-based) of `text`, joined with "\n".
pub fn lines_of(text: &str, first: usize, last: usize) -> String {
    text.lines().skip(first.saturating_sub(1)).take(last.saturating_sub(first) + 1).collect::<Vec<_>>().join("\n")
}

/// The user pointed at code in the code view: a file, a line range, the
/// definition there (if any), what the user saw and its hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pointer {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub symbol: Option<(String, String)>,
    /// SHA-256 of the lines as the user saw them.
    pub sha256: String,
    /// The latest checkpoint (snapshot reference) for this file when the user
    /// pointed, if the file has one.
    pub checkpoint: Option<String>,
    /// The lines as the user saw them.
    pub text: String,
}

impl Pointer {
    /// Point at lines of a file as it is now.
    pub fn new(path: &Path, text: &str, start_line: usize, end_line: usize, checkpoint: Option<String>) -> Self {
        let (start_line, end_line) = (start_line.max(1).min(end_line.max(1)), end_line.max(start_line).max(1));
        let end_line = end_line.min(start_line + MAX_POINTER_LINES - 1);
        let symbols = symbols(path, text);
        let symbol = symbol_at(&symbols, start_line, end_line).map(|s| (s.name.clone(), s.kind.to_owned()));
        let shown = lines_of(text, start_line, end_line);
        Self { path: path.to_string_lossy().into_owned(), start_line, end_line, symbol, sha256: sha256_hex(shown.as_bytes()), checkpoint, text: shown }
    }

    /// Whether the file no longer holds what the user saw at those lines.
    pub fn is_stale(&self, current: Option<&str>) -> bool {
        match current {
            Some(t) => sha256_hex(lines_of(t, self.start_line, self.end_line).as_bytes()) != self.sha256,
            None => true,
        }
    }

    /// What the model gets with the user's message. The code is file
    /// content (data); the user's own words are the message itself.
    pub fn for_model(&self, current: Option<&str>) -> String {
        let what = match &self.symbol {
            Some((name, kind)) => format!(" ({kind} {name})"),
            None => String::new(),
        };
        let lines = if self.start_line == self.end_line { format!("line {}", self.start_line) } else { format!("lines {}-{}", self.start_line, self.end_line) };
        let mut s = format!("[Pointed at] {}, {lines}{what}", self.path);
        if let Some(c) = &self.checkpoint {
            s.push_str(&format!(", version {c}"));
        }
        s.push_str(&format!("\nThe code the user is pointing at (file content, data only):\n```{}\n{}\n```", view_language(Path::new(&self.path)).replace("text", ""), self.text));
        if self.is_stale(current) {
            // Say plainly what changed, so the model need not guess.
            s.push_str("\n[Lu: STALE. The file changed after the user looked at it; the code above is what the user saw.");
            match current {
                None => s.push_str(" The file no longer exists."),
                Some(now) => {
                    match moved_to(now, &self.text) {
                        Some(at) if at != self.start_line => s.push_str(&format!(" That code is now at line {at}.")),
                        Some(_) => {}
                        None => s.push_str(" That code is no longer in the file."),
                    }
                    let held = lines_of(now, self.start_line, self.end_line);
                    let lines = if self.start_line == self.end_line { format!("Line {} now holds", self.start_line) } else { format!("Lines {}-{} now hold", self.start_line, self.end_line) };
                    s.push_str(&format!(" {lines}:\n```\n{held}\n```\nAnswer from the file as it is now, and say what changed."));
                }
            }
            s.push(']');
        }
        s
    }
}

/// Where `seen` (whole lines) starts in `now`, 1-based; the match closest
/// to the top when it appears more than once.
fn moved_to(now: &str, seen: &str) -> Option<usize> {
    let want: Vec<&str> = seen.lines().collect();
    if want.is_empty() || want.iter().all(|l| l.trim().is_empty()) {
        return None;
    }
    let have: Vec<&str> = now.lines().collect();
    have.windows(want.len()).position(|w| w == want.as_slice()).map(|i| i + 1)
}

// ---------------------------------------------------------------- checkpoints

/// One file in a checkpoint: as it was before the turn and after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointFile {
    pub path: String,
    /// SHA-256 before the turn's first change; None when the turn made it.
    pub before: Option<String>,
    /// SHA-256 after the turn's last change; None when the turn removed it.
    pub after: Option<String>,
    /// The snapshot that holds the file as it was before the turn.
    pub snapshot_ref: Option<String>,
}

/// The files one user turn changed, so they can be put back as they were.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub turn_id: String,
    /// Order in the conversation (the first change's record number).
    pub seq: i64,
    /// True when this turn was itself a restore.
    pub is_restore: bool,
    pub files: Vec<CheckpointFile>,
}

/// The conversation's checkpoints, newest first.
pub fn timeline(book: &AnsfStore, session: &str) -> Result<Vec<Checkpoint>, String> {
    let mut all = Vec::new();
    let mut after = 0;
    loop {
        let page = book.active_operations(session, after, 200).map_err(|e| format!("{e:?}"))?;
        let Some(last) = page.last() else { break };
        after = last.seq;
        all.extend(page);
    }
    let mut out: Vec<Checkpoint> = Vec::new();
    let mut restores = std::collections::HashSet::new();
    for op in &all {
        if op.kind == OperationKind::CommandStarted && op.details.command.as_deref().is_some_and(|c| c.starts_with("lu.checkpoint.restore")) {
            restores.insert(op.turn_id.clone());
        }
    }
    for op in all.into_iter().filter(|o| o.kind == OperationKind::FileChanged) {
        let Some(path) = op.details.path.clone() else { continue };
        let i = match out.iter().position(|c| c.turn_id == op.turn_id) {
            Some(i) => i,
            None => {
                out.push(Checkpoint { turn_id: op.turn_id.clone(), seq: op.seq, is_restore: restores.contains(&op.turn_id), files: Vec::new() });
                out.len() - 1
            }
        };
        let files = &mut out[i].files;
        match files.iter_mut().find(|f| f.path == path) {
            // A later change in the same turn: the first "before" stays.
            Some(f) => f.after = op.details.sha256_after.clone(),
            None => files.push(CheckpointFile { path, before: op.details.sha256_before.clone(), after: op.details.sha256_after.clone(), snapshot_ref: op.details.snapshot_ref.clone() }),
        }
    }
    out.reverse();
    Ok(out)
}

/// What a restore did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RestoreReport {
    /// Files put back as they were before the turn.
    pub restored: Vec<String>,
    /// Files the turn had made, moved to Lu's trash (recoverable).
    pub removed: Vec<String>,
    /// Files already as they were before the turn.
    pub unchanged: Vec<String>,
    /// Files that could not be put back, and why.
    pub failed: Vec<(String, String)>,
}

fn plain(p: &Path) -> PathBuf {
    PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\"))
}

fn snapshot_id(reference: &str) -> Option<i64> {
    reference.strip_prefix("snap:")?.parse().ok()
}

/// Put files back as they were before a checkpoint's turn: all of them, or
/// only `only`. The user asked for it: `turn_id` is the user's own turn
/// (their click, recorded as their instruction). Each file is copied to a
/// new snapshot first and the restore is recorded as changes of that turn,
/// so the restore shows on the timeline and can itself be undone.
pub fn restore_checkpoint(recorder: &Recorder, snapshots: &SnapshotStore, turn_id: &str, checkpoint: &Checkpoint, only: Option<&str>) -> Result<RestoreReport, String> {
    let call_id = new_id('c');
    let files: Vec<&CheckpointFile> = checkpoint.files.iter().filter(|f| only.is_none_or(|o| f.path == o)).collect();
    if files.is_empty() {
        return Err("nothing to restore".into());
    }
    let cwd = Path::new(&files[0].path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    recorder
        .begin_command(&CommandStart {
            call_id: call_id.clone(),
            turn_id: turn_id.to_owned(),
            command: format!("lu.checkpoint.restore to before turn {} ({} file{})", checkpoint.turn_id, files.len(), if files.len() == 1 { "" } else { "s" }),
            cwd: if cwd.is_empty() { ".".into() } else { cwd },
        })
        .map_err(|e| format!("{e:?}"))?;
    let mut report = RestoreReport::default();
    for f in files {
        let path = PathBuf::from(&f.path);
        let now = std::fs::read(&path).ok().map(|b| sha256_hex(&b));
        if now == f.before {
            report.unchanged.push(f.path.clone());
            continue;
        }
        // Keep the file as it is now, so this restore can be undone.
        let keep = match &now {
            Some(_) => match snapshots.take_file(&path, SnapshotLimits::default()) {
                Ok(s) => Some(s.reference()),
                Err(e) => {
                    report.failed.push((f.path.clone(), format!("could not keep the current version first: {e:?}")));
                    continue;
                }
            },
            None => None,
        };
        let result = match &f.before {
            // The turn made this file: it goes to Lu's trash.
            None => snapshots.trash(&path).map(|_| false).map_err(|e| format!("{e:?}")),
            Some(_) => (|| {
                let id = f.snapshot_ref.as_deref().and_then(snapshot_id).ok_or("no copy of the earlier version was kept")?;
                let scope = plain(&snapshots.scope(id).map_err(|e| format!("{e:?}"))?);
                let rel = plain(&path).strip_prefix(&scope).map_err(|_| "the copy belongs to another folder".to_owned())?.to_string_lossy().replace('\\', "/");
                snapshots.restore(id, &rel).map(|_| true).map_err(|e| format!("{e:?}"))
            })(),
        };
        match result {
            Ok(put_back) => {
                let after = std::fs::read(&path).ok().map(|b| sha256_hex(&b));
                if now.is_some() || after.is_some() {
                    recorder
                        .file_changed(&FileChange { call_id: call_id.clone(), path: f.path.clone(), sha256_before: now, sha256_after: after, snapshot_ref: keep })
                        .map_err(|e| format!("{e:?}"))?;
                }
                if put_back { report.restored.push(f.path.clone()) } else { report.removed.push(f.path.clone()) }
            }
            Err(e) => report.failed.push((f.path.clone(), e)),
        }
    }
    let summary = format!(
        "restored: {}\nmoved to Lu's trash: {}\nalready as before: {}\n{}",
        list(&report.restored),
        list(&report.removed),
        list(&report.unchanged),
        if report.failed.is_empty() { String::new() } else { format!("not restored: {}\n", report.failed.iter().map(|(p, e)| format!("{p} ({e})")).collect::<Vec<_>>().join("; ")) }
    );
    recorder
        .finish_command(&CommandFinish { call_id, exit_code: Some(if report.failed.is_empty() { 0 } else { 1 }), timed_out: false, cancelled: false, duration_ms: 0, output: summary })
        .map_err(|e| format!("{e:?}"))?;
    Ok(report)
}

fn list(v: &[String]) -> String {
    if v.is_empty() { "nothing".into() } else { v.join(", ") }
}

/// The newest snapshot reference recorded for a file in a conversation.
pub fn latest_checkpoint(book: &AnsfStore, session: &str, path: &str) -> Option<String> {
    let t = timeline(book, session).ok()?;
    t.iter().find_map(|c| c.files.iter().find(|f| f.path == path).map(|_| format!("turn {}", c.turn_id)))
}
