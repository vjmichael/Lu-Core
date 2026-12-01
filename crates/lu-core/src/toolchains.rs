//! The compiler and tool registry (owner request 2026-11-30): which
//! programming languages Lu works with and where their compilers, runtimes
//! and package managers are. Lu fills it from what is installed; the user
//! edits it in the Code window's IDE settings; the model may add a tool it
//! installed or found (register_compiler), marked as added by the model.
//!
//! Every path is checked before it is kept: the program must exist, and
//! Lu runs it once with its version option to record the version. The
//! registry goes to the model as a short note, and project detection uses
//! it to know which tools are installed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension};

/// Who put a row in the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Found on this PC by Lu.
    Detected,
    /// Typed or changed by the user.
    User,
    /// Added by the model with register_compiler.
    Model,
}
impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Detected => "detected",
            Self::User => "user",
            Self::Model => "model",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "user" => Self::User,
            "model" => Self::Model,
            _ => Self::Detected,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    pub id: i64,
    /// Free text: "Python", "Rust", "Zig", ...
    pub language: String,
    /// The tool's name: "python", "cargo", "gcc", ...
    pub name: String,
    /// The full path of the program.
    pub path: String,
    /// The first line its version option printed.
    pub version: String,
    pub source: Source,
}

/// The tools Lu looks for, per language (the v1 languages and the next
/// recipes), with the option that prints their version.
pub const KNOWN: &[(&str, &[(&str, &str)])] = &[
    ("Python", &[("python", "--version"), ("python3", "--version"), ("uv", "--version"), ("pytest", "--version"), ("poetry", "--version")]),
    ("Rust", &[("cargo", "--version"), ("rustc", "--version"), ("rustup", "--version")]),
    ("C and C++", &[("gcc", "--version"), ("g++", "--version"), ("clang", "--version"), ("clang++", "--version"), ("cl", ""), ("cmake", "--version"), ("ninja", "--version"), ("make", "--version"), ("meson", "--version"), ("gdb", "--version"), ("lldb", "--version")]),
    ("Java", &[("java", "-version"), ("javac", "-version"), ("mvn", "--version"), ("gradle", "--version")]),
    ("JavaScript and TypeScript", &[("node", "--version"), ("npm", "--version"), ("pnpm", "--version"), ("yarn", "--version"), ("bun", "--version"), ("tsc", "--version")]),
    ("Go", &[("go", "version")]),
    ("C#", &[("dotnet", "--version")]),
];

