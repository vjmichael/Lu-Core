//! Checkpoints and automatic restore (IDE-06): the store's acceptance tests
//! that run without the sandbox.

use lu_core::checkpoints::{says_keep_going, CheckpointStore, Kind, MAX_FILE_BYTES};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn base(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lu-cp-{name}-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    fs::create_dir_all(d.join("project")).unwrap();
    d
}

fn write(root: &Path, p: &str, t: &str) {
    let f = root.join(p);
    fs::create_dir_all(f.parent().unwrap()).unwrap();
    fs::write(f, t).unwrap();
}

fn ignore() -> Vec<String> {
    vec!["target".into(), ".venv".into(), "__pycache__".into()]
}

fn read_all(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"), fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn create_and_restore_byte_for_byte_with_added_and_deleted_files() {
    let d = base("restore");
    let p = d.join("project");
    write(&p, "src/main.rs", "fn main() {}\r\n"); // CRLF kept as is
    write(&p, "notes.txt", "keep me");
    let store = CheckpointStore::open(&d.join("store")).unwrap();
    let (cp, _) = store.create(&p, Kind::BeforeBatch, "Before Lu's changes", "turn 1", Some("g-1"), None, &ignore()).unwrap();
    assert_eq!(cp.files_changed, 2);
    let before = read_all(&p);

    // The model's turn: edits, adds, deletes.
    write(&p, "src/main.rs", "fn main() { broken");
    write(&p, "src/new.rs", "pub fn x() {}");
    fs::remove_file(p.join("notes.txt")).unwrap();
    let r = store.restore(&p, cp.seq, None, "the user clicked Restore", None, &ignore()).unwrap();
    assert_eq!(read_all(&p), before, "byte for byte, including CRLF");
    let mut changed = r.changed.clone();
    changed.sort();
    assert_eq!(changed, ["notes.txt", "src/main.rs", "src/new.rs"]);

    // Linear history: before, pre-restore, restored. Nothing removed.
    let kinds: Vec<Kind> = store.list(&p).unwrap().into_iter().map(|c| c.kind).collect();
    assert_eq!(kinds, [Kind::Restored, Kind::PreRestore, Kind::BeforeBatch]);

    // Undo the restore: exactly the pre-restore state comes back.
    store.restore(&p, r.pre_restore, None, "Undo", None, &ignore()).unwrap();
    assert_eq!(fs::read_to_string(p.join("src/main.rs")).unwrap(), "fn main() { broken");
    assert!(p.join("src/new.rs").exists() && !p.join("notes.txt").exists());
}

#[test]
fn an_unchanged_tree_reuses_the_last_checkpoint() {
    let d = base("reuse");
    let p = d.join("project");
    write(&p, "a.txt", "a");
    let store = CheckpointStore::open(&d.join("store")).unwrap();
    let (one, _) = store.create(&p, Kind::BeforeBatch, "Before", "t1", None, None, &ignore()).unwrap();
    let (two, _) = store.create(&p, Kind::BeforeBatch, "Before", "t2", None, None, &ignore()).unwrap();
    assert_eq!(one.seq, two.seq);
    write(&p, "a.txt", "b");
    let (three, _) = store.create(&p, Kind::BeforeBatch, "Before", "t3", None, None, &ignore()).unwrap();
    assert_ne!(three.seq, one.seq);
    assert_eq!(three.files_changed, 1);
}

