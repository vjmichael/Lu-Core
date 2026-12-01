use lu_core::{
    ansf::AnsfStore,
    ansf_live_chat::{LiveEvent, LiveKind},
    ansf_operations::OperationKind,
    journal::EffectJournal,
    loop_guard::{
        FailedCheck, Recovery, RecoveryOutcome, StreamLoopGuard, StreamLoopVerdict, ToolLoopGuard, ToolLoopLimits,
        ToolLoopVerdict, DEFAULT_REPAIR_CAP,
    },
    recorder::Recorder,
    snapshot::{SnapshotLimits, SnapshotStore},
};
use std::{
    fs,
    time::{SystemTime, UNIX_EPOCH},
};

const GOOD: &str = "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";

#[test]
fn repeated_failed_repairs_restore_each_time_then_stop_the_model() {
    let base = std::env::temp_dir().join(format!(
        "lu-guard-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
    ));
    let project = base.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("lib.rs"), GOOD).unwrap();
    let book = AnsfStore::open(&base.join("book.sqlite")).unwrap();
    book.create_session("c-1", "lu", "Chat").unwrap();
    book.start_chapter("c-1", "Start").unwrap();
    let turn = format!("g-{:032x}", 1);
    book.append_host_chat_event(
        "c-1",
        &LiveEvent {
            event_id: format!("e-{:032x}", 1),
            kind: LiveKind::User,
            text: "Fix the add function".into(),
            user_turn_id: Some(turn.clone()),
            legacy_turn_id: None,
            generation_id: None,
        },
    )
    .unwrap();
    let journal = EffectJournal::open(&base.join("effects.sqlite")).unwrap();
    let snapshots = SnapshotStore::open(&base.join("lu-data")).unwrap();
    let rec = Recorder::new(&book, &journal, "c-1");
    let db = base.join("repairs.sqlite");
    let paths = vec!["lib.rs".to_string()];

    // One attempt: snapshot, a bad edit by the model, a failed check.
    let attempt = |recovery: &Recovery, n: u32| {
        let snap = snapshots.take(&project, SnapshotLimits::default()).unwrap();
        fs::write(project.join("lib.rs"), format!("pub fn add(a: i32, b: i32) -> i32 {{ garbage {n}")).unwrap();
        recovery
            .check_failed(&FailedCheck {
                call_id: &format!("restore-{n}"),
                turn_id: &turn,
                job: "fix lib.rs",
                snapshot_id: snap.id,
                paths: &paths,
                what_failed: "cargo check: expected `}`",
            })
            .unwrap()
    };
    {
        let recovery = Recovery::new(&rec, &snapshots, DEFAULT_REPAIR_CAP, &db).unwrap();
        for n in 1..=2 {
            let outcome = attempt(&recovery, n);
            assert_eq!(outcome, RecoveryOutcome::Retry { restored: paths.clone(), failures: n, remaining: 3 - n });
            // Restore, don't patch: the damaged file is back to the last good state.
            assert_eq!(fs::read_to_string(project.join("lib.rs")).unwrap(), GOOD);
        }
    }
    // The count survives a restart.
    let recovery = Recovery::new(&rec, &snapshots, DEFAULT_REPAIR_CAP, &db).unwrap();
    assert_eq!(recovery.failures("fix lib.rs").unwrap(), 2);
    assert!(!recovery.is_stopped("fix lib.rs").unwrap());
    let outcome = attempt(&recovery, 3);
    assert_eq!(outcome, RecoveryOutcome::Stop { restored: paths.clone(), failures: 3 });
    assert_eq!(fs::read_to_string(project.join("lib.rs")).unwrap(), GOOD);
    assert!(recovery.is_stopped("fix lib.rs").unwrap());
    // Other jobs are counted separately.
    assert_eq!(recovery.failures("other job").unwrap(), 0);

    // Every restore is in the record: what failed, what was put back, and
    // that the model was stopped.
    let ops = book.active_operations("c-1", 0, 50).unwrap();
    let restores: Vec<_> = ops.iter().filter(|r| r.kind == OperationKind::FileChanged && r.call_id.starts_with("restore-")).collect();
    assert_eq!(restores.len(), 3);
    let last = ops.iter().rfind(|r| r.call_id == "restore-3" && r.kind == OperationKind::CommandFinished).unwrap();
    let summary = last.details.output.as_deref().unwrap();
    assert!(summary.contains("cargo check: expected `}`") && summary.contains("model stopped"), "{summary}");

    // A new instruction from the user starts the count again.
    recovery.reset("fix lib.rs").unwrap();
    assert_eq!(recovery.failures("fix lib.rs").unwrap(), 0);
    assert!(!recovery.is_stopped("fix lib.rs").unwrap());
    drop(recovery);

}