/// The first line a program prints with its version option (stdout or
/// stderr), within a few seconds; no console window on Windows.
pub fn version_of(path: &Path, arg: &str) -> Option<String> {
    let mut c = Command::new(path);
    if !arg.is_empty() {
        c.arg(arg);
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = c.spawn().ok()?;
    let started = Instant::now();
    loop {
        if child.try_wait().ok()?.is_some() {
            break;
        }
        if started.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            return None;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let out = child.wait_with_output().ok()?;
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    text.lines().map(str::trim).find(|l| !l.is_empty()).map(|l| l.chars().take(120).collect())
}

/// Resolve what the user or model gave: a full path to a program, or a
/// name found on PATH. `None` when no such program exists.
pub fn resolve(given: &str) -> Option<PathBuf> {
    let g = given.trim().trim_matches('"');
    if g.is_empty() {
        return None;
    }
    let p = PathBuf::from(g);
    if p.is_absolute() || g.contains(['/', '\\']) {
        return p.is_file().then_some(p);
    }
    crate::environment::find_on_path(g)
}

pub struct ToolchainStore {
    conn: Mutex<Connection>,
}

impl ToolchainStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS toolchains(
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               language TEXT NOT NULL,
               name TEXT NOT NULL,
               path TEXT NOT NULL,
               version TEXT NOT NULL,
               source TEXT NOT NULL CHECK(source IN ('detected','user','model')),
               updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
             );
             CREATE UNIQUE INDEX IF NOT EXISTS toolchains_one ON toolchains(language, name);",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub fn list(&self) -> Result<Vec<Toolchain>, String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        let mut stmt = conn.prepare("SELECT id,language,name,path,version,source FROM toolchains ORDER BY language COLLATE NOCASE, name").map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok(Toolchain { id: r.get(0)?, language: r.get(1)?, name: r.get(2)?, path: r.get(3)?, version: r.get(4)?, source: Source::parse(&r.get::<_, String>(5)?) }))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        Ok(rows)
    }

    /// Look for the known tools on PATH and refresh what Lu found. Rows the
    /// user or the model set are left as they are. Returns how many tools
    /// were found.
    pub fn detect(&self) -> Result<usize, String> {
        let mut found = Vec::new();
        for (language, tools) in KNOWN {
            for (name, arg) in *tools {
                if let Some(p) = crate::environment::find_on_path(name) {
                    let version = version_of(&p, arg).unwrap_or_default();
                    found.push((*language, *name, p.to_string_lossy().into_owned(), version));
                }
            }
        }
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        conn.execute("DELETE FROM toolchains WHERE source='detected'", []).map_err(|e| e.to_string())?;
        for (language, name, path, version) in &found {
            conn.execute(
                "INSERT OR IGNORE INTO toolchains(language,name,path,version,source) VALUES(?1,?2,?3,?4,'detected')",
                params![language, name, path, version],
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(found.len())
    }

    /// Add or change a row (the user's edit, or the model's registration).
    /// The program is checked first; its version is read. `id`: the row to
    /// change, if it is an edit.
    pub fn save(&self, id: Option<i64>, language: &str, name: &str, given_path: &str, source: Source) -> Result<Toolchain, String> {
        let language = language.trim();
        if language.is_empty() || language.chars().count() > 60 {
            return Err("give the language a name (up to 60 characters)".into());
        }
        let path = resolve(given_path).ok_or_else(|| format!("no program at {given_path} (give its full path, or a name on PATH)"))?;
        let name = if name.trim().is_empty() { path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default() } else { name.trim().to_owned() };
        let arg = KNOWN.iter().flat_map(|(_, t)| t.iter()).find(|(n, _)| *n == name).map(|(_, a)| *a).unwrap_or("--version");
        let version = version_of(&path, arg).unwrap_or_default();
        let path_s = path.to_string_lossy().into_owned();
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        let id = match id {
            Some(id) => {
                conn.execute("UPDATE toolchains SET language=?2,name=?3,path=?4,version=?5,source=?6,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1", params![id, language, name, path_s, version, source.as_str()])
                    .map_err(|e| if e.to_string().contains("UNIQUE") { format!("{language} already has a tool named {name}") } else { e.to_string() })?;
                id
            }
            None => {
                conn.execute(
                    "INSERT INTO toolchains(language,name,path,version,source) VALUES(?1,?2,?3,?4,?5)
                     ON CONFLICT(language,name) DO UPDATE SET path=excluded.path, version=excluded.version, source=excluded.source, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')",
                    params![language, name, path_s, version, source.as_str()],
                )
                .map_err(|e| e.to_string())?;
                conn.query_row("SELECT id FROM toolchains WHERE language=?1 AND name=?2", params![language, name], |r| r.get(0)).map_err(|e| e.to_string())?
            }
        };
        Ok(Toolchain { id, language: language.to_owned(), name, path: path_s, version, source })
    }

    pub fn remove(&self, id: i64) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        conn.execute("DELETE FROM toolchains WHERE id=?1", params![id]).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Whether a tool of this name is registered (for project detection).
    pub fn has(&self, name: &str) -> bool {
        self.conn.lock().ok().and_then(|c| c.query_row("SELECT 1 FROM toolchains WHERE name=?1 LIMIT 1", params![name], |_| Ok(())).optional().ok().flatten()).is_some()
    }
}

/// The short note the model gets: languages and their tools with paths.
pub fn summary(rows: &[Toolchain]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut by: Vec<(String, Vec<String>)> = Vec::new();
    for t in rows {
        let entry = format!("{} {}{}", t.name, t.path, if t.version.is_empty() { String::new() } else { format!(" ({})", t.version) });
        match by.iter_mut().find(|(l, _)| *l == t.language) {
            Some((_, v)) => v.push(entry),
            None => by.push((t.language.clone(), vec![entry])),
        }
    }
    format!(
        "[Lu compiler registry: installed on this PC; use these paths instead of searching. Add a tool you install with register_compiler.]\n{}",
        by.iter().map(|(l, v)| format!("- {l}: {}", v.join("; "))).collect::<Vec<_>>().join("\n")
    )
}
