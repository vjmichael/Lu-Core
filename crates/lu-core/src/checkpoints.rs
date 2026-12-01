//! Checkpoints and automatic restore (Lu IDE phase 4, IDE-06 with the
//! owner's answers of 2026-11-30): a time machine for each project.
//!
//! Git is the engine, in a hidden store of Lu's own (in Lu's data folder,
//! never in the project): the project's own repository, branches, staging
//! area and settings are never touched. The store ignores the user's global
//! and system git settings, hooks, filters and attributes; contents are
//! kept byte for byte. Every checkpoint is its own commit under its own
//! reference, so thinning old ones never rewrites the others.
//!
//! History is linear and nothing is lost: a restore is preceded by a
//! checkpoint of the current state and followed by a new checkpoint equal
//! to the restored one, so every restore can be undone.
//!
//! The IDE design puts the store inside the WSL2 sandbox (IDE-03); until
//! that exists it lives on the Windows side, which also covers the owner's
//! "Windows-side copy" answer (IDE-03 Q3, IDE-06 Q7).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

/// Owner answer IDE-06 Q1: files over 50 MB are not captured.
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Owner answer IDE-06 Q4: automatic restore after 3 counted runs that did
/// not improve.
pub const AUTO_RESTORE_N: u32 = 3;
/// Owner answer IDE-06 Q3: notify when one answer rewrites or deletes more
/// than this share of the project's files.
pub const LARGE_CHANGE_SHARE: f64 = 0.30;
/// ...or deletes more than this many files.
pub const LARGE_DELETE_COUNT: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    BeforeBatch,
    KnownGood,
    PreRestore,
    FailedAttempt,
    Restored,
    Manual,
}
impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BeforeBatch => "before-batch",
            Self::KnownGood => "known-good",
            Self::PreRestore => "pre-restore",
            Self::FailedAttempt => "failed-attempt",
            Self::Restored => "restored",
            Self::Manual => "manual",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "before-batch" => Self::BeforeBatch,
            "known-good" => Self::KnownGood,
            "pre-restore" => Self::PreRestore,
            "failed-attempt" => Self::FailedAttempt,
            "restored" => Self::Restored,
            "manual" => Self::Manual,
            _ => return None,
        })
    }
}

/// One point in a project's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub seq: i64,
    pub commit: String,
    pub kind: Kind,
    /// Plain words: "Before Lu's changes", "All tests passed", ...
    pub label: String,
    pub reason: String,
    pub turn: Option<String>,
    /// Files that differ from the checkpoint before it.
    pub files_changed: u32,
    pub run_id: Option<i64>,
    pub pinned: bool,
    /// Seconds since 1970.
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RestoreReport {
    /// Project-relative paths that changed (re-read before editing).
    pub changed: Vec<String>,
    pub pre_restore: i64,
    pub restored: i64,
    /// Dependency manifests or lock files changed: the environment may be
    /// out of date.
    pub manifests_changed: Vec<String>,
}

#[derive(Debug)]
pub enum CheckpointError {
    Git(String),
    Db(String),
    Io(String),
    NotFound,
    /// Another operation holds the project's lock.
    Busy,
}
impl std::fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Git(e) => write!(f, "git: {e}"),
            Self::Db(e) => write!(f, "database: {e}"),
            Self::Io(e) => write!(f, "{e}"),
            Self::NotFound => write!(f, "no such checkpoint"),
            Self::Busy => write!(f, "another checkpoint operation is running on this project"),
        }
    }
}
impl From<rusqlite::Error> for CheckpointError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e.to_string())
    }
}
impl From<std::io::Error> for CheckpointError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

type R<T> = Result<T, CheckpointError>;

