//! The WSL2 sandbox (IDE-03). The logic tests run everywhere; the owner
//! test creates a throwaway distro on the owner's Windows PC (WSL cannot
//! run in CI): `cargo test -p lu-core --test sandbox -- --ignored`, with the
//! verified image in LU_TEST_WSL_IMAGE.

use lu_core::sandbox::{job_id, registry_line, split_wsl_path, state_of, toolchain_steps, Check, SelfTest, State, Tool};
use std::path::Path;

#[test]
fn wsl_paths_split_into_distro_and_linux_path() {
    let cases = [
        (r"\\wsl.localhost\lu-sandbox\home\lu\projects\shop", ("lu-sandbox", "/home/lu/projects/shop")),
        (r"\\wsl$\lu-sandbox\home\lu", ("lu-sandbox", "/home/lu")),
        (r"\\?\UNC\wsl.localhost\lu-sandbox\home\lu\projects", ("lu-sandbox", "/home/lu/projects")),
        ("//wsl.localhost/lu-sandbox/home/lu", ("lu-sandbox", "/home/lu")),
        (r"\\wsl.localhost\lu-sandbox", ("lu-sandbox", "/")),
    ];
    for (p, (d, l)) in cases {
        assert_eq!(split_wsl_path(Path::new(p)), Some((d.to_owned(), l.to_owned())), "{p}");
    }
    assert_eq!(split_wsl_path(Path::new(r"C:\Users\me\Lu")), None);
    assert_eq!(split_wsl_path(Path::new(r"\\server\share\x")), None);
}

#[test]
fn only_routed_distros_are_routed() {
    let p = Path::new(r"\\wsl.localhost\some-other-distro\home\x");
    assert!(lu_core::sandbox::route_for(p).is_none(), "the user's own distros are never routed");
    lu_core::sandbox::route_distro("lu-route-test");
    assert_eq!(lu_core::sandbox::route_for(Path::new(r"\\wsl.localhost\lu-route-test\home\lu")), Some(("lu-route-test".into(), "/home/lu".into())));
    lu_core::sandbox::unroute_distro("lu-route-test");
    assert!(lu_core::sandbox::route_for(Path::new(r"\\wsl.localhost\lu-route-test\home\lu")).is_none());
}

#[test]
fn job_ids_are_safe_for_the_launcher() {
    assert_eq!(job_id("c-12ab/../x y"), "c-12ab____x_y");
    assert!(job_id(&"x".repeat(200)).len() <= 80);
}

#[test]
fn isolation_failures_make_the_sandbox_unsafe() {
    let check = |name: &'static str, ok: bool| Check { name, ok, detail: String::new() };
    let all = |drives: bool, disk: bool| SelfTest { checks: vec![check("runs as lu", true), check("no root for lu", true), check("no Windows drives", drives), check("no Windows programs", true), check("disk space", disk)], free_mib: None };
    assert_eq!(state_of(&all(true, true)), State::Ready);
    assert_eq!(state_of(&all(true, false)), State::Degraded, "low disk: degraded, still isolated");
    assert_eq!(state_of(&all(false, true)), State::Unsafe, "Windows drives visible: nothing runs");
}

#[test]
fn the_tool_registry_line_and_the_toolchain_recipes() {
    let tools = vec![Tool { name: "cargo".into(), version: "cargo 1.95.0".into(), path: "/home/lu/.cargo/bin/cargo".into() }, Tool { name: "my-tool".into(), version: String::new(), path: "/home/lu/.local/bin/my-tool".into() }];
    let l = registry_line(&tools);
    assert!(l.contains("cargo (cargo 1.95.0, /home/lu/.cargo/bin/cargo)") && l.contains("Also in your home folder: my-tool"), "{l}");
    for lang in ["Python", "Rust", "C and C++", "Java", "JavaScript and TypeScript"] {
        let steps = toolchain_steps(lang).unwrap();
        // System packages as root from the Ubuntu archive; installers in
        // lu's home as lu; nothing else.
        for (user, cmd) in steps {
            assert!(user == "root" && cmd.contains("apt-get install") || user == "lu" && (cmd.contains("astral.sh") || cmd.contains("sh.rustup.rs")), "{lang}: {user} {cmd}");
        }
    }
    assert!(toolchain_steps("Go").is_none());
}