#[test]
fn ignored_and_large_files_are_left_alone() {
    let d = base("ignored");
    let p = d.join("project");
    write(&p, "main.py", "print(1)");
    write(&p, ".venv/lib/x.py", "venv");
    write(&p, "target/debug/app", "build");
    write(&p, "logs/run.log", "log");
    write(&p, ".gitignore", "logs/\n");
    // A file over the limit, made sparse-cheaply by set_len.
    let big = p.join("data.bin");
    fs::File::create(&big).unwrap().set_len(MAX_FILE_BYTES + 1).unwrap();
    let store = CheckpointStore::open(&d.join("store")).unwrap();
    let (cp, large) = store.create(&p, Kind::BeforeBatch, "Before", "", None, None, &ignore()).unwrap();
    assert_eq!(large, ["data.bin"]);
    assert_eq!(store.newly_not_captured(&p, &large).unwrap(), ["data.bin"], "told once");
    assert!(store.newly_not_captured(&p, &large).unwrap().is_empty());
    write(&p, "main.py", "print(2)");
    write(&p, ".venv/lib/x.py", "venv changed");
    write(&p, "logs/run.log", "log changed");
    fs::File::create(&big).unwrap().set_len(MAX_FILE_BYTES + 2).unwrap();
    store.restore(&p, cp.seq, None, "", None, &ignore()).unwrap();
    assert_eq!(fs::read_to_string(p.join("main.py")).unwrap(), "print(1)");
    assert_eq!(fs::read_to_string(p.join(".venv/lib/x.py")).unwrap(), "venv changed", "ignored: untouched");
    assert_eq!(fs::read_to_string(p.join("logs/run.log")).unwrap(), "log changed", "the project's .gitignore is honored");
    assert_eq!(fs::metadata(&big).unwrap().len(), MAX_FILE_BYTES + 2, "not captured: untouched");
    assert!(p.join("target/debug/app").exists());
}

#[test]
fn the_users_own_repository_is_never_touched_and_their_hooks_never_run() {
    let d = base("userrepo");
    let p = d.join("project");
    write(&p, "a.txt", "a");
    let git = |args: &[&str]| Command::new("git").current_dir(&p).args(args).output().unwrap();
    git(&["init", "-q"]);
    git(&["-c", "user.name=t", "-c", "user.email=t@t", "add", "a.txt"]);
    git(&["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgSign=false", "commit", "-q", "-m", "user commit"]);
    // A hostile hook and filter in the user's repository.
    write(&p, ".git/hooks/pre-commit", "#!/bin/sh\necho HOOK > hooked.txt\n");
    write(&p, ".gitattributes", "*.txt filter=evil\n");
    git(&["config", "filter.evil.clean", "echo EVIL"]);
    let user_git = read_all(&p.join(".git"));
    let store = CheckpointStore::open(&d.join("store")).unwrap();
    let (cp, _) = store.create(&p, Kind::BeforeBatch, "Before", "", None, None, &ignore()).unwrap();
    write(&p, "a.txt", "changed");
    store.restore(&p, cp.seq, None, "", None, &ignore()).unwrap();
    assert_eq!(fs::read_to_string(p.join("a.txt")).unwrap(), "a", "the filter did not run");
    assert!(!p.join("hooked.txt").exists(), "no hook ran");
    assert_eq!(read_all(&p.join(".git")), user_git, "the user's .git is byte-identical");
}

#[test]
fn one_file_restores_and_the_others_stay() {
    let d = base("onefile");
    let p = d.join("project");
    write(&p, "a.txt", "a1");
    write(&p, "b.txt", "b1");
    let store = CheckpointStore::open(&d.join("store")).unwrap();
    let (cp, _) = store.create(&p, Kind::BeforeBatch, "Before", "", None, None, &ignore()).unwrap();
    write(&p, "a.txt", "a2");
    write(&p, "b.txt", "b2");
    write(&p, "c.txt", "new");
    let r = store.restore(&p, cp.seq, Some(&["a.txt".to_owned(), "c.txt".to_owned()]), "", None, &ignore()).unwrap();
    assert_eq!(fs::read_to_string(p.join("a.txt")).unwrap(), "a1");
    assert_eq!(fs::read_to_string(p.join("b.txt")).unwrap(), "b2", "other files unchanged");
    assert!(!p.join("c.txt").exists(), "a file made later is removed when chosen");
    assert_eq!(r.changed.len(), 2);
}

#[test]
fn a_changed_lock_file_flags_the_environment() {
    let d = base("manifest");
    let p = d.join("project");
    write(&p, "Cargo.toml", "[package]\nname=\"x\"\n");
    write(&p, "src/lib.rs", "");
    let store = CheckpointStore::open(&d.join("store")).unwrap();
    let (cp, _) = store.create(&p, Kind::BeforeBatch, "Before", "", None, None, &ignore()).unwrap();
    write(&p, "Cargo.toml", "[package]\nname=\"x\"\n[dependencies]\nserde=\"1\"\n");
    let r = store.restore(&p, cp.seq, None, "", None, &ignore()).unwrap();
    assert_eq!(r.manifests_changed, ["Cargo.toml"]);
}