/// Files that say what a project depends on.
const MANIFESTS: &[&str] = &["Cargo.toml", "Cargo.lock", "pyproject.toml", "uv.lock", "poetry.lock", "Pipfile", "Pipfile.lock", "package.json", "package-lock.json", "pnpm-lock.yaml", "yarn.lock", "pom.xml", "build.gradle", "build.gradle.kts", "CMakeLists.txt", "go.mod", "go.sum"];

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// The checkpoint stores of all projects, with their timeline index.
pub struct CheckpointStore {
    root: PathBuf,
    conn: Mutex<Connection>,
    /// One operation at a time per project.
    busy: Mutex<std::collections::HashSet<String>>,
}

struct Lock<'a> {
    store: &'a CheckpointStore,
    id: String,
}
impl Drop for Lock<'_> {
    fn drop(&mut self) {
        if let Ok(mut b) = self.store.busy.lock() {
            b.remove(&self.id);
        }
    }
}

impl CheckpointStore {
    /// `root`: the folder holding one git store per project.
    pub fn open(root: &Path) -> R<Self> {
        std::fs::create_dir_all(root)?;
        let conn = Connection::open(root.join("checkpoints.sqlite"))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS projects(
               id TEXT PRIMARY KEY,
               path TEXT NOT NULL UNIQUE,
               auto_guard INTEGER NOT NULL DEFAULT 0,
               told_not_captured TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE IF NOT EXISTS checkpoints(
               seq INTEGER PRIMARY KEY AUTOINCREMENT,
               project TEXT NOT NULL REFERENCES projects(id),
               git_commit TEXT NOT NULL,
               kind TEXT NOT NULL,
               label TEXT NOT NULL,
               reason TEXT NOT NULL,
               turn TEXT,
               files_changed INTEGER NOT NULL,
               run_id INTEGER,
               pinned INTEGER NOT NULL DEFAULT 0,
               at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS checkpoints_project ON checkpoints(project, seq);",
        )?;
        Ok(Self { root: root.to_path_buf(), conn: Mutex::new(conn), busy: Mutex::new(Default::default()) })
    }

    fn lock(&self, id: &str) -> R<Lock<'_>> {
        let mut b = self.busy.lock().map_err(|_| CheckpointError::Busy)?;
        if !b.insert(id.to_owned()) {
            return Err(CheckpointError::Busy);
        }
        Ok(Lock { store: self, id: id.to_owned() })
    }

    /// The project's stable ID (from its path; nothing is written into the
    /// project), creating its store on first use.
    pub fn project_id(&self, project: &Path) -> R<String> {
        let path = normal(project);
        let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
        if let Some(id) = conn.query_row("SELECT id FROM projects WHERE path=?1", params![path], |r| r.get::<_, String>(0)).optional()? {
            return Ok(id);
        }
        let id = format!("p-{}", &format!("{:x}", Sha256::digest(path.as_bytes()))[..16]);
        conn.execute("INSERT OR IGNORE INTO projects(id,path) VALUES(?1,?2)", params![id, path])?;
        drop(conn);
        self.init_store(&id)?;
        Ok(id)
    }

    fn git_dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    /// A bare store with settings of its own: no hooks, no filters, no
    /// line-ending conversion, no attributes from the project.
    fn init_store(&self, id: &str) -> R<()> {
        let dir = self.git_dir(id);
        if dir.join("HEAD").exists() {
            return Ok(());
        }
        std::fs::create_dir_all(&dir)?;
        let out = base_git(&dir).args(["init", "--bare", "--quiet"]).arg(&dir).output().map_err(|e| CheckpointError::Git(e.to_string()))?;
        if !out.status.success() {
            return Err(CheckpointError::Git(String::from_utf8_lossy(&out.stderr).into_owned()));
        }
        std::fs::create_dir_all(dir.join("nohooks"))?;
        std::fs::create_dir_all(dir.join("info"))?;
        std::fs::write(dir.join("empty-config"), "")?;
        // Every file byte for byte: no text conversion or filters
        // from the project's own .gitattributes.
        std::fs::write(dir.join("info/attributes"), "* -text -filter -merge -ident -eol -working-tree-encoding\n")?;
        Ok(())
    }