#[test]
fn stream_guard_stops_repetition_but_not_normal_text() {
    let mut looping = StreamLoopGuard::default();
    let mut verdict = StreamLoopVerdict::Continue;
    for _ in 0..2000 {
        verdict = looping.observe_chunk("I will fix it. ");
        if verdict != StreamLoopVerdict::Continue {
            break;
        }
    }
    assert_eq!(verdict, StreamLoopVerdict::RepeatedOutput);

    let mut prose = StreamLoopGuard::default();
    for n in 0..3000 {
        let line = format!("Step {n}: read file_{n}.rs, then update its tests and note the result.\n");
        assert_eq!(prose.observe_chunk(&line), StreamLoopVerdict::Continue, "stopped at line {n}");
    }

    let mut silent = StreamLoopGuard::default();
    let stops = (0..64).map(|_| silent.observe_chunk("")).last().unwrap();
    assert_eq!(stops, StreamLoopVerdict::RepeatedOutput);
}

/// One action: observe, then its result.
fn act(g: &mut ToolLoopGuard, kind: &str, text: &str, output: &str) -> ToolLoopVerdict {
    g.observe(kind, text);
    g.result(kind, text, output)
}

#[test]
fn tool_guard_lets_a_long_analysis_use_the_same_tools() {
    // A deep look at a repository: 120 reads and searches of different
    // files, many with the same tool, each finding something new.
    let mut g = ToolLoopGuard::new(ToolLoopLimits::default());
    for n in 0..120 {
        let (kind, text) = if n % 3 == 0 { ("search_files", format!("{{\"query\":\"fn {n}\"}}")) } else { ("read_file", format!("{{\"path\":\"src/m{n}.rs\"}}")) };
        assert_eq!(act(&mut g, kind, &text, &format!("contents {n}")), ToolLoopVerdict::Continue, "stopped at {n}");
    }
}

#[test]
fn tool_guard_allows_a_repeat_whose_result_changed() {
    // Run the tests, edit, run them again: same command, new output.
    let mut g = ToolLoopGuard::new(ToolLoopLimits::default());
    for n in 0..6 {
        assert_eq!(act(&mut g, "run_command", "cargo test", &format!("{n} failed")), ToolLoopVerdict::Continue);
        // Same "edited" text each time, but different requests: no nudge.
        assert_eq!(act(&mut g, "edit_file", &format!("fix {n}"), "edited"), ToolLoopVerdict::Continue);
    }
}

#[test]
fn tool_guard_allows_rereading_a_file_much_later() {
    // After other work (or once Lu shortened the old copy), reading a file
    // again is not a loop.
    let mut g = ToolLoopGuard::new(ToolLoopLimits::default());
    for round in 0..4 {
        assert_eq!(act(&mut g, "read_file", "main.rs", "fn main() {}"), ToolLoopVerdict::Continue, "round {round}");
        for n in 0..9 {
            assert_eq!(act(&mut g, "read_file", &format!("r{round}_{n}.rs"), &format!("text {round} {n}")), ToolLoopVerdict::Continue);
        }
    }
}

#[test]
fn tool_guard_nudges_then_stops_the_same_request_with_the_same_answer() {
    let mut g = ToolLoopGuard::new(ToolLoopLimits::default());
    assert_eq!(act(&mut g, "list_dir", ".", "a b c"), ToolLoopVerdict::Continue);
    assert_eq!(act(&mut g, "list_dir", ".", "a b c"), ToolLoopVerdict::Nudge { count: 2 });
    assert_eq!(act(&mut g, "list_dir", ".", "a b c"), ToolLoopVerdict::NoProgress { count: 3 });
}

#[test]
fn tool_guard_flags_a_run_of_actions_that_find_nothing_new() {
    // Different requests, all answering "not found": no progress.
    let mut g = ToolLoopGuard::new(ToolLoopLimits::default());
    let mut last = ToolLoopVerdict::Continue;
    for n in 0..9 {
        last = act(&mut g, "read_file", &format!("guess_{n}.rs"), "error: file not found");
        if last != ToolLoopVerdict::Continue {
            break;
        }
    }
    assert_eq!(last, ToolLoopVerdict::Stalled { streak: 8 });
}

#[test]
fn tool_guard_counts_afresh_after_a_reset() {
    let mut g = ToolLoopGuard::new(ToolLoopLimits::default());
    for _ in 0..2 {
        act(&mut g, "list_dir", ".", "a b c");
    }
    g.reset();
    assert_eq!(act(&mut g, "list_dir", ".", "a b c"), ToolLoopVerdict::Continue);
    assert_eq!(act(&mut g, "list_dir", ".", "a b c"), ToolLoopVerdict::Nudge { count: 2 });
}

#[test]
fn loop_switches_are_the_master_and_unattended_tasks_only_notice() {
    use lu_core::loop_guard::ToolLoopMode;
    assert_eq!(ToolLoopMode::from_setting(true, false), ToolLoopMode::Auto);
    assert_eq!(ToolLoopMode::from_setting(true, true), ToolLoopMode::Notice);
    assert_eq!(ToolLoopMode::from_setting(false, true), ToolLoopMode::Off);
    assert_eq!(ToolLoopMode::from_setting(false, false), ToolLoopMode::Off);
}

#[test]
fn progress_after_a_reset_is_seen() {
    let mut g = ToolLoopGuard::new(ToolLoopLimits::default());
    act(&mut g, "read_file", "a", "x");
    g.reset();
    assert!(!g.progressed());
    act(&mut g, "read_file", "a", "x");
    assert!(!g.progressed(), "the same result again is not progress");
    act(&mut g, "read_file", "b", "something new");
    assert!(g.progressed());
}