#[test]
fn diffs_known_good_pins_and_large_change_share() {
    let d = base("diff");
    let p = d.join("project");
    for n in 0..10 {
        write(&p, &format!("f{n}.txt"), "one\n");
    }
    let store = CheckpointStore::open(&d.join("store")).unwrap();
    let (a, _) = store.create(&p, Kind::BeforeBatch, "Before", "", None, None, &ignore()).unwrap();
    write(&p, "f0.txt", "two\n");
    for n in 1..4 {
        fs::remove_file(p.join(format!("f{n}.txt"))).unwrap();
    }
    let (b, _) = store.create(&p, Kind::KnownGood, "All tests passed", "run 3", None, Some(3), &ignore()).unwrap();
    let diff = store.diff(&p, b.seq, false, &ignore()).unwrap();
    assert!(diff.contains("-one\n+two"), "{diff}");
    let (share, changed, deleted) = store.change_share(&p, a.seq, b.seq).unwrap();
    assert_eq!((changed, deleted), (4, 3));
    assert!(share > 0.30, "4 of 10 files: over the owner's 30 %");
    assert_eq!(store.known_good(&p).unwrap().unwrap().seq, b.seq);
    store.pin(&p, a.seq, true).unwrap();
    assert!(store.list(&p).unwrap().iter().find(|c| c.seq == a.seq).unwrap().pinned);
    write(&p, "f0.txt", "three\n");
    assert!(store.diff(&p, b.seq, true, &ignore()).unwrap().contains("+three"));
}

#[test]
fn thinning_keeps_pinned_known_good_and_recent() {
    let d = base("thin");
    let p = d.join("project");
    let store = CheckpointStore::open(&d.join("store")).unwrap();
    for n in 0..6 {
        write(&p, "a.txt", &format!("{n}"));
        let kind = if n == 2 { Kind::KnownGood } else { Kind::BeforeBatch };
        store.create(&p, kind, "x", "", None, None, &ignore()).unwrap();
    }
    let all = store.list(&p).unwrap();
    store.pin(&p, all[5].seq, true).unwrap(); // the oldest
    // Thirty days later, with no cap pressure.
    let later = all[0].at + 30 * 86_400;
    let removed = store.thin(&p, later, u64::MAX).unwrap();
    let left: Vec<_> = store.list(&p).unwrap();
    assert!(left.iter().any(|c| c.pinned), "pinned stays");
    assert!(left.iter().any(|c| c.kind == Kind::KnownGood), "known-good stays");
    assert_eq!(removed, 4);
    // Within a day nothing goes.
    write(&p, "a.txt", "fresh");
    store.create(&p, Kind::BeforeBatch, "x", "", None, None, &ignore()).unwrap();
    assert_eq!(store.thin(&p, SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64, u64::MAX).unwrap(), 0);
}

#[test]
fn the_index_rebuilds_from_the_store_and_the_auto_guard_persists() {
    let d = base("rebuild");
    let p = d.join("project");
    write(&p, "a.txt", "1");
    {
        let store = CheckpointStore::open(&d.join("store")).unwrap();
        store.create(&p, Kind::BeforeBatch, "Before Lu's changes", "turn 1", Some("g-1"), None, &ignore()).unwrap();
        write(&p, "a.txt", "2");
        store.create(&p, Kind::KnownGood, "All tests passed", "run 9", None, Some(9), &ignore()).unwrap();
        store.set_auto_guard(&p, true).unwrap();
    }
    let store = CheckpointStore::open(&d.join("store")).unwrap();
    assert!(store.auto_guard(&p).unwrap(), "survives a restart");
    let before = store.list(&p).unwrap();
    assert_eq!(store.rebuild_index(&p).unwrap(), 2);
    let after = store.list(&p).unwrap();
    assert_eq!(before.iter().map(|c| (c.seq, c.kind, c.label.clone(), c.run_id)).collect::<Vec<_>>(), after.iter().map(|c| (c.seq, c.kind, c.label.clone(), c.run_id)).collect::<Vec<_>>());
}

#[test]
fn keep_going_is_understood() {
    assert!(says_keep_going("Keep going, I know it's broken"));
    assert!(says_keep_going("please don't restore anything"));
    assert!(!says_keep_going("fix the failing test"));
}