/// The whole lifecycle on the owner's PC, against a throwaway distro.
#[test]
#[ignore = "owner test: creates and removes the WSL distro lu-sandbox-test (needs LU_TEST_WSL_IMAGE)"]
fn owner_sandbox_lifecycle() {
    use lu_core::sandbox::{create, exists, host_path, kill_job, reconcile, registry, script, self_test, unregister, route_distro, USER};
    use std::time::{Duration, Instant};
    let image = std::env::var("LU_TEST_WSL_IMAGE").expect("LU_TEST_WSL_IMAGE");
    let name = "lu-sandbox-test";
    let dir = std::env::temp_dir().join(format!("lu-sandbox-test-{}", std::process::id()));
    if exists(name) {
        unregister(name).unwrap();
    }
    let others_before = lu_core::sandbox::distros().unwrap();
    let t = create(name, &dir.join("disk"), Path::new(&image), &|s| eprintln!("{s}")).unwrap();
    for c in &t.checks {
        eprintln!("check {:<20} {} {}", c.name, if c.ok { "ok  " } else { "FAIL" }, c.detail);
    }
    let result = std::panic::catch_unwind(|| {
        assert!(t.isolated(), "isolation: {:?}", t.checks);
        assert!(t.ok(), "self-test: {:?}", t.checks);

        // Commands through Lu's runner: routed into the sandbox, as lu.
        route_distro(name);
        let base = std::env::temp_dir().join(format!("lu-sbx-run-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let book = lu_core::ansf::AnsfStore::open(&base.join("book.sqlite")).unwrap();
        book.create_session("c-1", "lu", "Chat").unwrap();
        book.start_chapter("c-1", "Start").unwrap();
        let turn = format!("g-{:032x}", 1);
        book.append_host_chat_event("c-1", &lu_core::ansf_live_chat::LiveEvent { event_id: format!("e-{:032x}", 1), kind: lu_core::ansf_live_chat::LiveKind::User, text: "run".into(), user_turn_id: Some(turn.clone()), legacy_turn_id: None, generation_id: None }).unwrap();
        let journal = lu_core::journal::EffectJournal::open(&base.join("effects.sqlite")).unwrap();
        let snaps = lu_core::snapshot::SnapshotStore::open(&base.join("snaps")).unwrap();
        let gate = lu_core::origin::OriginGate::open(&base.join("origin.sqlite")).unwrap();
        let rec = lu_core::recorder::Recorder::new(&book, &journal, "c-1");
        let runner = lu_core::runner::CommandRunner::new(&rec, &snaps, &gate, lu_core::snapshot::SnapshotLimits::default(), &base.join("runner")).unwrap();
        script(name, USER, "mkdir -p /home/lu/projects/demo", Duration::from_secs(30)).unwrap();
        let cwd = host_path(name, "/home/lu/projects/demo");
        let mut n = 0;
        let mut req = |command: &str, secs: u64| {
            n += 1;
            lu_core::runner::RunRequest { call_id: format!("c-test-{n}"), turn_id: turn.clone(), command: command.into(), cwd: cwd.clone(), timeout: Duration::from_secs(secs), snapshot: false, env: vec![("LU_MARK".into(), "from-lu".into())] }
        };
        let r = runner.run(&req("id -un; pwd; echo $LU_MARK; ls /mnt | wc -l", 60), &Default::default()).unwrap();
        eprintln!("{}", r.output_for_model);
        assert_eq!(r.exit_code, Some(0));
        assert!(r.output_for_model.contains("lu\n/home/lu/projects/demo\nfrom-lu"), "{}", r.output_for_model);
        let r = runner.run(&req("exit 7", 60), &Default::default()).unwrap();
        assert_eq!(r.exit_code, Some(7), "the exit code comes through");

        // Timeout: a command that leaves a detached child is fully gone.
        let started = Instant::now();
        let r = runner.run(&req("setsid sleep 300 & sleep 300", 3), &Default::default()).unwrap();
        assert!(r.timed_out && started.elapsed() < Duration::from_secs(30));
        let left = script(name, "root", "pgrep -fc 'sleep 300' || true", Duration::from_secs(30)).unwrap();
        assert_eq!(left.trim(), "0", "nothing left after the timeout");

        // Cancel, the same.
        let cancel = lu_core::runner::CancelToken::default();
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            c2.cancel();
        });
        let r = runner.run(&req("nohup sleep 301 >/dev/null 2>&1 & sleep 301", 120), &cancel).unwrap();
        assert!(r.cancelled);
        assert_eq!(script(name, "root", "pgrep -fc 'sleep 301' || true", Duration::from_secs(30)).unwrap().trim(), "0", "nothing left after Stop");

        // Orphans: a job started outside Lu's wait (as if Lu died) is ended.
        // Killing wsl.exe ends a plain command; a detached child survives it.
        let mut c = lu_core::sandbox::launch_command(name, "orphan-1", "/home/lu", &[], "setsid sleep 302 & sleep 302");
        let mut child = c.spawn().unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let _ = child.kill();
        let _ = child.wait();
        let ended = reconcile(name).unwrap();
        assert!(ended.contains(&"orphan-1".to_owned()), "{ended:?}");
        assert_eq!(kill_job(name, "orphan-1").unwrap(), 0);
        assert_eq!(script(name, "root", "pgrep -fc 'sleep 302' || true", Duration::from_secs(30)).unwrap().trim(), "0", "the orphan is gone");

        // lu cannot become root, even through the launcher's environment.
        let r = runner.run(&req("sudo -n id -u 2>&1; su -c id root </dev/null 2>&1; id -u", 60), &Default::default()).unwrap();
        assert!(r.output_for_model.trim_end().ends_with("1000") || r.output_for_model.trim_end().lines().last().is_some_and(|l| l.trim() != "0"), "{}", r.output_for_model);

        // The tool registry sees the base tools.
        let tools = registry(name).unwrap();
        assert!(tools.iter().any(|t| t.name == "git"), "{tools:?}");
    });
    // Remove the test distro whatever happened, and check the user's own
    // distros are all still there.
    unregister(name).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let others_after = lu_core::sandbox::distros().unwrap();
    for d in others_before.iter().filter(|d| d.as_str() != name) {
        assert!(others_after.contains(d), "{d} is still installed");
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
    let _ = self_test;
}