    /// Run git on a project's store with the project as the work tree.
    fn git(&self, id: &str, project: &Path, args: &[&str]) -> R<Vec<u8>> {
        let dir = self.git_dir(id);
        let mut cmd = base_git(&dir);
        cmd.env("GIT_DIR", &dir).env("GIT_WORK_TREE", project).current_dir(project);
        cmd.args(["-c", &format!("core.hooksPath={}", dir.join("nohooks").to_string_lossy())]);
        cmd.args(args);
        let out = cmd.output().map_err(|e| CheckpointError::Git(e.to_string()))?;
        if !out.status.success() {
            return Err(CheckpointError::Git(format!("{}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim())));
        }
        Ok(out.stdout)
    }
    fn git_line(&self, id: &str, project: &Path, args: &[&str]) -> R<String> {
        Ok(String::from_utf8_lossy(&self.git(id, project, args)?).trim().to_owned())
    }

    /// Files to leave out: generated output (the recipes' ignore list), and
    /// files over the size limit (listed as not captured).
    fn write_excludes(&self, id: &str, project: &Path, ignore: &[String]) -> R<Vec<String>> {
        let dir = self.git_dir(id);
        let mut ex = String::from("# Lu checkpoints: generated output and large files are not captured.\n");
        for i in ignore {
            ex.push_str(&format!("{i}\n"));
        }
        std::fs::write(dir.join("info/exclude"), &ex)?;
        // Large files among what would be captured now.
        let listed = self.git(id, project, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"])?;
        let mut large = Vec::new();
        for p in listed.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let rel = String::from_utf8_lossy(p).into_owned();
            if std::fs::metadata(project.join(&rel)).map(|m| m.len() > MAX_FILE_BYTES).unwrap_or(false) {
                large.push(rel);
            }
        }
        if !large.is_empty() {
            for l in &large {
                ex.push_str(&format!("/{}\n", l.replace(['[', ']', '*', '?'], "?")));
            }
            std::fs::write(dir.join("info/exclude"), &ex)?;
            // A file that grew past the limit leaves the index.
            let mut args = vec!["rm", "--cached", "--quiet", "--ignore-unmatch", "--"];
            args.extend(large.iter().map(String::as_str));
            self.git(id, project, &args)?;
        }
        Ok(large)
    }

    fn latest(&self, id: &str) -> R<Option<Checkpoint>> {
        let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
        Ok(conn.query_row(&format!("SELECT {COLS} FROM checkpoints WHERE project=?1 ORDER BY seq DESC LIMIT 1"), params![id], row).optional()?)
    }

    /// Make a checkpoint of the project as it is now. A BEFORE-BATCH
    /// checkpoint of an unchanged tree reuses the latest one. Returns the
    /// checkpoint and the files over the size limit that were left out.
    #[allow(clippy::too_many_arguments)]
    pub fn create(&self, project: &Path, kind: Kind, label: &str, reason: &str, turn: Option<&str>, run_id: Option<i64>, ignore: &[String]) -> R<(Checkpoint, Vec<String>)> {
        let id = self.project_id(project)?;
        let _lock = self.lock(&id)?;
        self.create_locked(&id, project, kind, label, reason, turn, run_id, ignore)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_locked(&self, id: &str, project: &Path, kind: Kind, label: &str, reason: &str, turn: Option<&str>, run_id: Option<i64>, ignore: &[String]) -> R<(Checkpoint, Vec<String>)> {
        let large = self.write_excludes(id, project, ignore)?;
        self.git(id, project, &["add", "-A", "--", "."])?;
        let tree = self.git_line(id, project, &["write-tree"])?;
        let last = self.latest(id)?;
        let last_tree = match &last {
            Some(c) => Some(self.git_line(id, project, &["rev-parse", &format!("{}^{{tree}}", c.commit)])?),
            None => None,
        };
        if kind == Kind::BeforeBatch && last_tree.as_deref() == Some(tree.as_str()) {
            return Ok((last.ok_or(CheckpointError::NotFound)?, large));
        }
        let files_changed = match &last_tree {
            Some(t) => self.git(id, project, &["diff-tree", "-r", "--name-only", "-z", "--no-renames", t, &tree])?.split(|b| *b == 0).filter(|p| !p.is_empty()).count() as u32,
            None => self.git(id, project, &["ls-tree", "-r", "--name-only", "-z", &tree])?.split(|b| *b == 0).filter(|p| !p.is_empty()).count() as u32,
        };
        let at = now();
        // The metadata lives in the commit too, so the index can be rebuilt
        // from the store alone.
        let msg = format!(
            "{label}\n\nlu-kind: {}\nlu-reason: {}\nlu-turn: {}\nlu-run: {}\nlu-files: {files_changed}\nlu-at: {at}\n",
            kind.as_str(),
            reason.replace('\n', " "),
            turn.unwrap_or(""),
            run_id.map(|r| r.to_string()).unwrap_or_default()
        );
        let commit = self.git_line(id, project, &["commit-tree", &tree, "-m", &msg])?;
        let seq = {
            let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
            conn.execute(
                "INSERT INTO checkpoints(project,git_commit,kind,label,reason,turn,files_changed,run_id,pinned,at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![id, commit, kind.as_str(), label, reason, turn, files_changed, run_id, kind == Kind::Manual, at],
            )?;
            conn.last_insert_rowid()
        };
        self.git(id, project, &["update-ref", &format!("refs/lu/cp/{seq}"), &commit])?;
        Ok((Checkpoint { seq, commit, kind, label: label.into(), reason: reason.into(), turn: turn.map(Into::into), files_changed, run_id, pinned: kind == Kind::Manual, at }, large))
    }

    /// The project's checkpoints, newest first.
    pub fn list(&self, project: &Path) -> R<Vec<Checkpoint>> {
        let id = self.project_id(project)?;
        let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
        let mut stmt = conn.prepare(&format!("SELECT {COLS} FROM checkpoints WHERE project=?1 ORDER BY seq DESC"))?;
        let rows = stmt.query_map(params![id], row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn get(&self, id: &str, seq: i64) -> R<Checkpoint> {
        let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
        conn.query_row(&format!("SELECT {COLS} FROM checkpoints WHERE project=?1 AND seq=?2"), params![id, seq], row).optional()?.ok_or(CheckpointError::NotFound)
    }

    /// The latest KNOWN-GOOD checkpoint.
    pub fn known_good(&self, project: &Path) -> R<Option<Checkpoint>> {
        Ok(self.list(project)?.into_iter().find(|c| c.kind == Kind::KnownGood))
    }

    /// Restore the whole project, or only `paths`, to checkpoint `seq`:
    /// PRE-RESTORE first, then the files, then RESTORED. Ignored and
    /// not-captured files are left alone.
    pub fn restore(&self, project: &Path, seq: i64, paths: Option<&[String]>, reason: &str, turn: Option<&str>, ignore: &[String]) -> R<RestoreReport> {
        let id = self.project_id(project)?;
        let _lock = self.lock(&id)?;
        self.restore_locked(&id, project, seq, paths, reason, turn, ignore)
    }

    #[allow(clippy::too_many_arguments)]
    fn restore_locked(&self, id: &str, project: &Path, seq: i64, paths: Option<&[String]>, reason: &str, turn: Option<&str>, ignore: &[String]) -> R<RestoreReport> {
        let target = self.get(id, seq)?;
        let (pre, _) = self.create_locked(id, project, Kind::PreRestore, "Before restore", reason, turn, None, ignore)?;
        let changed: Vec<String> = {
            let mut args = vec!["diff-tree", "-r", "--name-only", "-z", "--no-renames", &pre.commit, &target.commit];
            if let Some(p) = paths {
                args.push("--");
                args.extend(p.iter().map(String::as_str));
            }
            let out = self.git(id, project, &args)?;
            out.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect()
        };
        match paths {
            // The whole project: make it equal the checkpoint (files added
            // since are removed, deleted ones come back).
            None => {
                if let Err(e) = self.git(id, project, &["read-tree", "-u", "--reset", &target.commit]) {
                    // Never leave it half-restored without saying so: roll
                    // forward from the PRE-RESTORE checkpoint.
                    let _ = self.git(id, project, &["read-tree", "-u", "--reset", &pre.commit]);
                    return Err(CheckpointError::Git(format!("the restore failed and the project was put back as it was just before: {e}")));
                }
            }
            Some(p) => {
                for path in p {
                    let exists = self.git(id, project, &["cat-file", "-e", &format!("{}:{}", target.commit, path)]).is_ok();
                    if exists {
                        self.git(id, project, &["checkout", &target.commit, "--", path])?;
                    } else if project.join(path).exists() {
                        // Not in the checkpoint: it was made later.
                        self.git(id, project, &["rm", "-q", "-f", "--ignore-unmatch", "--", path])?;
                    }
                }
            }
        }
        let label = format!("Restored to: {}", target.label);
        let (restored, _) = self.create_locked(id, project, Kind::Restored, &label, reason, turn, None, ignore)?;
        let manifests_changed = changed.iter().filter(|c| MANIFESTS.iter().any(|m| c.rsplit('/').next() == Some(*m))).cloned().collect();
        Ok(RestoreReport { changed, pre_restore: pre.seq, restored: restored.seq, manifests_changed })
    }

    /// What changed between a checkpoint and the one before it, or (with
    /// `against_now`) between it and the project as it is now. A plain
    /// unified diff, for reading only.
    pub fn diff(&self, project: &Path, seq: i64, against_now: bool, ignore: &[String]) -> R<String> {
        let id = self.project_id(project)?;
        let _lock = self.lock(&id)?;
        let target = self.get(&id, seq)?;
        let out = if against_now {
            self.write_excludes(&id, project, ignore)?;
            self.git(&id, project, &["add", "-A", "--", "."])?;
            let tree = self.git_line(&id, project, &["write-tree"])?;
            self.git(&id, project, &["diff-tree", "-p", "-r", "--no-color", "--no-ext-diff", "--no-renames", &target.commit, &tree])?
        } else {
            let before = {
                let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
                conn.query_row("SELECT git_commit FROM checkpoints WHERE project=?1 AND seq<?2 ORDER BY seq DESC LIMIT 1", params![id, seq], |r| r.get::<_, String>(0)).optional()?
            };
            match before {
                Some(b) => self.git(&id, project, &["diff-tree", "-p", "-r", "--no-color", "--no-ext-diff", "--no-renames", &b, &target.commit])?,
                None => self.git(&id, project, &["show", "--no-color", "--format=", &target.commit])?,
            }
        };
        let text = String::from_utf8_lossy(&out).into_owned();
        Ok(if text.len() > 2_000_000 { format!("{}\n[… the rest of the changes are not shown]", &text[..text.char_indices().take_while(|(i, _)| *i < 2_000_000).last().map(|(i, _)| i).unwrap_or(0)]) } else { text })
    }

    /// Pin (or unpin) a checkpoint: pinned ones are never thinned.
    pub fn pin(&self, project: &Path, seq: i64, pinned: bool) -> R<()> {
        let id = self.project_id(project)?;
        let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
        let n = conn.execute("UPDATE checkpoints SET pinned=?3 WHERE project=?1 AND seq=?2", params![id, seq, pinned])?;
        if n == 0 { Err(CheckpointError::NotFound) } else { Ok(()) }
    }

    /// Thin old checkpoints (owner answer IDE-06 Q2): keep everything for
    /// 24 hours; after that keep known-good, manual and pinned, failed
    /// attempts for 7 days, and the last checkpoint of each day for 14
    /// days. Then, over the size cap (5 GB or 10 % of free disk, whichever
    /// is smaller), thin the oldest first, never pinned, the latest
    /// known-good or the last 24 hours. Returns the number removed.
    pub fn thin(&self, project: &Path, now_secs: i64, cap_bytes: u64) -> R<usize> {
        let id = self.project_id(project)?;
        let _lock = self.lock(&id)?;
        let all = {
            let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
            let mut stmt = conn.prepare(&format!("SELECT {COLS} FROM checkpoints WHERE project=?1 ORDER BY seq"))?;
            let rows = stmt.query_map(params![id], row)?.collect::<Result<Vec<_>, _>>()?;
            rows
        };
        const DAY: i64 = 86_400;
        let latest_known_good = all.iter().rev().find(|c| c.kind == Kind::KnownGood).map(|c| c.seq);
        let mut last_of_day = std::collections::HashMap::new();
        for c in &all {
            last_of_day.insert(c.at.div_euclid(DAY), c.seq);
        }
        let keep = |c: &Checkpoint| -> bool {
            let age = now_secs - c.at;
            age < DAY
                || c.pinned
                || c.kind == Kind::Manual
                || Some(c.seq) == latest_known_good
                || c.kind == Kind::KnownGood
                || (c.kind == Kind::FailedAttempt && age < 7 * DAY)
                || (age < 14 * DAY && last_of_day.get(&c.at.div_euclid(DAY)) == Some(&c.seq))
        };
        let mut remove: Vec<&Checkpoint> = all.iter().filter(|c| !keep(c)).collect();
        // The size cap: oldest first among what may go.
        let size = dir_size(&self.git_dir(&id));
        if size > cap_bytes {
            let extra: Vec<&Checkpoint> = all.iter().filter(|c| !remove.iter().any(|r| r.seq == c.seq) && !c.pinned && Some(c.seq) != latest_known_good && now_secs - c.at >= DAY).collect();
            // Without measuring each one, remove roughly the share over.
            let share = 1.0 - cap_bytes as f64 / size as f64;
            let n = ((extra.len() as f64) * share).ceil() as usize;
            remove.extend(extra.into_iter().take(n));
        }
        for c in &remove {
            let dir = self.git_dir(&id);
            let _ = base_git(&dir).env("GIT_DIR", &dir).args(["update-ref", "-d", &format!("refs/lu/cp/{}", c.seq)]).output();
            let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
            conn.execute("DELETE FROM checkpoints WHERE project=?1 AND seq=?2", params![id, c.seq])?;
        }
        if !remove.is_empty() {
            // Compact while idle (this call holds the project's lock).
            let dir = self.git_dir(&id);
            let _ = base_git(&dir).env("GIT_DIR", &dir).args(["gc", "--prune=now", "--quiet"]).output();
        }
        Ok(remove.len())
    }

    /// The share of the project that changed between two checkpoints, and
    /// how many files were deleted (owner answer IDE-06 Q3: a notice, never
    /// a block).
    pub fn change_share(&self, project: &Path, from_seq: i64, to_seq: i64) -> R<(f64, usize, usize)> {
        let id = self.project_id(project)?;
        let (a, b) = (self.get(&id, from_seq)?, self.get(&id, to_seq)?);
        let total = self.git(&id, project, &["ls-tree", "-r", "--name-only", "-z", &a.commit])?.split(|x| *x == 0).filter(|p| !p.is_empty()).count();
        let status = self.git(&id, project, &["diff-tree", "-r", "--name-status", "-z", "--no-renames", &a.commit, &b.commit])?;
        let parts: Vec<&[u8]> = status.split(|x| *x == 0).filter(|p| !p.is_empty()).collect();
        let mut changed = 0usize;
        let mut deleted = 0usize;
        for pair in parts.chunks(2) {
            if pair[0] == b"A" {
                continue;
            }
            changed += 1;
            if pair[0] == b"D" {
                deleted += 1;
            }
        }
        Ok((if total == 0 { 0.0 } else { changed as f64 / total as f64 }, changed, deleted))
    }

    /// Like [`change_share`](Self::change_share), from a checkpoint to the
    /// project as it is now (no checkpoint is made).
    pub fn change_share_now(&self, project: &Path, from_seq: i64, ignore: &[String]) -> R<(f64, usize, usize)> {
        let id = self.project_id(project)?;
        let _lock = self.lock(&id)?;
        let a = self.get(&id, from_seq)?;
        self.write_excludes(&id, project, ignore)?;
        self.git(&id, project, &["add", "-A", "--", "."])?;
        let tree = self.git_line(&id, project, &["write-tree"])?;
        let total = self.git(&id, project, &["ls-tree", "-r", "--name-only", "-z", &a.commit])?.split(|x| *x == 0).filter(|p| !p.is_empty()).count();
        let status = self.git(&id, project, &["diff-tree", "-r", "--name-status", "-z", "--no-renames", &a.commit, &tree])?;
        let parts: Vec<&[u8]> = status.split(|x| *x == 0).filter(|p| !p.is_empty()).collect();
        let (mut changed, mut deleted) = (0usize, 0usize);
        for pair in parts.chunks(2) {
            if pair[0] != b"A" {
                changed += 1;
                if pair[0] == b"D" {
                    deleted += 1;
                }
            }
        }
        Ok((if total == 0 { 0.0 } else { changed as f64 / total as f64 }, changed, deleted))
    }

    /// Whether an automatic restore already happened since the last full
    /// pass or user message (no ping-pong).
    pub fn auto_guard(&self, project: &Path) -> R<bool> {
        let id = self.project_id(project)?;
        let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
        Ok(conn.query_row("SELECT auto_guard FROM projects WHERE id=?1", params![id], |r| r.get::<_, i64>(0))? == 1)
    }
    pub fn set_auto_guard(&self, project: &Path, on: bool) -> R<()> {
        let id = self.project_id(project)?;
        let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
        conn.execute("UPDATE projects SET auto_guard=?2 WHERE id=?1", params![id, on])?;
        Ok(())
    }

    /// Large files not yet told to the user (told once per file).
    pub fn newly_not_captured(&self, project: &Path, large: &[String]) -> R<Vec<String>> {
        if large.is_empty() {
            return Ok(Vec::new());
        }
        let id = self.project_id(project)?;
        let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
        let told: String = conn.query_row("SELECT told_not_captured FROM projects WHERE id=?1", params![id], |r| r.get(0))?;
        let known: Vec<&str> = told.split('\u{1f}').collect();
        let new: Vec<String> = large.iter().filter(|l| !known.contains(&l.as_str())).cloned().collect();
        if !new.is_empty() {
            let all = known.iter().copied().filter(|k| !k.is_empty()).map(str::to_owned).chain(new.iter().cloned()).collect::<Vec<_>>().join("\u{1f}");
            conn.execute("UPDATE projects SET told_not_captured=?2 WHERE id=?1", params![id, all])?;
        }
        Ok(new)
    }

    /// Rebuild a project's timeline from its store alone (the commit
    /// messages carry the metadata). Returns how many were found.
    pub fn rebuild_index(&self, project: &Path) -> R<usize> {
        let id = self.project_id(project)?;
        let out = self.git(&id, project, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/lu/cp/"])?;
        let mut n = 0;
        let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
        conn.execute("DELETE FROM checkpoints WHERE project=?1", params![id])?;
        drop(conn);
        let mut found: Vec<(i64, String)> = String::from_utf8_lossy(&out)
            .lines()
            .filter_map(|l| {
                let (r, c) = l.split_once(' ')?;
                Some((r.rsplit('/').next()?.parse().ok()?, c.to_owned()))
            })
            .collect();
        found.sort();
        for (seq, commit) in found {
            let msg = self.git_line(&id, project, &["log", "-1", "--format=%B", &commit])?;
            let label = msg.lines().next().unwrap_or("").to_owned();
            let field = |k: &str| msg.lines().find_map(|l| l.strip_prefix(&format!("lu-{k}: "))).map(str::to_owned).unwrap_or_default();
            let kind = Kind::parse(&field("kind")).unwrap_or(Kind::Manual);
            let conn = self.conn.lock().map_err(|_| CheckpointError::Busy)?;
            conn.execute(
                "INSERT INTO checkpoints(seq,project,git_commit,kind,label,reason,turn,files_changed,run_id,pinned,at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![seq, id, commit, kind.as_str(), label, field("reason"), Some(field("turn")).filter(|t| !t.is_empty()), field("files").parse::<i64>().unwrap_or(0), field("run").parse::<i64>().ok(), kind == Kind::Manual, field("at").parse::<i64>().unwrap_or(0)],
            )?;
            n += 1;
        }
        Ok(n)
    }

    /// The store's size on disk, for the self-test.
    pub fn size(&self, project: &Path) -> R<u64> {
        Ok(dir_size(&self.git_dir(&self.project_id(project)?)))
    }
}

const COLS: &str = "seq,git_commit,kind,label,reason,turn,files_changed,run_id,pinned,at";
fn row(r: &rusqlite::Row) -> rusqlite::Result<Checkpoint> {
    let kind: String = r.get(2)?;
    Ok(Checkpoint {
        seq: r.get(0)?,
        commit: r.get(1)?,
        kind: Kind::parse(&kind).unwrap_or(Kind::Manual),
        label: r.get(3)?,
        reason: r.get(4)?,
        turn: r.get(5)?,
        files_changed: r.get(6)?,
        run_id: r.get(7)?,
        pinned: r.get(8)?,
        at: r.get(9)?,
    })
}

fn normal(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let s = s.trim_start_matches("//?/").trim_end_matches('/');
    if cfg!(windows) { s.to_lowercase() } else { s.to_owned() }
}

fn dir_size(p: &Path) -> u64 {
    let mut n = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            match e.metadata() {
                Ok(m) if m.is_dir() => stack.push(e.path()),
                Ok(m) => n += m.len(),
                Err(_) => {}
            }
        }
    }
    n
}

/// git with nothing of the user's: no system or global settings, no
/// prompts, no inherited GIT_ variables, no console window on Windows.
fn base_git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join("empty-config"))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Lu")
        .env("GIT_AUTHOR_EMAIL", "lu@localhost")
        .env("GIT_COMMITTER_NAME", "Lu")
        .env("GIT_COMMITTER_EMAIL", "lu@localhost");
    cmd.args(["-c", "core.autocrlf=false", "-c", "core.safecrlf=false", "-c", "core.eol=lf", "-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false", "-c", "core.longpaths=true", "-c", "core.quotePath=false", "-c", "gc.auto=0", "-c", "commit.gpgSign=false", "-c", "core.bare=false", "-c", "safe.directory=*"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// Where a project stands at the end of a turn, for automatic restore.
#[derive(Debug, Clone, Copy)]
pub struct TurnEnd<'a> {
    /// Counted runs in a row that did not improve.
    pub not_improving: u32,
    pub has_known_good: bool,
    /// An automatic restore happened since the last pass or user message.
    pub guard: bool,
    pub automation_on: bool,
    pub stopped_by_user: bool,
    pub user_text: &'a str,
}

/// IDE-06 section 7.3 and 7.5: restore only after N counted runs that did
/// not improve, with a known-good state, the switch on, no restore since
/// the last pass or user message, the turn not stopped by the user, and
/// the user not having said to keep going. (Never mid-turn: this is asked
/// only at a turn's end.)
pub fn should_auto_restore(t: &TurnEnd) -> bool {
    t.not_improving >= AUTO_RESTORE_N && t.has_known_good && !t.guard && t.automation_on && !t.stopped_by_user && !says_keep_going(t.user_text)
}

/// Whether the user's message asks Lu to keep going despite failures (then
/// automatic restore does not fire this turn).
pub fn says_keep_going(user_text: &str) -> bool {
    let t = user_text.to_lowercase();
    ["keep going", "continue anyway", "don't restore", "do not restore", "dont restore", "i know it's broken", "i know it is broken", "i know its broken", "leave it broken", "no restore"].iter().any(|p| t.contains(p))
}
