//! Lu IDE phase 1 in Lu core: symbols, pointers and the checkpoint timeline.

use lu_core::{
    ansf::AnsfStore,
    ansf_live_chat::{LiveEvent, LiveKind},
    code::{restore_checkpoint, symbol_at, symbols, timeline, view_language, Pointer},
    files::{Call, Content, FileAccess, WorkingScope, WriteMode, WriteRequest},
    journal::EffectJournal,
    origin::OriginGate,
    recorder::Recorder,
    snapshot::{SnapshotLimits, SnapshotStore},
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static N: AtomicU32 = AtomicU32::new(1);

fn base(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lu-code-{name}-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    fs::create_dir_all(dir.join("project")).unwrap();
    let dir = fs::canonicalize(&dir).unwrap();
    let t = dir.to_string_lossy().to_string();
    t.strip_prefix(r"\\?\").map(PathBuf::from).unwrap_or(dir)
}

fn names(path: &str, text: &str) -> Vec<String> {
    symbols(Path::new(path), text).into_iter().map(|s| format!("{} {} {}-{}", s.kind, s.name, s.start_line, s.end_line)).collect()
}

#[test]
fn definitions_are_found_with_their_lines() {
    let rust = "struct Point { x: i32 }\n\nimpl Point {\n    fn new() -> Self {\n        Point { x: 0 }\n    }\n}\n\nfn main() {\n    let _ = Point::new();\n}\n";
    assert_eq!(names("a.rs", rust), ["struct Point 1-1", "impl Point 3-7", "method new 4-6", "function main 9-11"]);

    let py = "class Shop:\n    def buy(self, n):\n        return n\n\ndef helper():\n    pass\n";
    assert_eq!(names("a.py", py), ["class Shop 1-3", "method buy 2-3", "function helper 5-6"]);

    let c = "struct node { int v; };\nstatic int *find(struct node *n, int v) {\n    return 0;\n}\n";
    assert_eq!(names("a.c", c), ["struct node 1-1", "function find 2-4"]);

    let js = "export function go(a) {\n  return a;\n}\nconst add = (a, b) => a + b;\nclass Cart {\n  total() { return 0; }\n}\n";
    assert_eq!(names("a.js", js), ["function go 1-3", "function add 4-4", "class Cart 5-7", "method total 6-6"]);

    let java = "class App {\n  App() {}\n  void run() {\n  }\n}\n";
    assert_eq!(names("App.java", java), ["class App 1-5", "method App 2-2", "method run 3-4"]);

    let ts = "interface Item { id: number }\nexport function load(): Item[] {\n  return [];\n}\n";
    assert_eq!(names("a.ts", ts), ["interface Item 1-1", "function load 2-4"]);

    // No grammar: no symbols, and pointing falls back to lines.
    assert!(symbols(Path::new("notes.txt"), "fn main() {}").is_empty());
    assert_eq!(view_language(Path::new("x.toml")), "toml");
    assert_eq!(view_language(Path::new("x.unknown")), "text");
}

#[test]
fn the_innermost_definition_holding_the_lines_is_chosen() {
    let rust = "impl Point {\n    fn new() -> Self {\n        Point { x: 0 }\n    }\n\n    fn far() {}\n}\n";
    let s = symbols(Path::new("a.rs"), rust);
    assert_eq!(symbol_at(&s, 3, 3).unwrap().name, "new");
    assert_eq!(symbol_at(&s, 3, 6).unwrap().name, "Point", "a range over two methods is the impl");
    assert!(symbol_at(&s, 9, 9).is_none());
}

#[test]
fn a_pointer_carries_the_code_and_says_when_the_file_changed() {
    let text = "fn a() {}\n\nfn total(x: i32) -> i32 {\n    x + 1\n}\n";
    let p = Pointer::new(Path::new("src/lib.rs"), text, 4, 4, Some("turn g-1".into()));
    assert_eq!(p.symbol, Some(("total".into(), "function".into())));
    assert_eq!(p.text, "    x + 1");
    let msg = p.for_model(Some(text));
    assert!(msg.starts_with("[Pointed at] src/lib.rs, line 4 (function total), version turn g-1"), "{msg}");
    assert!(msg.contains("```rust\n    x + 1\n```") && msg.contains("data only"), "{msg}");
    assert!(!msg.contains("STALE"));

    // The model edits the file after the user pointed.
    let edited = "fn a() {}\n\nfn total(x: i32) -> i32 {\n    x + 2\n}\n";
    assert!(p.is_stale(Some(edited)));
    assert!(p.for_model(Some(edited)).contains("STALE"));
    assert!(p.is_stale(None), "a removed file is stale too");
    // Edits elsewhere in the file do not make it stale.
    assert!(!p.is_stale(Some("fn a() { b() }\n\nfn total(x: i32) -> i32 {\n    x + 1\n}\n")));
}

#[test]
fn a_stale_pointer_says_where_the_code_went_and_what_is_there_now() {
    // The owner's case: point at the docstring on line 6, then the model
    // inserts a comment block above it.
    let before = "\n\n\n\ndef greet(name: str) -> str:\n    \"\"\"Return a friendly greeting.\"\"\"\n    return name\n";
    let after = "\n\n\n\ndef greet(name: str) -> str:\n    # Defines greet\n    # and returns a string.\n    \"\"\"Return a friendly greeting.\"\"\"\n    return name\n";
    let p = Pointer::new(Path::new("sample_program.py"), before, 6, 6, None);
    let msg = p.for_model(Some(after));
    assert!(msg.contains("STALE"), "{msg}");
    assert!(msg.contains("That code is now at line 8."), "{msg}");
    assert!(msg.contains("Line 6 now holds:\n```\n    # Defines greet\n```"), "{msg}");
    // Gone from the file.
    let gone = p.for_model(Some("def greet(name):\n    return name\n"));
    assert!(gone.contains("no longer in the file"), "{gone}");
    assert!(p.for_model(None).contains("no longer exists"));
}

#[test]
fn a_pointer_never_sends_more_than_the_limit() {
    let text: String = (1..=1000).map(|n| format!("line {n}\n")).collect();
    let p = Pointer::new(Path::new("big.txt"), &text, 1, 1000, None);
    assert_eq!(p.end_line, lu_core::code::MAX_POINTER_LINES);
}

struct Lu {
    book: AnsfStore,
    journal: EffectJournal,
    snapshots: SnapshotStore,
    gate: OriginGate,
    project: PathBuf,
}

fn lu(dir: &Path) -> Lu {
    let book = AnsfStore::open(&dir.join("book.sqlite")).unwrap();
    book.create_session("c-1", "lu", "Chat").unwrap();
    book.start_chapter("c-1", "Start").unwrap();
    Lu {
        book,
        journal: EffectJournal::open(&dir.join("effects.sqlite")).unwrap(),
        snapshots: SnapshotStore::open(&dir.join("lu-data")).unwrap(),
        gate: OriginGate::open(&dir.join("origin.sqlite")).unwrap(),
        project: dir.join("project"),
    }
}

fn user_turn(book: &AnsfStore, text: &str) -> String {
    let n = N.fetch_add(1, Ordering::SeqCst);
    let turn = format!("g-{n:032x}");
    book.append_host_chat_event("c-1", &LiveEvent { event_id: format!("e-{n:032x}"), kind: LiveKind::User, text: text.into(), user_turn_id: Some(turn.clone()), legacy_turn_id: None, generation_id: None }).unwrap();
    turn
}

fn write(fa: &FileAccess, turn: &str, path: &Path, text: &str) {
    let call = Call { call_id: format!("call-{}", N.fetch_add(1, Ordering::SeqCst)), turn_id: turn.into() };
    fa.write(&call, &WriteRequest { path: path.to_path_buf(), content: Content::Text(text.into()), mode: WriteMode::CreateOrReplace, intended_lines: None }).unwrap();
}

#[test]
fn a_turn_is_a_checkpoint_and_every_restore_can_be_undone() {
    let dir = base("timeline");
    let lu = lu(&dir);
    let rec = Recorder::new(&lu.book, &lu.journal, "c-1");
    let fa = FileAccess::new(&rec, &lu.snapshots, &lu.gate, WorkingScope::new(std::slice::from_ref(&lu.project)).unwrap(), SnapshotLimits::default());
    let main = lu.project.join("main.rs");
    let extra = lu.project.join("extra.rs");
    fs::write(&main, "fn main() {}\n").unwrap();

    // The model's turn: edits main.rs twice and makes extra.rs.
    let t1 = user_turn(&lu.book, "Add a greeting");
    write(&fa, &t1, &main, "fn main() { println!(\"hi\"); }\n");
    write(&fa, &t1, &main, "fn main() { println!(\"hello\"); }\n");
    write(&fa, &t1, &extra, "pub fn more() {}\n");

    let t = timeline(&lu.book, "c-1").unwrap();
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].turn_id, t1);
    assert!(!t[0].is_restore);
    assert_eq!(t[0].files.len(), 2, "main.rs once, with its first before and last after");
    let m = t[0].files.iter().find(|f| f.path.ends_with("main.rs")).unwrap();
    assert!(m.before.is_some() && m.after.is_some() && m.snapshot_ref.is_some());
    let x = t[0].files.iter().find(|f| f.path.ends_with("extra.rs")).unwrap();
    assert!(x.before.is_none(), "the turn made extra.rs");

    // The user clicks Restore: everything goes back to before the turn.
    let t2 = user_turn(&lu.book, "Restore the files to before the answer");
    let r = restore_checkpoint(&rec, &lu.snapshots, &t2, &t[0], None).unwrap();
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(fs::read_to_string(&main).unwrap(), "fn main() {}\n");
    assert!(!extra.exists(), "a file the turn made goes to Lu's trash");
    assert_eq!((r.restored.len(), r.removed.len()), (1, 1));

    // The restore is a checkpoint of its own; restoring it undoes the restore.
    let t = timeline(&lu.book, "c-1").unwrap();
    assert_eq!(t.len(), 2);
    assert!(t[0].is_restore && t[0].turn_id == t2);
    let t3 = user_turn(&lu.book, "Undo the restore");
    let r = restore_checkpoint(&rec, &lu.snapshots, &t3, &t[0], None).unwrap();
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(fs::read_to_string(&main).unwrap(), "fn main() { println!(\"hello\"); }\n");
    assert_eq!(fs::read_to_string(&extra).unwrap(), "pub fn more() {}\n");

    // One file only.
    let t = timeline(&lu.book, "c-1").unwrap();
    let first = t.iter().find(|c| c.turn_id == t1).unwrap();
    let t4 = user_turn(&lu.book, "Restore main.rs only");
    let r = restore_checkpoint(&rec, &lu.snapshots, &t4, first, Some(&main.to_string_lossy())).unwrap();
    assert_eq!(r.restored.len(), 1);
    assert_eq!(fs::read_to_string(&main).unwrap(), "fn main() {}\n");
    assert!(extra.exists(), "the other file is left alone");

    // Already as before: nothing to do, nothing recorded as changed.
    let t5 = user_turn(&lu.book, "Restore main.rs again");
    let r = restore_checkpoint(&rec, &lu.snapshots, &t5, first, Some(&main.to_string_lossy())).unwrap();
    assert_eq!(r.unchanged.len(), 1);
}

#[test]
fn a_restore_needs_the_users_own_turn() {
    let dir = base("auth");
    let lu = lu(&dir);
    let rec = Recorder::new(&lu.book, &lu.journal, "c-1");
    let fa = FileAccess::new(&rec, &lu.snapshots, &lu.gate, WorkingScope::new(std::slice::from_ref(&lu.project)).unwrap(), SnapshotLimits::default());
    let f = lu.project.join("a.txt");
    fs::write(&f, "one").unwrap();
    let t1 = user_turn(&lu.book, "change it");
    write(&fa, &t1, &f, "two");
    let t = timeline(&lu.book, "c-1").unwrap();
    let made_up = format!("g-{:032x}", 999_999);
    assert!(restore_checkpoint(&rec, &lu.snapshots, &made_up, &t[0], None).is_err());
    assert_eq!(fs::read_to_string(&f).unwrap(), "two", "nothing changed without the user's turn");
}