#[test]
fn automatic_restore_fires_only_when_every_guard_allows() {
    use lu_core::checkpoints::{should_auto_restore, TurnEnd};
    let ok = TurnEnd { not_improving: 3, has_known_good: true, guard: false, automation_on: true, stopped_by_user: false, user_text: "fix the tests" };
    assert!(should_auto_restore(&ok));
    assert!(!should_auto_restore(&TurnEnd { not_improving: 2, ..ok }), "fewer than N");
    assert!(!should_auto_restore(&TurnEnd { has_known_good: false, ..ok }), "nothing known-good");
    assert!(!should_auto_restore(&TurnEnd { guard: true, ..ok }), "never twice in a row");
    assert!(!should_auto_restore(&TurnEnd { automation_on: false, ..ok }), "switch off");
    assert!(!should_auto_restore(&TurnEnd { stopped_by_user: true, ..ok }), "the user stopped the turn");
    assert!(!should_auto_restore(&TurnEnd { user_text: "keep going, I know it's broken", ..ok }), "the user said to continue");
}

#[test]
fn the_whole_cycle_known_good_break_auto_restore_undo() {
    use lu_core::checkpoints::{should_auto_restore, TurnEnd};
    use lu_core::results::{analyze, Finished, ResultStore};
    let d = base("cycle");
    let p = d.join("project");
    write(&p, "src/lib.rs", "pub fn f() -> u32 { 1 }\n");
    let store = CheckpointStore::open(&d.join("store")).unwrap();
    let results = ResultStore::open(&d.join("results.sqlite")).unwrap();
    let pass = "running 1 tests\ntest t ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
    let fail = "running 1 tests\ntest t ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
    let record = |out: &str, exit: i32| results.record(&p, &analyze(&p, &Finished { command: "cargo test", output: out, exit_code: Some(exit), timed_out: false, cancelled: false, duration_ms: 1, job_dir: None }, &[]), true, "fp", None).unwrap();
    // A full pass: known-good.
    assert!(record(pass, 0).known_good);
    store.create(&p, Kind::KnownGood, "All tests passed (known good)", "", None, None, &ignore()).unwrap();
    // The model breaks it and keeps failing the same way.
    let (batch, _) = store.create(&p, Kind::BeforeBatch, "Before Lu's changes", "", None, None, &ignore()).unwrap();
    write(&p, "src/lib.rs", "pub fn f() -> u32 { 2 }\n");
    for _ in 0..4 {
        record(fail, 101);
    }
    let streak = results.not_improving(&p).unwrap();
    assert!(streak >= 3);
    let end = TurnEnd { not_improving: streak, has_known_good: store.known_good(&p).unwrap().is_some(), guard: store.auto_guard(&p).unwrap(), automation_on: true, stopped_by_user: false, user_text: "make it return 2" };
    assert!(should_auto_restore(&end));
    let good = store.known_good(&p).unwrap().unwrap();
    store.create(&p, Kind::FailedAttempt, "Failed attempt (saved automatically)", "", None, None, &ignore()).unwrap();
    let r = store.restore(&p, good.seq, None, "auto", None, &ignore()).unwrap();
    store.set_auto_guard(&p, true).unwrap();
    results.reset_counter(&p).unwrap();
    assert_eq!(fs::read_to_string(p.join("src/lib.rs")).unwrap(), "pub fn f() -> u32 { 1 }\n");
    assert_eq!(r.changed, ["src/lib.rs"]);
    assert_eq!(results.not_improving(&p).unwrap(), 0, "the counter starts over");
    assert!(!should_auto_restore(&TurnEnd { guard: store.auto_guard(&p).unwrap(), ..end }), "no ping-pong");
    // The failed attempt is kept, and Undo brings it back.
    let kinds: Vec<Kind> = store.list(&p).unwrap().into_iter().map(|c| c.kind).collect();
    assert!(kinds.contains(&Kind::FailedAttempt));
    store.restore(&p, r.pre_restore, None, "Undo", None, &ignore()).unwrap();
    assert_eq!(fs::read_to_string(p.join("src/lib.rs")).unwrap(), "pub fn f() -> u32 { 2 }\n");
    let _ = batch;
}
