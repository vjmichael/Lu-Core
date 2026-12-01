//! Lu desktop: windows over Lu core.
//!
//! The windows only see plain, user-facing data: conversations, folders,
//! models and their settings, downloads and engines. Lu's own machinery
//! (origin gate, journals, memory blocks, snapshots) works underneath and
//! does not appear in the interface.
//!
//! One model thread owns the loaded engine and runs chat turns, streaming
//! `chat-event`s to the windows. Downloads and engine installs run on their
//! own threads with progress events. Each click that changes something is
//! recorded as the user's instruction in a control conversation, so Lu's
//! origin gate treats it as the user's own request.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod catalog;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use catalog::{find_gguf, sibling_projector, Catalog, ModelEntry, ModelSettings};
use lu_core::code::{self, Pointer};
use lu_core::project;
use lu_core::results;
use lu_core::checkpoints;
use lu_core::crash;
use lu_core::sandbox;
use lu_core::toolchains;
use lu_core::loop_guard::ToolLoopMode;
use lu_core::{
    ansf::AnsfStore,
    ansf_live_chat::{LiveEvent, LiveKind},
    dx::{self, DxStore, ExactAnswer, Finding, Sources},
    chat::{folders_named, image_data_url, Approval, is_image, new_id, ChatConfig, ChatEvent, ChatLoop, DEFAULT_SYSTEM_PROMPT},
    conversations::{ConversationLibrary, SearchHit},
    engines::{load_with_fallback, reasoning_levels, shipped_packs, shipped_pins, EngineSource, EngineStore, LlamaServer, RunSettings, Variant},
    environment::EnvironmentStore,
    files::{FileAccess, WorkingScope},
    gguf,
    hf::{FileLead, Hub, InstallRequest, ModelInstaller},
    journal::EffectJournal,
    origin::OriginGate,
    recorder::Recorder,
    resources::{self, measure, Governor},
    runner::{CancelToken, CommandRunner},
    snapshot::{SnapshotLimits, SnapshotStore},
};
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};

/// Lu's stores, shared by every window for the life of the app.
struct Base {
    data: PathBuf,
    library: ConversationLibrary,
    catalog: Catalog,
    journal: EffectJournal,
    gate: OriginGate,
    governor: Governor,
    snapshots: SnapshotStore,
    environment: EnvironmentStore,
    hub: Hub,
    source: EngineSource,
    /// Where the user's clicks are recorded as their instructions.
    control: AnsfStore,
    /// DX: diagnostics and benchmark records, exports in <data>/dx.
    dx: DxStore,
    /// Build, test and run commands the user set for projects.
    overrides: project::Overrides,
    /// Run records, problems lists and failure counts (IDE-05).
    results: results::ResultStore,
    /// Project checkpoint stores (IDE-06).
    checkpoints: checkpoints::CheckpointStore,
    /// The WSL2 sandbox's last self-test and tool registry (IDE-03).
    sandbox: sandbox::SandboxStore,
    /// Languages and where their compilers are (the IDE settings' registry).
    toolchains: toolchains::ToolchainStore,
}
const CONTROL: &str = "c-00000000000000000000000000000001";

impl Base {
    fn open(data: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(data).map_err(|e| e.to_string())?;
        let control = AnsfStore::open(&data.join("control.sqlite")).map_err(|e| format!("{e:?}"))?;
        if control.create_session(CONTROL, "lu", "Settings and downloads").is_ok() {
            control.start_chapter(CONTROL, "Start").map_err(|e| format!("{e:?}"))?;
        }
        Ok(Self {
            library: ConversationLibrary::open(&data.join("conversations")).map_err(|e| e.to_string())?,
            catalog: Catalog::open(&data.join("models.sqlite"))?,
            journal: EffectJournal::open(&data.join("effects.sqlite")).map_err(|e| format!("{e:?}"))?,
            gate: OriginGate::open(&data.join("origin.sqlite")).map_err(|e| format!("{e:?}"))?,
            governor: Governor::open(&data.join("resources.sqlite")).map_err(|e| e.to_string())?,
            snapshots: SnapshotStore::open(&data.join("snapshots")).map_err(|e| format!("{e:?}"))?,
            environment: EnvironmentStore::open(&data.join("environment.sqlite")).map_err(|e| format!("{e:?}"))?,
            hub: Hub::official(),
            source: bundle_dir().map(|d| EngineSource::with_bundle(&d)).unwrap_or_else(EngineSource::github),
            control,
            dx: DxStore::open(data)?,
            overrides: project::Overrides::open(&data.join("projects.sqlite"))?,
            results: results::ResultStore::open(&data.join("results.sqlite"))?,
            checkpoints: checkpoints::CheckpointStore::open(&data.join("checkpoints")).map_err(|e| e.to_string())?,
            sandbox: { std::fs::create_dir_all(data.join("sandbox")).map_err(|e| e.to_string())?; sandbox::SandboxStore::open(&data.join("sandbox").join("sandbox.sqlite")).map_err(|e| e.to_string())? },
            toolchains: toolchains::ToolchainStore::open(&data.join("toolchains.sqlite"))?,
            data: data.to_path_buf(),
        })
    }

    /// Record a click as the user's instruction; returns its turn ID.
    fn instruction(&self, text: &str) -> Result<String, String> {
        let turn = new_id('g');
        self.control
            .append_host_chat_event(CONTROL, &LiveEvent { event_id: new_id('e'), kind: LiveKind::User, text: text.into(), user_turn_id: Some(turn.clone()), legacy_turn_id: None, generation_id: None })
            .map_err(|e| format!("{e:?}"))?;
        Ok(turn)
    }

    fn workspace(&self) -> PathBuf {
        let p = self.catalog.setting("workspace").map(PathBuf::from).unwrap_or_else(|| self.data.join("workspace"));
        let _ = std::fs::create_dir_all(&p);
        p
    }
}

/// Development builds keep their own data (never the owner's real Lu data).
fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("LU_DATA") {
        return PathBuf::from(d);
    }
    let base = if cfg!(windows) { std::env::var_os("LOCALAPPDATA") } else { std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share").into_os_string()) };
    // The installed Lu has its own folder; development builds never use it.
    let name = match (cfg!(feature = "installed"), cfg!(windows)) {
        (true, true) => "Lu",
        (true, false) => "lu",
        (false, true) => "Lu-Dev",
        (false, false) => "lu-dev",
    };
    PathBuf::from(base.unwrap_or_default()).join(name)
}

/// The pinned engines and runtime packs that came with Lu's installer
/// (`<install folder>/bundled`), if any.
fn bundle_dir() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.join("bundled");
    dir.is_dir().then_some(dir)
}

/// Each window keeps its own web storage in Lu's data folder, so the
/// installed Lu and development builds never share settings.
fn webview_data<'a, M: Manager<tauri::Wry>>(b: WebviewWindowBuilder<'a, tauri::Wry, M>) -> WebviewWindowBuilder<'a, tauri::Wry, M> {
    if cfg!(feature = "installed") {
        b.data_directory(data_dir().join("webview"))
    } else {
        b
    }
}

/// First start of an installed Lu: install the engines that came with it,
/// from the bundled archives, through the same checks as a download
/// (SHA-256 against the pins, smoke test, GPU check). Runs once; later
/// starts find them installed and do nothing.
fn setup_bundled(app: AppHandle, base: &'static Base) {
    let Some(dir) = bundle_dir() else { return };
    let source = EngineSource::with_bundle(&dir);
    let rec = Recorder::new(&base.control, &base.journal, CONTROL);
    let Ok(store) = EngineStore::open(&base.data.join("engines"), shipped_pins(), &source, &rec, &base.gate, &base.governor) else { return };
    let installed = store.installed().unwrap_or_default();
    let have_pack = |name: &str| store.installed_packs().unwrap_or_default().iter().any(|(n, _, _)| n == name);
    let gpus = measure(None).gpus;
    let packs: Vec<_> = shipped_packs().into_iter().filter(|p| dir.join("packs").join(&p.name).is_dir() && !have_pack(&p.name) && gpus.iter().any(|g| p.serves(&g.name))).collect();
    let pins: Vec<_> = store.pins().iter().filter(|p| dir.join(&p.asset).is_file() && !installed.iter().any(|b| b.variant == p.variant)).cloned().collect();
    if packs.is_empty() && pins.is_empty() {
        return;
    }
    let Ok(turn) = base.instruction("Set up the engines that came with Lu") else { return };
    let emit = |id: &str, v: Value| {
        let key = format!("engine:{id}");
        if v.get("finished").is_some() || v.get("error").is_some() {
            transfer(&key, None);
        } else {
            let mut t = v.clone();
            t["kind"] = json!("engine");
            t["id"] = json!(id);
            transfer(&key, Some(t));
        }
        let _ = app.emit("engine-event", v);
    };
    for pack in &packs {
        let id = pack.for_variant.as_str();
        emit(id, json!({"id": id, "stage": "Setting up GPU support files", "done": 0, "total": 1}));
        let mut last = 101;
        let r = store.install_pack_from_folder(&new_id('c'), &turn, pack, &dir.join("packs").join(&pack.name), &mut |d, t| {
            let pct = d * 100 / t.max(1);
            if pct != last {
                last = pct;
                emit(id, json!({"id": id, "stage": "Setting up GPU support files", "done": d, "total": t}));
            }
        });
        if let Err(e) = r {
            emit(id, json!({"id": id, "error": format!("The GPU support files that came with Lu could not be set up: {e}")}));
        }
    }
    // CPU first: it always works, so Lu can load a model even if a GPU build does not.
    let order = |v: Variant| match v {
        Variant::Cpu => 0,
        Variant::Vulkan => 1,
        Variant::Rocm => 2,
    };
    let mut pins = pins;
    pins.sort_by_key(|p| order(p.variant));
    for pin in &pins {
        let id = pin.variant.as_str();
        emit(id, json!({"id": id, "stage": "Setting up", "done": 0, "total": 1}));
        match store.install(&new_id('c'), &turn, pin, true, &AtomicBool::new(false), &mut |_, _| {}) {
            Ok(_) => emit(id, json!({"id": id, "finished": true})),
            Err(e) => emit(id, json!({"id": id, "error": format!("The {} engine that came with Lu could not be set up here: {e}", id)})),
        }
    }
}

// ---------------------------------------------------------------- model thread

#[derive(Debug, Clone, Serialize, Default)]
struct ModelStatus {
    /// `unloaded`, `loading`, `loaded` or `error`.
    state: String,
    model_id: Option<i64>,
    model: Option<String>,
    backend: Option<String>,
    /// 0..1 while loading (an estimate from earlier loads of this model).
    progress: f64,
    message: Option<String>,
    busy: bool,
    /// Reasoning settings the loaded model takes (empty: none).
    reasoning: Vec<String>,
    /// The load was refused for lack of memory; the user may load anyway.
    can_force: bool,
}

/// The memory a model takes, estimated from its file: weights (with the
/// image file), the context cache for its context length, and buffers.
fn estimate_mib(model: &ModelEntry) -> u64 {
    let weights = model.bytes.div_ceil(1024 * 1024);
    let projector = model.projector.as_ref().and_then(|p| std::fs::metadata(p).ok()).map_or(0, |m| m.len().div_ceil(1024 * 1024));
    let kv = gguf::inspect(Path::new(&model.path)).ok().and_then(|i| i.kv_cache_mib(u64::from(model.settings.context))).unwrap_or(weights / 4);
    weights + projector + kv + 512 + weights / 20
}

enum Job {
    /// Load a model; `force` loads even when Lu measured it does not fit.
    Load(i64, bool),
    Unload,
    Send { chat: String, text: String, attachments: Vec<String>, pointers: Vec<Pointer>, reasoning: Option<String> },
    /// A benchmark on the loaded model: `speed` or `memory`.
    Bench(String),
}

/// Downloads and engine installs in progress, so any window or tab that
/// opens later shows them correctly. Keyed by `download:<repo>/<file>` or
/// `engine:<id>`.
static TRANSFERS: Mutex<BTreeMap<String, Value>> = Mutex::new(BTreeMap::new());
fn transfer(key: &str, v: Option<Value>) {
    if let Ok(mut t) = TRANSFERS.lock() {
        match v {
            Some(v) => {
                t.insert(key.to_owned(), v);
            }
            None => {
                t.remove(key);
            }
        }
    }
}
/// The answer being written right now, per conversation, so a conversation
/// reopened mid-answer shows it. Also which conversations are waiting.
static LIVE: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
static WAITING: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The conversation being answered now, and how to stop it.
static CURRENT: Mutex<Option<(String, CancelToken)>> = Mutex::new(None);
/// Waiting messages the user stopped before they started.
static SKIP: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Approvals Lu is waiting for: id -> the user's answer.
static APPROVALS: Mutex<BTreeMap<String, mpsc::Sender<String>>> = Mutex::new(BTreeMap::new());
/// How long Lu waits for an approval before ending the turn.
const APPROVAL_SECONDS: u64 = 120;

struct App {
    base: &'static Base,
    jobs: Mutex<mpsc::Sender<Job>>,
    status: Arc<Mutex<ModelStatus>>,
}

fn set_status(app: &AppHandle, status: &Arc<Mutex<ModelStatus>>, f: impl FnOnce(&mut ModelStatus)) {
    let snapshot = {
        let mut s = status.lock().expect("status");
        f(&mut s);
        s.clone()
    };
    let _ = app.emit("model-status", snapshot);
}

fn variant_of(name: &str) -> Option<Variant> {
    Variant::parse(name)
}

fn model_thread(app: AppHandle, base: &'static Base, status: Arc<Mutex<ModelStatus>>, jobs: mpsc::Receiver<Job>) {
    let mut engine: Option<(LlamaServer, ModelEntry)> = None;
    for job in jobs {
        match job {
            Job::Unload => {
                if let Some((mut e, _)) = engine.take() {
                    let _ = lu_core::resources::Engine::unload(&mut e);
                }
                set_status(&app, &status, |s| *s = ModelStatus { state: "unloaded".into(), ..Default::default() });
            }
            Job::Load(id, force) => {
                if let Some((mut e, _)) = engine.take() {
                    let _ = lu_core::resources::Engine::unload(&mut e);
                }
                let model = match base.catalog.get(id) {
                    // An imported model whose image support file sits next to it: pair them.
                    Ok(mut m) => {
                        if m.projector.is_none() {
                            if let Some(p) = sibling_projector(Path::new(&m.path)) {
                                if base.catalog.set_projector(id, &p).is_ok() {
                                    m.projector = Some(p.to_string_lossy().into_owned());
                                }
                            }
                        }
                        m
                    }
                    Err(e) => {
                        set_status(&app, &status, |s| *s = ModelStatus { state: "error".into(), message: Some(e), ..Default::default() });
                        continue;
                    }
                };
                set_status(&app, &status, |s| *s = ModelStatus { state: "loading".into(), model_id: Some(id), model: Some(model.name.clone()), ..Default::default() });
                let turn = base.instruction(&format!("Load the model {}", model.name)).unwrap_or_default();
                let rec = Recorder::new(&base.control, &base.journal, CONTROL);
                let store = match EngineStore::open(&base.data.join("engines"), shipped_pins(), &base.source, &rec, &base.gate, &base.governor) {
                    Ok(s) => s,
                    Err(e) => {
                        set_status(&app, &status, |s| *s = ModelStatus { state: "error".into(), message: Some(e.to_string()), ..Default::default() });
                        continue;
                    }
                };
                let _ = turn;
                // The backend the user chose for this model, or Lu's order.
                match variant_of(&model.settings.backend) {
                    Some(v) => {
                        let _ = store.pin_model(&model.path, v, None);
                    }
                    None => {
                        let _ = store.unpin_model(&model.path);
                    }
                }
                // Progress estimate from the last successful load of this model.
                let expected_ms = store.records(&model.path).ok().and_then(|r| r.into_iter().find(|x| x.ok).and_then(|x| x.load_ms)).unwrap_or_else(|| 5_000 + model.bytes / 1_500_000);
                let done = Arc::new(AtomicBool::new(false));
                let ticker = {
                    let (app, status, done) = (app.clone(), status.clone(), done.clone());
                    thread::spawn(move || {
                        let start = Instant::now();
                        while !done.load(Ordering::Relaxed) {
                            let frac = (start.elapsed().as_millis() as f64 / expected_ms.max(1) as f64).min(0.95);
                            set_status(&app, &status, |s| s.progress = frac);
                            thread::sleep(Duration::from_millis(200));
                        }
                    })
                };
                let gpu = !measure(None).gpus.is_empty();
                // Does it fit? Measured from its last load with these
                // settings, or estimated from the file (weights + context cache).
                let on_gpu = gpu && model.settings.backend != "cpu";
                let key = format!("{}#ctx{}", model.path, model.settings.context);
                let estimate = estimate_mib(&model);
                let fp = base.governor.measured_footprint(&key).ok().flatten();
                let (need_ram, need_vram) = match (&fp, on_gpu) {
                    (Some(f), _) => (f.ram_mib, f.vram_mib),
                    (None, true) => (1024, estimate),
                    (None, false) => (estimate, 0),
                };
                if !force {
                    let need = resources::Need { ram_mib: need_ram, vram_mib: need_vram, ..Default::default() };
                    match base.governor.admit(&format!("load {}", model.name), &need) {
                        Ok(resources::Admission::Admit) => {}
                        Ok(resources::Admission::Refuse(why)) | Ok(resources::Admission::Unmeasured(why)) => {
                            done.store(true, Ordering::Relaxed);
                            let _ = ticker.join();
                            let gb = |m: u64| format!("{:.1} GB", m as f64 / 1024.0);
                            let what = if on_gpu { format!("about {} of graphics memory", gb(need_vram)) } else { format!("about {} of memory", gb(need_ram)) };
                            let msg = format!(
                                "{} needs {what}{}, more than is free now, so Lu did not load it (loading it could slow the computer to a crawl). Close other programs that use the GPU, pick a smaller version, or lower its context length. Details: {}",
                                model.name,
                                if fp.is_some() { " (measured last time)" } else { " (estimated)" },
                                why.join("; ")
                            );
                            set_status(&app, &status, |s| *s = ModelStatus { state: "error".into(), model_id: Some(id), model: Some(model.name.clone()), message: Some(msg), can_force: true, ..Default::default() });
                            continue;
                        }
                        Err(_) => {}
                    }
                }
                let before = measure(None);
                let settings = RunSettings {
                    context: model.settings.context,
                    gpu_layers: model.settings.gpu_layers,
                    projector: model.projector.as_ref().map(PathBuf::from),
                    ..RunSettings::default()
                };
                let result = load_with_fallback(&store, &model.path, gpu, &settings, &base.data.join("logs"));
                done.store(true, Ordering::Relaxed);
                let _ = ticker.join();
                match result {
                    Ok((server, _failed)) => {
                        // Remember what this load really took, for next time.
                        let after = measure(None);
                        let vram = match (before.gpus.first().and_then(|g| g.used_mib), after.gpus.first().and_then(|g| g.used_mib)) {
                            (Some(a), Some(b)) => b.saturating_sub(a),
                            _ => 0,
                        };
                        let ram = match (before.ram_available_mib, after.ram_available_mib) {
                            (Some(a), Some(b)) => a.saturating_sub(b),
                            _ => 0,
                        };
                        if vram + ram > 256 {
                            let _ = base.governor.record_footprint(&key, ram, vram);
                        }
                        let backend = match server.build.variant {
                            Variant::Rocm => "ROCm",
                            Variant::Vulkan => "Vulkan",
                            Variant::Cpu => "CPU",
                        }
                        .to_owned();
                        let reasoning = reasoning_levels(&server.chat_template().unwrap_or_default()).into_iter().map(str::to_owned).collect();
                        set_status(&app, &status, |s| *s = ModelStatus { state: "loaded".into(), model_id: Some(id), model: Some(model.name.clone()), backend: Some(backend), progress: 1.0, reasoning, ..Default::default() });
                        engine = Some((server, model));
                    }
                    Err(e) => {
                        let msg = plain_load_error(&e.to_string());
                        set_status(&app, &status, |s| *s = ModelStatus { state: "error".into(), model: Some(model.name.clone()), message: Some(msg), ..Default::default() });
                    }
                }
            }
            Job::Bench(kind) => {
                let Some((server, model)) = engine.as_mut() else {
                    let _ = app.emit("dx-event", json!({"kind": kind, "error": "Load a model first."}));
                    continue;
                };
                set_status(&app, &status, |s| s.busy = true);
                let label = model.name.clone();
                let result = if kind == "memory" {
                    let scratch = base.data.join("dx-scratch");
                    let _ = std::fs::create_dir_all(&scratch);
                    base.dx.memory_benchmark(server, &model.path, &dx::memory_set(), &ExactAnswer, 6, &scratch).map(|r| {
                        json!({"run": r.id, "model": label, "backend": r.backend,
                            "arms": r.arms.iter().map(|(a, c, j, t)| json!({"arm": a, "correct": c, "judged": j, "total": t})).collect::<Vec<_>>(),
                            "results": r.results.iter().map(|(a, x)| json!({"arm": a, "task": x.task, "correct": x.correct, "answer": x.answer.chars().take(400).collect::<String>()})).collect::<Vec<_>>()})
                    })
                } else {
                    base.dx.benchmark(server, &model.path, &dx::starter_tasks(), &ExactAnswer, 1024).map(|r| {
                        let (c, j, t) = r.score();
                        json!({"run": r.id, "model": label, "backend": r.backend, "correct": c, "judged": j, "total": t, "speed": r.mean_speed(),
                            "results": r.results.iter().map(|x| json!({"task": x.task, "kind": x.kind, "correct": x.correct, "speed": x.tokens_per_second, "answer": x.answer.chars().take(400).collect::<String>()})).collect::<Vec<_>>()})
                    })
                };
                set_status(&app, &status, |s| s.busy = false);
                let _ = app.emit("dx-event", match result {
                    Ok(mut v) => {
                        v["kind"] = json!(kind);
                        v
                    }
                    Err(e) => json!({"kind": kind, "error": e}),
                });
            }
            Job::Send { chat, text, attachments, pointers, reasoning } => {
                if let Ok(mut w) = WAITING.lock() {
                    if let Some(i) = w.iter().position(|c| *c == chat) {
                        w.remove(i);
                    }
                }
                let skipped = SKIP.lock().map(|mut s| s.iter().position(|c| *c == chat).map(|i| s.remove(i)).is_some()).unwrap_or(false);
                if skipped {
                    let _ = app.emit("chat-event", json!({"chat": chat, "type": "finished", "stopped": "you stopped it before it started"}));
                    continue;
                }
                let _ = app.emit("chat-event", json!({"chat": chat, "type": "started"}));
                let Some((server, model)) = engine.as_mut() else {
                    let _ = app.emit("chat-event", json!({"chat": chat, "type": "error", "text": "Load a model first."}));
                    continue;
                };
                set_status(&app, &status, |s| s.busy = true);
                let cancel = CancelToken::default();
                if let Ok(mut c) = CURRENT.lock() {
                    *c = Some((chat.clone(), cancel.clone()));
                }
                let result = run_turn(&app, base, server, model, &chat, &text, &attachments, &pointers, reasoning.as_deref(), cancel);
                if let Ok(mut c) = CURRENT.lock() {
                    *c = None;
                }
                if let Err(e) = result {
                    let _ = app.emit("chat-event", json!({"chat": chat, "type": "error", "text": e}));
                }
                set_status(&app, &status, |s| s.busy = false);
            }
        }
    }
}

fn plain_load_error(e: &str) -> String {
    if e.contains("no engine build is installed") {
        "No engine is installed yet. Open Models › Engines to install one.".into()
    } else if e.contains("Not started") || e.contains("VRAM") {
        format!("Not enough memory to load this model. {e}")
    } else {
        format!("The model could not be loaded. {e}")
    }
}

/// A reasoning setting the UI sent, as the engine names it.
fn reasoning_static(r: Option<&str>) -> Option<&'static str> {
    match r? {
        "off" => Some("off"),
        "on" => Some("on"),
        other => lu_core::engines::EFFORTS.iter().copied().find(|e| *e == other),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_turn(app: &AppHandle, base: &'static Base, server: &mut LlamaServer, model: &ModelEntry, chat: &str, typed: &str, attachments: &[String], pointers: &[Pointer], reasoning: Option<&str>, cancel: CancelToken) -> Result<(), String> {
    // Attached files stay where they are: the message names them (which also
    // lets Lu work in their folders for this message), and images are shown
    // to the model when it can see.
    let mut images = Vec::new();
    let mut text = typed.to_owned();
    let mut notes = Vec::new();
    for a in attachments {
        let p = PathBuf::from(a);
        if is_image(&p) {
            if model.projector.is_some() {
                match image_data_url(&p) {
                    Ok(u) => images.push(u),
                    Err(e) => notes.push(format!("{a}: not shown ({e})")),
                }
            } else {
                notes.push(format!("{a}: this model cannot see images, so it was not shown"));
            }
        }
    }
    // Code the user pointed at in the code view, with the lines they saw
    // and a STALE note if the file changed since.
    for p in pointers {
        let current = std::fs::read_to_string(&p.path).ok();
        text.push_str("\n\n");
        text.push_str(&p.for_model(current.as_deref()));
    }
    if !attachments.is_empty() {
        text.push('\n');
        for a in attachments {
            text.push_str(&format!("\n[Attached] {a}"));
        }
    }
    base.library.note_message(chat, "user", &text).map_err(|e| e.to_string())?;
    for n in notes {
        let _ = app.emit("chat-event", json!({"chat": chat, "type": "note", "text": n}));
    }
    let text = if images.is_empty() { text } else { format!("{text}\n(The attached image{} shown to you with this message.)", if images.len() > 1 { "s are" } else { " is" }) };
    let text = text.as_str();
    let _ = app.emit("library-changed", ());
    let book = base.library.book(chat).map_err(|e| e.to_string())?;
    let rec = Recorder::new(&book, &base.journal, chat);
    let workspace = base.workspace();
    let workspace = std::fs::canonicalize(&workspace).map(|p| PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\").to_owned())).unwrap_or(workspace);
    // Where Lu may work: the workspace, folders the user allowed before, and
    // folders the user names in this very message (their words are the OK).
    let mut roots = vec![workspace.clone()];
    for p in base.catalog.allowed_folders().into_iter().chain(folders_named(text)).chain(attachments.iter().chain(pointers.iter().map(|p| &p.path)).filter_map(|a| Path::new(a).parent().map(Path::to_path_buf))) {
        let p = std::fs::canonicalize(&p).map(|c| PathBuf::from(c.to_string_lossy().trim_start_matches(r"\\?\").to_owned())).unwrap_or(p);
        if !roots.contains(&p) {
            roots.push(p);
        }
    }
    let files = FileAccess::new(&rec, &base.snapshots, &base.gate, WorkingScope::new(&roots).map_err(|e| format!("{e:?}"))?, SnapshotLimits::default());
    let runner = CommandRunner::new(&rec, &base.snapshots, &base.gate, SnapshotLimits::default(), &base.data.join("runner")).map_err(|e| format!("{e:?}"))?;
    let mut config = ChatConfig::new(&workspace);
    config.system_prompt = model.settings.system_prompt.clone().filter(|p| !p.trim().is_empty()).unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_owned());
    config.temperature = model.settings.temperature;
    config.top_p = model.settings.top_p;
    config.reasoning = reasoning_static(reasoning);
    config.images = images;
    config.context_tokens = model.settings.context;
    // With an image file (mmproj) the model can open pictures itself.
    config.vision = model.projector.is_some();
    // Loop protection: the two Settings switches (D8). Automatic (D12): a
    // stuck turn gets notices, then ends by itself; no pause, no click.
    config.tool_loop = ToolLoopMode::from_setting(switch_on(base, "loop_guard_tools"), false);
    config.token_loop = switch_on(base, "loop_guard_tokens");
    // The project in the work folder, detected fresh each turn (a project
    // the model made in the last turn is seen in this one).
    config.project = project::summary(&project_profile_of(base, &workspace));
    // Where the compilers are (the IDE settings' registry), outside the
    // sandbox; inside it the sandbox's own tool list is given below.
    if sandbox::route_for(&workspace).is_none() {
        let reg = toolchains::summary(&base.toolchains.list().unwrap_or_default());
        if !reg.is_empty() {
            config.project.push_str(if config.project.is_empty() { "" } else { "\n" });
            config.project.push_str(&reg);
        }
    }
    // In the sandbox: what is installed there (owner answer IDE-04 Q1).
    if sandbox::route_for(&workspace).is_some() {
        let line = sandbox::registry_line(&base.sandbox.tools(sandbox::DISTRO).unwrap_or_default());
        config.project.push_str(&format!("\n[Lu: this project is in the WSL2 sandbox; commands run there as the user lu, in Linux. Paths inside are like /home/lu/projects/<name>.]{}", if line.is_empty() { String::new() } else { format!("\n{line}") }));
    }
    // Pause and ask: the user has APPROVAL_SECONDS to answer, or the turn ends.
    let approve_chat = chat.to_owned();
    let approve_cancel = cancel.clone();
    let approve = move |ask: &Approval| -> bool {
        let folder = ask.folder.clone().unwrap_or_default();
        let id = new_id('h');
        let (tx, rx) = mpsc::channel();
        if let Ok(mut a) = APPROVALS.lock() {
            a.insert(id.clone(), tx);
        }
        let _ = app.emit("chat-event", json!({"chat": approve_chat, "type": "approval", "id": id, "what": ask.what, "folder": ask.folder, "detail": ask.detail, "reason": ask.reason, "seconds": APPROVAL_SECONDS}));
        let deadline = Instant::now() + Duration::from_secs(APPROVAL_SECONDS);
        let answer = loop {
            if approve_cancel.is_cancelled() {
                break "stopped".to_owned();
            }
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(a) => break a,
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(_) => break "timeout".to_owned(),
            }
        };
        if let Ok(mut a) = APPROVALS.lock() {
            a.remove(&id);
        }
        let ok = answer == "once" || answer == "always";
        if ask.folder.is_none() {
            // An action held by the origin gate: core records the approval.
        } else if answer == "always" {
            let _ = base.instruction(&format!("Allow Lu to work in {folder}"));
            let _ = base.catalog.allow_folder(Path::new(&folder));
        } else if ok {
            let _ = base.instruction(&format!("Allow Lu to work in {folder} for this answer"));
        }
        let _ = app.emit("chat-event", json!({"chat": approve_chat, "type": "approval-done", "id": id, "answer": answer}));
        ok
    };
    // A new user message lifts the no-ping-pong guard of automatic restore.
    let managed = is_managed(base, &workspace);
    if managed {
        let _ = base.checkpoints.set_auto_guard(&workspace, false);
    }
    // IDE-06: a checkpoint before the turn's first change or command.
    let batch_seq = std::cell::Cell::new(None::<i64>);
    let batch_app = app.clone();
    let batch_ws = workspace.clone();
    let batch_label: String = typed.lines().next().unwrap_or("").chars().take(60).collect();
    let before_batch = || {
        if !managed {
            return;
        }
        let ignore = project_profile_of(base, &batch_ws).ignore;
        match base.checkpoints.create(&batch_ws, checkpoints::Kind::BeforeBatch, &format!("Before Lu's changes: {batch_label}"), "the first change or command of an answer", None, None, &ignore) {
            Ok((cp, large)) => {
                batch_seq.set(Some(cp.seq));
                if let Ok(new) = base.checkpoints.newly_not_captured(&batch_ws, &large) {
                    if !new.is_empty() {
                        let _ = batch_app.emit("chat-event", json!({"chat": chat, "type": "note", "text": format!("Not kept in checkpoints (over 50 MB): {}. Restores leave these files alone.", new.join(", "))}));
                    }
                }
                let _ = batch_app.emit("checkpoints-changed", json!({"root": batch_ws.to_string_lossy()}));
            }
            // Lu's own per-file snapshots still apply (IDE-02 section 9).
            Err(e) => {
                let _ = batch_app.emit("chat-event", json!({"chat": chat, "type": "note", "text": format!("The project checkpoint could not be made ({e}); Lu's own file snapshots still apply.")}));
            }
        }
    };
    // The test and error pipeline sees each finished command.
    let results_app = app.clone();
    let results_chat = chat.to_owned();
    let results = move |done: &results::Finished, cwd: &Path, out: Option<&Path>| -> Option<String> { pipeline(&results_app, base, Some(&results_chat), done, cwd, out) };
    // IDE-07: the crash capture environment for each command.
    let run_env = move |cwd: &Path, timeout_s: u64, call_id: &str| capture_env_for(base, cwd, timeout_s, call_id);
    let lp = ChatLoop { recorder: &rec, files: &files, runner: &runner, environment: Some(&base.environment), profile: None, config, cancel, approve: Some(&approve), results: Some(&results), web: None, links: Default::default(), looked_at: Default::default(), toolchains: Some(&base.toolchains), before_batch: Some(&before_batch), run_env: Some(&run_env), batched: Default::default() };
    let chat_id = chat.to_owned();
    if let Ok(mut l) = LIVE.lock() {
        l.insert(chat_id.clone(), String::new());
    }
    let out = lp
        .turn(server, text, &mut |ev| {
            let payload = match ev {
                ChatEvent::Text(t) => {
                    if let Ok(mut l) = LIVE.lock() {
                        l.entry(chat_id.clone()).or_default().push_str(&t);
                    }
                    json!({"chat": chat_id, "type": "text", "text": t})
                }
                ChatEvent::ActionStarted { what, .. } => json!({"chat": chat_id, "type": "action", "text": what}),
                ChatEvent::ActionFinished { ok, what, .. } => json!({"chat": chat_id, "type": "action-done", "ok": ok, "text": what}),
                ChatEvent::Held { what, folder, .. } => match folder {
                    Some(f) => json!({"chat": chat_id, "type": "held", "folder": f, "text": format!("{what} needs a folder Lu has not been allowed to work in: {f}")}),
                    None => json!({"chat": chat_id, "type": "held", "text": format!("{what} was not done: it came after reading outside content.")}),
                },
                ChatEvent::FileTouched { path, changed } => {
                    // Problems found in a file the model just changed are
                    // out of date until a run covers them again.
                    if changed {
                        let _ = base.results.mark_stale(&workspace, std::slice::from_ref(&path));
                        let _ = app.emit("problems-changed", json!({"root": workspace.to_string_lossy()}));
                    }
                    json!({"chat": chat_id, "type": "file", "path": path, "changed": changed})
                }
                ChatEvent::LoopNotice { reason } => json!({"chat": chat_id, "type": "note", "text": format!("Lu told the model to try another way: {reason}.")}),
                ChatEvent::Replace { reason } => {
                    if let Ok(mut l) = LIVE.lock() {
                        l.insert(chat_id.clone(), String::new());
                    }
                    json!({"chat": chat_id, "type": "replace", "text": reason})
                }
                ChatEvent::Done => json!({"chat": chat_id, "type": "done"}),
            };
            let _ = app.emit("chat-event", payload);
        })
        .map_err(|e| e.to_string());
    if let Ok(mut l) = LIVE.lock() {
        l.remove(chat);
    }
    let out = out?;
    base.library.note_message(chat, "assistant", &out.answer).map_err(|e| e.to_string())?;
    // IDE-06 at the end of the turn: the large-change notice, then
    // automatic restore if the project keeps getting worse.
    if let Some(seq) = batch_seq.get() {
        turn_end(app, base, chat, &workspace, seq, typed, out.stopped.as_deref() == Some("you stopped it"));
    }
    let _ = app.emit("chat-event", json!({"chat": chat, "type": "finished", "speed": out.tokens_per_second, "stopped": out.stopped}));
    let _ = app.emit("library-changed", ());
    Ok(())
}

// ---------------------------------------------------------------- commands: conversations

type R<T> = Result<T, String>;
fn s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

#[tauri::command]
fn library(app: State<App>) -> R<Value> {
    let (folders, chats) = app.base.library.list().map_err(s)?;
    Ok(json!({
        "folders": folders.iter().map(|f| json!({"id": f.id, "name": f.name})).collect::<Vec<_>>(),
        "chats": chats.iter().map(|c| json!({"id": c.id, "title": c.title, "folder": c.folder, "updated": c.updated_at})).collect::<Vec<_>>(),
    }))
}
#[tauri::command]
fn new_chat(app: State<App>, folder: Option<i64>) -> R<String> {
    app.base.library.create(folder).map_err(s)
}
#[tauri::command]
fn rename_chat(app: State<App>, id: String, title: String) -> R<()> {
    app.base.library.rename(&id, &title).map_err(s)
}
#[tauri::command]
fn delete_chat(app: State<App>, id: String) -> R<()> {
    app.base.library.delete(&id).map(|_| ()).map_err(s)
}
#[tauri::command]
fn new_folder(app: State<App>, name: String) -> R<i64> {
    app.base.library.create_folder(&name).map_err(s)
}
#[tauri::command]
fn rename_folder(app: State<App>, id: i64, name: String) -> R<()> {
    app.base.library.rename_folder(id, &name).map_err(s)
}
#[tauri::command]
fn delete_folder(app: State<App>, id: i64, with_chats: bool) -> R<()> {
    app.base.library.delete_folder(id, with_chats).map_err(s)
}
#[tauri::command]
fn move_chat(app: State<App>, id: String, folder: Option<i64>) -> R<()> {
    app.base.library.move_to(&id, folder).map_err(s)
}
#[tauri::command]
fn search_chats(app: State<App>, query: String) -> R<Vec<Value>> {
    let hits: Vec<SearchHit> = app.base.library.search(&query, 50).map_err(s)?;
    Ok(hits.into_iter().map(|h| json!({"id": h.chat, "title": h.title, "snippet": h.snippet})).collect())
}
#[tauri::command]
fn chat_messages(app: State<App>, id: String) -> R<Vec<Value>> {
    let m = app.base.library.messages(&id).map_err(s)?;
    Ok(m.into_iter().map(|(role, text)| json!({"role": role, "text": text})).collect())
}
#[tauri::command]
fn trash(app: State<App>) -> R<Vec<Value>> {
    Ok(app.base.library.trashed().map_err(s)?.into_iter().map(|t| json!({"id": t.trash_id, "title": t.title, "deleted": t.deleted_at})).collect())
}
#[tauri::command]
fn restore_chat(app: State<App>, trash_id: String) -> R<String> {
    app.base.library.restore(&trash_id).map_err(s)
}
#[tauri::command]
fn erase_chat(app: State<App>, trash_id: String) -> R<()> {
    app.base.library.empty_trash_item(&trash_id).map_err(s)
}
#[tauri::command]
fn send_message(handle: AppHandle, app: State<App>, chat: String, text: String, attachments: Option<Vec<String>>, pointers: Option<Vec<Pointer>>, reasoning: Option<String>) -> R<()> {
    let attachments = attachments.unwrap_or_default();
    let pointers = pointers.unwrap_or_default();
    if text.trim().is_empty() && attachments.is_empty() && pointers.is_empty() {
        return Err("nothing to send".into());
    }
    let busy = app.status.lock().map_err(s)?.busy || !WAITING.lock().map_err(s)?.is_empty();
    WAITING.lock().map_err(s)?.push(chat.clone());
    if busy {
        let _ = handle.emit("chat-event", json!({"chat": chat, "type": "queued"}));
    }
    app.jobs.lock().map_err(s)?.send(Job::Send { chat, text, attachments, pointers, reasoning }).map_err(s)
}

/// Stop the answer being written in a conversation (or its waiting message).
#[tauri::command]
fn stop_chat(chat: String) -> R<()> {
    if let Some((c, token)) = CURRENT.lock().map_err(s)?.as_ref() {
        if *c == chat {
            token.cancel();
            return Ok(());
        }
    }
    if WAITING.lock().map_err(s)?.contains(&chat) {
        SKIP.lock().map_err(s)?.push(chat);
    }
    Ok(())
}

/// The user's answer to an approval: `once`, `always` or `deny`.
#[tauri::command]
fn answer_approval(id: String, choice: String) -> R<()> {
    if !matches!(choice.as_str(), "once" | "always" | "deny" | "continue" | "stop") {
        return Err("unknown answer".into());
    }
    let tx = APPROVALS.lock().map_err(s)?.get(&id).cloned().ok_or("This question is no longer waiting.")?;
    tx.send(choice).map_err(s)
}

/// What a conversation is doing now: its answer so far, or that it waits.
#[tauri::command]
fn chat_live(id: String) -> R<Value> {
    let text = LIVE.lock().map_err(s)?.get(&id).cloned();
    let waiting = WAITING.lock().map_err(s)?.contains(&id);
    Ok(json!({"writing": text.is_some(), "text": text, "waiting": waiting}))
}

// ---------------------------------------------------------------- commands: models

#[tauri::command]
fn model_status(app: State<App>) -> R<ModelStatus> {
    Ok(app.status.lock().map_err(s)?.clone())
}
#[tauri::command]
fn load_model(app: State<App>, id: i64, force: Option<bool>) -> R<()> {
    app.jobs.lock().map_err(s)?.send(Job::Load(id, force.unwrap_or(false))).map_err(s)
}
#[tauri::command]
fn unload_model(app: State<App>) -> R<()> {
    app.jobs.lock().map_err(s)?.send(Job::Unload).map_err(s)
}
#[tauri::command]
fn models(app: State<App>) -> R<Vec<ModelEntry>> {
    app.base.catalog.list()
}
#[tauri::command]
fn save_model_settings(app: State<App>, id: i64, settings: ModelSettings) -> R<()> {
    app.base.catalog.set_settings(id, &settings)
}
#[tauri::command]
fn rename_model(app: State<App>, id: i64, name: String) -> R<()> {
    app.base.catalog.rename(id, &name)
}
#[tauri::command]
fn remove_model(app: State<App>, id: i64) -> R<()> {
    app.base.catalog.remove(id)
}

/// Delete a downloaded model's files from disk (and take it off the list).
/// Imported models live in the user's own folders; Lu never deletes those.
#[tauri::command]
fn delete_model(handle: AppHandle, app: State<App>, id: i64) -> R<u64> {
    let m = app.base.catalog.get(id)?;
    let models_dir = app.base.data.join("models");
    let path = PathBuf::from(&m.path);
    if m.source != "downloaded" || !path.starts_with(&models_dir) {
        return Err("This model was imported from your own folder, so Lu will not delete its file. Use Remove to take it off the list.".into());
    }
    if app.status.lock().map_err(s)?.model_id == Some(id) {
        return Err("Unload this model first.".into());
    }
    app.base.instruction(&format!("Delete the model files of {}", m.name))?;
    let mut freed = 0;
    let mut gone = vec![path.clone()];
    if let Some(p) = m.projector.as_ref().map(PathBuf::from).filter(|p| p.starts_with(&models_dir)) {
        gone.push(p);
    }
    // Split models: every shard next to the first one.
    if let (Some(dir), Some(stem)) = (path.parent(), path.file_name().and_then(|n| n.to_str()).and_then(|n| n.split("-00001-of-").next())) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n != stem && n.starts_with(stem) && n.contains("-of-") && n.ends_with(".gguf") && !gone.contains(&e.path()) {
                    gone.push(e.path());
                }
            }
        }
    }
    for p in &gone {
        if let Ok(md) = std::fs::metadata(p) {
            std::fs::remove_file(p).map_err(|e| format!("Could not delete {}: {e}", p.display()))?;
            freed += md.len();
        }
    }
    app.base.catalog.remove(id)?;
    let _ = handle.emit("models-changed", ());
    Ok(freed)
}

/// Add a GGUF file the user already has (it stays where it is).
#[tauri::command]
fn import_model(app: State<App>, path: String) -> R<i64> {
    let p = PathBuf::from(path.trim().trim_matches('"'));
    let info = gguf::inspect(&p).map_err(|e| format!("This is not a model file Lu can use: {e}"))?;
    if info.is_projector() {
        return Err("This is a vision projector, not a model. Import the model, then pair the projector in its settings.".into());
    }
    if info.architecture.as_deref().is_some_and(|a| a.ends_with("mtp") || a.ends_with("_mtp")) || p.file_name().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with("mtp")) {
        return Err("This file is a draft head for faster generation (MTP). It only works next to its main model and cannot be loaded on its own.".into());
    }
    let name = info.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| p.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    app.base.catalog.add(&p, &name, info.architecture.as_deref(), info.context_length, info.file_bytes, "imported", None, sibling_projector(&p).as_deref())
}

/// Model files found in LM Studio's folder (or another folder), to import.
#[tauri::command]
async fn scan_models(folder: Option<String>) -> R<Vec<Value>> {
    let dir = folder.map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default()).join(".lmstudio").join("models"));
    Ok(find_gguf(&dir, 500)
        .into_iter()
        .map(|p| json!({"path": p.to_string_lossy(), "name": p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "bytes": std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0)}))
        .collect())
}

// ---------------------------------------------------------------- commands: Hugging Face

#[tauri::command]
async fn hf_search(app: State<'_, App>, query: String) -> R<Vec<Value>> {
    let leads = app.base.hub.search(&query, 30).map_err(s)?;
    Ok(leads.into_iter().map(|l| json!({"repo": l.repo_id, "license": l.license, "downloads": l.downloads, "likes": l.likes, "unavailable": l.unavailable})).collect())
}
/// What Discover shows before any search: GGUF models trending on the Hub.
#[tauri::command]
async fn hf_recommended(app: State<'_, App>) -> R<Vec<Value>> {
    let leads = app.base.hub.recommended(30).map_err(s)?;
    Ok(leads.into_iter().map(|l| json!({"repo": l.repo_id, "license": l.license, "downloads": l.downloads, "likes": l.likes, "unavailable": l.unavailable})).collect())
}
/// A model's card (README) at the reviewed commit, cleaned for display.
#[tauri::command]
async fn hf_card(app: State<'_, App>, repo: String, revision: String) -> R<String> {
    app.base.hub.model_card(&repo, &revision).map_err(s)
}
#[tauri::command]
async fn hf_files(app: State<'_, App>, repo: String) -> R<Value> {
    let r = app.base.hub.review(&repo, None).map_err(s)?;
    Ok(json!({
        "repo": r.repo_id, "revision": r.revision, "license": r.license, "unavailable": r.unavailable,
        "choices": r.choices.iter().map(|c| json!({"label": c.label, "quant": c.quant, "bytes": c.total_bytes, "files": c.files.iter().map(|f| json!({"path": f.path, "bytes": f.bytes, "sha256": f.sha256})).collect::<Vec<_>>()})).collect::<Vec<_>>(),
        "projectors": r.projectors.iter().map(|f| json!({"path": f.path, "bytes": f.bytes, "sha256": f.sha256})).collect::<Vec<_>>(),
    }))
}
#[derive(serde::Deserialize)]
struct FileArg {
    path: String,
    bytes: u64,
    sha256: String,
}
#[tauri::command]
fn hf_download(handle: AppHandle, app: State<App>, repo: String, revision: String, files: Vec<FileArg>, projector: Option<FileArg>) -> R<()> {
    let base = app.base;
    let lead = |f: FileArg| FileLead { path: f.path, bytes: f.bytes, sha256: f.sha256 };
    let req = InstallRequest { repo_id: repo.clone(), revision, files: files.into_iter().map(lead).collect(), projector: projector.map(lead) };
    let names: Vec<String> = req.files.iter().chain(req.projector.as_ref()).map(|f| f.path.clone()).collect();
    // The click is the user's instruction: name exactly what is installed.
    let summary = format!("install model {}@{}: {}", req.repo_id, &req.revision[..req.revision.len().min(12)], names.join(", "));
    let turn = base.instruction(&format!("Download {summary}"))?;
    let total: u64 = req.files.iter().chain(req.projector.as_ref()).map(|f| f.bytes).sum();
    let key = format!("download:{}/{}", repo, names.first().cloned().unwrap_or_default());
    let history = base.catalog.download_started(&repo, &names.join(", "), total)?;
    let first_file = names.first().cloned().unwrap_or_default();
    transfer(&key, Some(json!({"kind": "download", "repo": repo, "file": first_file, "done": 0, "total": total})));
    let _ = handle.emit("download-event", json!({"repo": repo, "file": first_file, "done": 0, "total": total, "started": true}));
    thread::spawn(move || {
        let rec = Recorder::new(&base.control, &base.journal, CONTROL);
        let emit = |v: Value| {
            let _ = handle.emit("download-event", v);
        };
        let result = ModelInstaller::new(&base.data.join("models"), &base.hub, &rec, &base.gate, &base.governor).and_then(|inst| {
            let mut last = 0u64;
            inst.install(&new_id('c'), &turn, &req, &AtomicBool::new(false), &mut |file, done, total| {
                let pct = done * 1000 / total.max(1);
                if pct != last {
                    last = pct;
                    let v = json!({"kind": "download", "repo": repo, "file": file, "first": first_file, "done": done, "total": total});
                    transfer(&key, Some(v.clone()));
                    emit(v);
                }
            })
        });
        match result {
            Ok(installed) => {
                let first = &installed.model[0];
                let name = first.info.name.clone().unwrap_or_else(|| first.repo_file.clone());
                let _ = base.catalog.add(&first.path, &name, first.info.architecture.as_deref(), first.info.context_length, installed.model.iter().map(|f| f.bytes).sum(), "downloaded", Some(&repo), installed.projector.as_ref().map(|p| p.path.as_path()));
                transfer(&key, None);
                let _ = base.catalog.download_ended(history, true, None);
                emit(json!({"repo": repo, "file": first_file, "finished": true}));
            }
            Err(e) => {
                transfer(&key, None);
                let _ = base.catalog.download_ended(history, false, Some(&e.to_string()));
                emit(json!({"repo": repo, "file": first_file, "error": e.to_string()}));
            }
        }
    });
    Ok(())
}

// ---------------------------------------------------------------- commands: engines

#[tauri::command]
async fn engines(app: State<'_, App>) -> R<Value> {
    let base = app.base;
    let rec = Recorder::new(&base.control, &base.journal, CONTROL);
    let store = EngineStore::open(&base.data.join("engines"), shipped_pins(), &base.source, &rec, &base.gate, &base.governor).map_err(s)?;
    let installed = store.installed().map_err(s)?;
    let packs = store.installed_packs().map_err(s)?;
    let gpus = measure(None).gpus;
    let names = |v: Variant| match v {
        Variant::Rocm => "ROCm",
        Variant::Vulkan => "Vulkan",
        Variant::Cpu => "CPU",
    };
    let rows: Vec<Value> = [Variant::Rocm, Variant::Vulkan, Variant::Cpu]
        .iter()
        .map(|&v| {
            let active = installed.iter().find(|b| b.variant == v && b.active);
            let pin = store.pins().iter().find(|p| p.variant == v);
            let versions: Vec<String> = installed.iter().filter(|b| b.variant == v).map(|b| b.version.clone()).collect();
            json!({
                "id": v.as_str(), "name": names(v),
                "installed": active.map(|b| b.version.clone()),
                "versions": versions,
                "available": pin.map(|p| p.version.clone()),
                "size": pin.map(|p| p.bytes),
                "needs_pack": v == Variant::Rocm && !packs.iter().any(|(_, pv, _)| *pv == Variant::Rocm),
            })
        })
        .collect();
    Ok(json!({"engines": rows, "gpus": gpus.iter().map(|g| json!({"name": g.name, "total": g.total_mib, "used": g.used_mib})).collect::<Vec<_>>()}))
}

#[tauri::command]
fn install_engine(handle: AppHandle, app: State<App>, variant: String) -> R<()> {
    let base = app.base;
    let v = Variant::parse(&variant).ok_or("unknown engine")?;
    let turn = base.instruction(&format!("Install the {} engine", v.as_str()))?;
    thread::spawn(move || {
        let key = format!("engine:{}", v.as_str());
        let emit = |x: Value| {
            if x.get("finished").is_some() || x.get("error").is_some() {
                transfer(&key, None);
            } else {
                let mut t = x.clone();
                t["kind"] = json!("engine");
                t["id"] = json!(v.as_str());
                transfer(&key, Some(t));
            }
            let _ = handle.emit("engine-event", x);
        };
        emit(json!({"id": v.as_str(), "stage": "Starting", "done": 0, "total": 1}));
        let rec = Recorder::new(&base.control, &base.journal, CONTROL);
        let result = (|| -> Result<(), String> {
            let store = EngineStore::open(&base.data.join("engines"), shipped_pins(), &base.source, &rec, &base.gate, &base.governor).map_err(s)?;
            if v == Variant::Rocm && store.runtime_dirs(Variant::Rocm).map_err(s)?.is_empty() {
                let gpus = measure(None).gpus;
                let pack = shipped_packs().into_iter().find(|p| gpus.iter().any(|g| p.serves(&g.name))).ok_or("This GPU has no ROCm support pack in Lu yet.")?;
                let mut last = 101;
                store
                    .install_pack(&new_id('c'), &turn, &pack, None, &AtomicBool::new(false), &mut |d, t| {
                        let pct = d * 100 / t.max(1);
                        if pct != last {
                            last = pct;
                            emit(json!({"id": "rocm", "stage": "GPU support files", "done": d, "total": t}));
                        }
                    })
                    .map_err(s)?;
            }
            let pin = store.pins().iter().find(|p| p.variant == v).cloned().ok_or("no build for this computer")?;
            let mut last = 101;
            store
                .install(&new_id('c'), &turn, &pin, true, &AtomicBool::new(false), &mut |d, t| {
                    let pct = d * 100 / t.max(1);
                    if pct != last {
                        last = pct;
                        emit(json!({"id": v.as_str(), "stage": "Engine", "done": d, "total": t}));
                    }
                })
                .map_err(s)?;
            Ok(())
        })();
        match result {
            Ok(()) => emit(json!({"id": v.as_str(), "finished": true})),
            Err(e) => emit(json!({"id": v.as_str(), "error": e})),
        }
    });
    Ok(())
}

#[tauri::command]
fn rollback_engine(app: State<App>, variant: String) -> R<String> {
    let base = app.base;
    let v = Variant::parse(&variant).ok_or("unknown engine")?;
    let rec = Recorder::new(&base.control, &base.journal, CONTROL);
    let store = EngineStore::open(&base.data.join("engines"), shipped_pins(), &base.source, &rec, &base.gate, &base.governor).map_err(s)?;
    store.rollback(v).map(|b| b.version).map_err(s)
}

// ---------------------------------------------------------------- commands: app

#[tauri::command]
fn app_settings(app: State<App>) -> R<Value> {
    Ok(json!({"workspace": app.base.workspace().to_string_lossy(), "data": app.base.data.to_string_lossy(), "allowed": app.base.catalog.allowed_folders(),
        "loop_guard_tools": switch_on(app.base, "loop_guard_tools"), "loop_guard_tokens": switch_on(app.base, "loop_guard_tokens")}))
}
/// A Settings switch that is on unless the user turned it off.
fn switch_on(base: &Base, key: &str) -> bool {
    base.catalog.setting(key).as_deref() != Some("off")
}
/// Turn one of the two loop-protection switches on or off (D8).
#[tauri::command]
fn set_loop_guard(app: State<App>, which: String, on: bool) -> R<()> {
    let key = match which.as_str() {
        "tools" => "loop_guard_tools",
        "tokens" => "loop_guard_tokens",
        _ => return Err("unknown switch".into()),
    };
    app.base.catalog.set_setting(key, if on { "on" } else { "off" })
}
// ---------------------------------------------------------------- pasted pictures

/// A picture pasted into the message box (a screenshot), saved under Lu's
/// data folder so it can go with the message like a dropped file.
#[tauri::command]
fn save_pasted(app: State<App>, data: String, kind: String) -> R<String> {
    use base64::Engine as _;
    let ext = match kind.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        _ => return Err("Only pictures can be pasted (PNG, JPEG, WebP, GIF or BMP).".into()),
    };
    let bytes = base64::engine::general_purpose::STANDARD.decode(data.trim()).map_err(|e| format!("The pasted picture could not be read: {e}"))?;
    if bytes.len() > 20 * 1024 * 1024 {
        return Err("The pasted picture is larger than 20 MB.".into());
    }
    let dir = app.base.data.join("pasted");
    std::fs::create_dir_all(&dir).map_err(s)?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let path = dir.join(format!("screenshot-{stamp}.{ext}"));
    std::fs::write(&path, &bytes).map_err(s)?;
    Ok(path.to_string_lossy().into_owned())
}

fn toolchain_json(t: &toolchains::Toolchain) -> Value {
    json!({"id": t.id, "language": t.language, "name": t.name, "path": t.path, "version": t.version, "source": t.source.as_str()})
}

/// The compiler registry, for the IDE settings' Languages tab.
#[tauri::command]
fn toolchains_list(app: State<App>) -> R<Value> {
    Ok(Value::Array(app.base.toolchains.list()?.iter().map(toolchain_json).collect()))
}

/// Look for installed compilers again.
#[tauri::command]
async fn toolchains_detect(app: State<'_, App>) -> R<usize> {
    app.base.toolchains.detect()
}

/// The user adds or edits a row: the program is checked and its version read.
#[tauri::command]
fn toolchain_save(app: State<App>, id: Option<i64>, language: String, name: String, path: String) -> R<Value> {
    let t = app.base.toolchains.save(id, &language, &name, &path, toolchains::Source::User)?;
    Ok(toolchain_json(&t))
}

#[tauri::command]
fn toolchain_remove(app: State<App>, id: i64) -> R<()> {
    app.base.toolchains.remove(id)
}

/// The conversation open in the main window, so the Code window always
/// knows it (window messages alone were missed when it opened late).
static OPEN_CHAT: Mutex<Option<String>> = Mutex::new(None);

#[tauri::command]
fn set_open_chat(id: Option<String>) -> R<()> {
    *OPEN_CHAT.lock().map_err(s)? = id;
    Ok(())
}

#[tauri::command]
fn open_chat_id() -> R<Option<String>> {
    Ok(OPEN_CHAT.lock().map_err(s)?.clone())
}

/// The paperclip in the message box: the Windows file picker. Async, so the
/// dialog does not block Lu's window.
#[tauri::command]
async fn pick_files() -> R<Vec<String>> {
    let picked = rfd::AsyncFileDialog::new().set_title("Attach files").pick_files().await;
    Ok(picked.unwrap_or_default().into_iter().map(|f| f.path().to_string_lossy().into_owned()).collect())
}

/// The pictures saved in the pasted folder: (files, bytes).
fn pasted_files(base: &Base) -> Vec<(PathBuf, u64)> {
    std::fs::read_dir(base.data.join("pasted"))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("screenshot-") && e.path().is_file())
                .map(|e| (e.path(), e.metadata().map(|m| m.len()).unwrap_or(0)))
                .collect()
        })
        .unwrap_or_default()
}

/// How many pasted pictures there are, how much space they take, and where.
#[tauri::command]
fn pasted_info(app: State<App>) -> R<Value> {
    let files = pasted_files(app.base);
    Ok(json!({"count": files.len(), "bytes": files.iter().map(|(_, b)| b).sum::<u64>(), "path": app.base.data.join("pasted").to_string_lossy()}))
}

/// Open the pasted folder in Explorer.
#[tauri::command]
fn pasted_open(app: State<App>) -> R<()> {
    let dir = app.base.data.join("pasted");
    std::fs::create_dir_all(&dir).map_err(s)?;
    std::process::Command::new("explorer.exe").arg(&dir).spawn().map_err(s)?;
    Ok(())
}

/// Delete every pasted picture (the user confirmed in the window). Only
/// Lu's own screenshot files in that folder are touched.
#[tauri::command]
fn pasted_clear(app: State<App>) -> R<Value> {
    let files = pasted_files(app.base);
    app.base.instruction(&format!("Delete the {} pasted pictures", files.len()))?;
    let mut removed = 0;
    let mut freed = 0;
    for (p, b) in &files {
        if std::fs::remove_file(p).is_ok() {
            removed += 1;
            freed += b;
        }
    }
    Ok(json!({"removed": removed, "bytes": freed, "left": files.len() - removed}))
}

// ---------------------------------------------------------------- commands: code view

/// Folders the code view does not list (build output, caches, Git's own).
const CODE_SKIP: [&str; 9] = [".git", "target", "node_modules", "__pycache__", ".venv", "venv", ".mypy_cache", ".pytest_cache", ".lu"];

/// One folder's entries, folders first. Reading only; nothing changes.
#[tauri::command]
fn code_files(app: State<App>, dir: Option<String>) -> R<Value> {
    let dir = dir.map(PathBuf::from).unwrap_or_else(|| app.base.workspace());
    let mut entries: Vec<(bool, String, String)> = std::fs::read_dir(&dir)
        .map_err(s)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let is_dir = e.file_type().ok()?.is_dir();
            (!(is_dir && CODE_SKIP.contains(&name.as_str()))).then(|| (is_dir, name, e.path().to_string_lossy().into_owned()))
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
    let mut roots: Vec<String> = std::iter::once(app.base.workspace()).chain(app.base.catalog.allowed_folders()).map(|p| p.to_string_lossy().into_owned()).collect();
    if sandbox::route_for(&sandbox::host_path(sandbox::DISTRO, "/home/lu")).is_some() {
        roots.push(sandbox::host_path(sandbox::DISTRO, "/home/lu/projects").to_string_lossy().into_owned());
    }
    Ok(json!({
        "dir": dir.to_string_lossy(),
        "parent": dir.parent().map(|p| p.to_string_lossy().into_owned()),
        "roots": roots,
        "entries": entries.into_iter().take(2000).map(|(d, n, p)| json!({"name": n, "path": p, "dir": d})).collect::<Vec<_>>(),
    }))
}

/// A file for the code view: its text, colouring language and definitions.
#[tauri::command]
fn code_open(path: String) -> R<Value> {
    let p = PathBuf::from(&path);
    let meta = std::fs::metadata(&p).map_err(|e| format!("{path}: {e}"))?;
    if meta.len() > code::MAX_VIEW_BYTES {
        return Err(format!("{} is larger than {} MB; the code view opens smaller files.", p.display(), code::MAX_VIEW_BYTES / 1024 / 1024));
    }
    let bytes = std::fs::read(&p).map_err(s)?;
    if bytes.iter().take(8000).any(|b| *b == 0) {
        return Err(format!("{} is not a text file.", p.display()));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let symbols: Vec<Value> = code::symbols(&p, &text).into_iter().map(|s| json!({"name": s.name, "kind": s.kind, "start": s.start_line, "end": s.end_line})).collect();
    Ok(json!({"path": path, "text": text, "lang": code::view_language(&p), "symbols": symbols, "sha256": code::sha256_hex(&bytes)}))
}

/// The conversation's checkpoints, newest first, each named by the message
/// that asked for it.
#[tauri::command]
fn code_timeline(app: State<App>, chat: String) -> R<Value> {
    let book = app.base.library.book(&chat).map_err(s)?;
    let list = code::timeline(&book, &chat)?;
    // Generated files (caches, build output) are not shown: they are not
    // what the answer did, and they come back on the next run anyway.
    let generated = |path: &str| {
        let parts: Vec<&str> = path.split(['/', '\\']).collect();
        project::RECIPES.iter().flat_map(|r| r.ignore.iter()).any(|pat| parts.iter().any(|p| project::glob(pat, p)))
    };
    Ok(Value::Array(
        list.into_iter()
            .map(|mut c| {
                c.files.retain(|f| !generated(&f.path));
                c
            })
            .filter(|c| !c.files.is_empty())
            .map(|c| {
                let asked = book.authenticated_chat_turn(&chat, &c.turn_id).ok().flatten().map(|(t, _)| t).unwrap_or_default();
                let asked: String = asked.lines().next().unwrap_or("").chars().take(120).collect();
                json!({
                    "turn": c.turn_id, "restore": c.is_restore, "asked": asked,
                    "files": c.files.iter().map(|f| json!({"path": f.path, "made": f.before.is_none(), "removed": f.after.is_none(), "kept": f.snapshot_ref.is_some()})).collect::<Vec<_>>(),
                })
            })
            .collect(),
    ))
}

/// Put files back as they were before one answer: all of them, or one.
/// The click is the user's instruction, recorded in the conversation (so
/// the model knows), and the restore can itself be undone.
#[tauri::command]
fn code_restore(handle: AppHandle, app: State<App>, chat: String, turn: String, path: Option<String>) -> R<Value> {
    if LIVE.lock().map_err(s)?.contains_key(&chat) {
        return Err("Lu is still answering in this conversation. Stop it or wait, then restore.".into());
    }
    let base = app.base;
    let book = base.library.book(&chat).map_err(s)?;
    let checkpoint = code::timeline(&book, &chat)?.into_iter().find(|c| c.turn_id == turn).ok_or("That checkpoint is no longer in this conversation.")?;
    let what = match &path {
        Some(p) => Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.clone()),
        None => format!("{} file{}", checkpoint.files.len(), if checkpoint.files.len() == 1 { "" } else { "s" }),
    };
    let text = format!("Restore {what} to how {} before the answer to: {}", if path.is_some() { "it was" } else { "they were" }, book.authenticated_chat_turn(&chat, &turn).ok().flatten().map(|(t, _)| t.lines().next().unwrap_or("").chars().take(120).collect::<String>()).unwrap_or_default());
    base.library.note_message(&chat, "user", &text).map_err(s)?;
    let user_turn = new_id('g');
    book.append_host_chat_event(&chat, &LiveEvent { event_id: new_id('e'), kind: LiveKind::User, text: text.clone(), user_turn_id: Some(user_turn.clone()), legacy_turn_id: None, generation_id: None }).map_err(|e| format!("{e:?}"))?;
    let rec = Recorder::new(&book, &base.journal, &chat);
    let r = code::restore_checkpoint(&rec, &base.snapshots, &user_turn, &checkpoint, path.as_deref())?;
    let name = |v: &[String]| v.iter().map(|p| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()).collect::<Vec<_>>().join(", ");
    let mut said = Vec::new();
    if !r.restored.is_empty() {
        said.push(format!("Put back: {}.", name(&r.restored)));
    }
    if !r.removed.is_empty() {
        said.push(format!("Moved to Lu's trash (the answer had made them): {}.", name(&r.removed)));
    }
    if !r.unchanged.is_empty() {
        said.push(format!("Already as before: {}.", name(&r.unchanged)));
    }
    for (p, e) in &r.failed {
        said.push(format!("Not restored: {p} ({e})."));
    }
    said.push("This restore is a checkpoint too, so it can be undone from the code view.".into());
    let summary = said.join("\n");
    base.library.note_message(&chat, "assistant", &summary).map_err(s)?;
    let _ = handle.emit("library-changed", ());
    let _ = handle.emit("code-changed", json!({"chat": chat}));
    Ok(json!({"summary": summary, "failed": r.failed.len()}))
}

/// The user pointed at lines in the code view: attach them to the next
/// message of the conversation.
#[tauri::command]
fn code_point(handle: AppHandle, app: State<App>, chat: Option<String>, path: String, start: usize, end: usize) -> R<Value> {
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    // Without a conversation (the next message starts one) there is no
    // checkpoint to name yet.
    let version = match &chat {
        Some(c) => code::latest_checkpoint(&app.base.library.book(c).map_err(s)?, c, &path),
        None => None,
    };
    let p = Pointer::new(Path::new(&path), &text, start, end, version);
    let name = Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lines = if p.start_line == p.end_line { format!("{}", p.start_line) } else { format!("{}–{}", p.start_line, p.end_line) };
    let label = match &p.symbol {
        Some((n, _)) => format!("{name}:{lines} · {n}"),
        None => format!("{name}:{lines}"),
    };
    let _ = handle.emit("pointer-added", json!({"chat": chat, "pointer": p, "label": label}));
    if let Some(w) = handle.get_webview_window("main") {
        let _ = w.set_focus();
    }
    Ok(json!({"label": label}))
}

// ---------------------------------------------------------------- commands: projects

/// Detect a folder's project, with the user's own commands applied.
fn project_profile_of(base: &Base, root: &Path) -> project::Profile {
    let mut p = if sandbox::route_for(root).is_some() {
        // Inside the sandbox: what is installed there, not on this PC.
        let tools = base.sandbox.tools(sandbox::DISTRO).unwrap_or_default();
        project::detect(root, &|tool| Some(tools.iter().any(|t| t.name == tool)))
    } else {
        project::detect(root, &|tool| Some(base.toolchains.has(tool) || lu_core::environment::find_on_path(tool).is_some()))
    };
    let _ = base.overrides.apply(&mut p);
    p
}

/// What Lu detected in a folder (the work folder by default).
#[tauri::command]
fn project_profile(app: State<App>, dir: Option<String>) -> R<Value> {
    let root = dir.map(PathBuf::from).unwrap_or_else(|| app.base.workspace());
    let p = project_profile_of(app.base, &root);
    Ok(json!({
        "root": p.root.to_string_lossy(),
        "notes": p.notes,
        "summary": project::summary(&p),
        "components": p.components.iter().map(|c| json!({
            "language": c.language, "folder": c.folder, "tool": c.tool, "markers": c.markers, "pin": c.pin,
            "prepare": c.prepare, "build": c.build, "test": c.test, "run": c.run, "needs": c.needs, "tool_found": c.tool_found,
            "tests": c.tests_in_source, "confidence": c.confidence.as_str(), "reasons": c.reasons, "flags": c.flags,
            "overridden": c.overridden, "alternatives": c.alternatives,
        })).collect::<Vec<_>>(),
    }))
}

/// The user sets (or clears, with an empty value) one of a component's
/// commands. Their command wins over detection, for Lu and the model.
#[tauri::command]
fn project_set(app: State<App>, root: String, folder: String, language: String, field: String, value: Option<String>) -> R<()> {
    let value = value.filter(|v| !v.trim().is_empty());
    app.base.instruction(&format!("Set the {field} command for {language} in {root}/{folder} to {}", value.as_deref().unwrap_or("Lu's detected default")))?;
    app.base.overrides.set(Path::new(&root), &folder, &language, &field, value.as_deref())
}

// ---------------------------------------------------------------- the WSL2 sandbox

/// Keeps the sandbox running while Lu is open (WSL stops an idle distro
/// after a few seconds, which would end background jobs). Closed with Lu.
static KEEP_ALIVE: Mutex<Option<(std::process::Child, lu_core::process_tree::ProcessTree)>> = Mutex::new(None);
/// One sandbox operation at a time (create, repair, install, backup, delete).
static SANDBOX_BUSY: Mutex<Option<String>> = Mutex::new(None);

fn keep_alive(on: bool) {
    if let Ok(mut k) = KEEP_ALIVE.lock() {
        if on && k.is_none() {
            let mut c = sandbox::wsl();
            c.args(["-d", sandbox::DISTRO, "-u", sandbox::USER, "--cd", "/", "--exec", "sleep", "infinity"]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            if let Ok(pair) = lu_core::process_tree::ProcessTree::spawn(c) {
                *k = Some(pair);
            }
        } else if !on {
            if let Some((_, tree)) = k.take() {
                tree.kill();
            }
        }
    }
}

/// Use a self-test: save it, and refuse commands when the sandbox is not
/// isolated or the disk is too full (never running them on Windows).
fn apply_test(base: &Base, t: &sandbox::SelfTest) {
    let _ = base.sandbox.save_test(sandbox::DISTRO, t);
    sandbox::route_distro(sandbox::DISTRO);
    match sandbox::state_of(t) {
        sandbox::State::Unsafe => sandbox::block_distro(sandbox::DISTRO, &format!("its isolation check failed ({})", t.checks.iter().filter(|c| !c.ok).map(|c| format!("{}: {}", c.name, c.detail)).collect::<Vec<_>>().join("; "))),
        _ if t.free_mib.is_some_and(|m| m < sandbox::MIN_FREE_MIB) => sandbox::block_distro(sandbox::DISTRO, "its disk is almost full; back up and clean up first"),
        _ => sandbox::unblock_distro(sandbox::DISTRO),
    }
}

/// At start: if the sandbox exists, route into it, use its last test,
/// end jobs left from before, refresh its tools, keep it running.
fn sandbox_start(handle: AppHandle, base: &'static Base) {
    if !cfg!(windows) || !sandbox::exists(sandbox::DISTRO) {
        return;
    }
    sandbox::route_distro(sandbox::DISTRO);
    if let Ok(Some((state, _, _))) = base.sandbox.last_test(sandbox::DISTRO) {
        if state == "unsafe" {
            sandbox::block_distro(sandbox::DISTRO, "its last isolation check failed; run Check again");
        }
    }
    if let Ok(ended) = sandbox::reconcile(sandbox::DISTRO) {
        if !ended.is_empty() {
            let _ = base.instruction(&format!("The sandbox ended {} job(s) left from before; their effects are uncertain: {}", ended.len(), ended.join(", ")));
        }
    }
    if let Ok(t) = sandbox::self_test(sandbox::DISTRO) {
        apply_test(base, &t);
    }
    if let Ok(tools) = sandbox::registry(sandbox::DISTRO) {
        let _ = base.sandbox.save_tools(sandbox::DISTRO, &tools);
    }
    keep_alive(true);
    let _ = handle.emit("sandbox-changed", ());
}

/// Run a long sandbox operation in the background, one at a time, with
/// progress events; the result is a "sandbox-done" event.
fn sandbox_job(handle: AppHandle, what: &str, work: impl FnOnce(&dyn Fn(&str)) -> Result<String, String> + Send + 'static) -> R<()> {
    {
        let mut busy = SANDBOX_BUSY.lock().map_err(s)?;
        if let Some(b) = busy.as_ref() {
            return Err(format!("The sandbox is busy: {b}. Wait for it to finish."));
        }
        *busy = Some(what.to_owned());
    }
    let what = what.to_owned();
    std::thread::spawn(move || {
        let h = handle.clone();
        let progress = move |t: &str| {
            let _ = h.emit("sandbox-progress", json!({"text": t}));
        };
        let result = work(&progress);
        if let Ok(mut b) = SANDBOX_BUSY.lock() {
            *b = None;
        }
        let _ = handle.emit("sandbox-done", json!({"what": what, "ok": result.is_ok(), "text": match &result { Ok(t) => t.clone(), Err(e) => e.clone() }}));
        let _ = handle.emit("sandbox-changed", ());
    });
    Ok(())
}

#[tauri::command]
fn sandbox_status(app: State<App>) -> R<Value> {
    let base = app.base;
    let wsl = cfg!(windows) && sandbox::wsl_available();
    let exists = wsl && sandbox::exists(sandbox::DISTRO);
    let last = base.sandbox.last_test(sandbox::DISTRO).ok().flatten();
    let image = base.data.join("sandbox").join("images").join(sandbox::IMAGE_FILE);
    let projects: Vec<String> = if exists {
        std::fs::read_dir(sandbox::host_path(sandbox::DISTRO, "/home/lu/projects")).map(|rd| rd.flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let busy = SANDBOX_BUSY.lock().map_err(s)?.clone();
    Ok(json!({
        "wsl": wsl, "exists": exists, "distro": sandbox::DISTRO,
        "state": if !wsl { "no-wsl".to_owned() } else if !exists { "missing".to_owned() } else { last.as_ref().map(|l| l.0.clone()).unwrap_or_else(|| "unknown".into()) },
        "free_mib": last.as_ref().and_then(|l| l.1),
        "checks": last.as_ref().map(|l| l.2.iter().map(|(n, ok, d)| json!({"name": n, "ok": ok, "detail": d})).collect::<Vec<_>>()).unwrap_or_default(),
        "image_ready": image.exists(), "image_bytes": sandbox::IMAGE_BYTES, "image": sandbox::IMAGE_FILE, "image_url": sandbox::IMAGE_URL,
        "projects": projects, "projects_path": sandbox::host_path(sandbox::DISTRO, "/home/lu/projects").to_string_lossy(),
        "tools": base.sandbox.tools(sandbox::DISTRO).unwrap_or_default().iter().filter(|t| !t.version.is_empty()).map(|t| json!({"name": t.name, "version": t.version})).collect::<Vec<_>>(),
        "blocked": sandbox::blocked(sandbox::DISTRO), "busy": busy,
        "backups": base.data.join("sandbox").join("backups").to_string_lossy(),
    }))
}

/// Create the sandbox (the user's click; the plan and the download were
/// shown first). Downloads the image if it is not there yet.
#[tauri::command]
fn sandbox_create(handle: AppHandle, app: State<App>) -> R<()> {
    let base = app.base;
    base.instruction("Create the WSL2 sandbox lu-sandbox")?;
    sandbox_job(handle, "creating the sandbox", move |progress| {
        let images = base.data.join("sandbox").join("images");
        let last = std::sync::atomic::AtomicU64::new(0);
        let image = sandbox::image(&images, true, &|got, total| {
            let pct = got * 100 / total.max(1);
            if last.swap(pct, std::sync::atomic::Ordering::Relaxed) != pct {
                progress(&format!("Downloading the Ubuntu image: {pct} %"));
            }
        })
        .map_err(|e| e.to_string())?;
        let t = sandbox::create(sandbox::DISTRO, &base.data.join("sandbox").join("disk"), &image, progress).map_err(|e| e.to_string())?;
        apply_test(base, &t);
        if let Ok(tools) = sandbox::registry(sandbox::DISTRO) {
            let _ = base.sandbox.save_tools(sandbox::DISTRO, &tools);
        }
        keep_alive(true);
        Ok(if t.isolated() { "The sandbox is ready.".into() } else { "The sandbox was made, but its isolation check failed, so nothing will run in it. Try Repair.".into() })
    })
}

#[tauri::command]
fn sandbox_check(handle: AppHandle, app: State<App>) -> R<()> {
    let base = app.base;
    sandbox_job(handle, "checking the sandbox", move |_| {
        let t = sandbox::self_test(sandbox::DISTRO).map_err(|e| e.to_string())?;
        apply_test(base, &t);
        if let Ok(tools) = sandbox::registry(sandbox::DISTRO) {
            let _ = base.sandbox.save_tools(sandbox::DISTRO, &tools);
        }
        Ok(if t.ok() { "All checks passed.".into() } else { format!("Not passed: {}.", t.checks.iter().filter(|c| !c.ok).map(|c| c.name).collect::<Vec<_>>().join(", ")) })
    })
}

/// Repair (IDE-03 5.5): restart, re-apply settings and scripts, check.
#[tauri::command]
fn sandbox_repair(handle: AppHandle, app: State<App>) -> R<()> {
    let base = app.base;
    base.instruction("Repair the sandbox")?;
    sandbox_job(handle, "repairing the sandbox", move |progress| {
        keep_alive(false);
        progress("Restarting it…");
        let _ = sandbox::terminate(sandbox::DISTRO);
        progress("Applying its settings and Lu's scripts again…");
        sandbox::reapply(sandbox::DISTRO).map_err(|e| e.to_string())?;
        progress("Checking it…");
        let t = sandbox::self_test(sandbox::DISTRO).map_err(|e| e.to_string())?;
        apply_test(base, &t);
        keep_alive(true);
        Ok(if t.ok() { "Repaired: all checks pass.".into() } else { "Still not right after repair. A backup and a fresh sandbox may be needed.".into() })
    })
}

/// Install a language's tools in the sandbox (the user's click).
#[tauri::command]
fn sandbox_install(handle: AppHandle, app: State<App>, language: String) -> R<()> {
    let base = app.base;
    base.instruction(&format!("Install the {language} tools in the sandbox"))?;
    sandbox_job(handle, "installing tools", move |progress| {
        progress(&format!("Installing the {language} tools from their official sources…"));
        let out = sandbox::install_toolchain(sandbox::DISTRO, &language).map_err(|e| format!("The {language} tools could not be installed: {e}"))?;
        if let Ok(tools) = sandbox::registry(sandbox::DISTRO) {
            let _ = base.sandbox.save_tools(sandbox::DISTRO, &tools);
        }
        let _ = out;
        Ok(format!("The {language} tools are installed."))
    })
}

/// A new project folder in the sandbox, which becomes the work folder.
#[tauri::command]
fn sandbox_new_project(app: State<App>, name: String) -> R<String> {
    let name = name.trim();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) || name.starts_with('.') {
        return Err("Use letters, digits, - _ or . for the project name.".into());
    }
    app.base.instruction(&format!("Make the sandbox project {name} and work in it"))?;
    sandbox::script(sandbox::DISTRO, sandbox::USER, &format!("mkdir -p /home/lu/projects/{name}"), Duration::from_secs(60)).map_err(s)?;
    let p = sandbox::host_path(sandbox::DISTRO, &format!("/home/lu/projects/{name}"));
    app.base.catalog.set_setting("workspace", &p.to_string_lossy())?;
    Ok(p.to_string_lossy().into_owned())
}

/// Work in a sandbox project (or any folder in it).
#[tauri::command]
fn sandbox_use(app: State<App>, name: String) -> R<String> {
    let p = sandbox::host_path(sandbox::DISTRO, &format!("/home/lu/projects/{}", name.trim_matches(['/', '\\'])));
    if !p.is_dir() {
        return Err("That project is not in the sandbox.".into());
    }
    app.base.instruction(&format!("Work in the sandbox project {name}"))?;
    app.base.catalog.set_setting("workspace", &p.to_string_lossy())?;
    Ok(p.to_string_lossy().into_owned())
}

/// Open a sandbox folder in Explorer: projects, inbox, outbox, or a project.
#[tauri::command]
fn sandbox_open(which: String) -> R<()> {
    let linux = match which.as_str() {
        "projects" => "/home/lu/projects".to_owned(),
        "inbox" => "/home/lu/inbox".to_owned(),
        "outbox" => "/home/lu/outbox".to_owned(),
        other => format!("/home/lu/projects/{}", other.trim_matches(['/', '\\'])),
    };
    let p = sandbox::host_path(sandbox::DISTRO, &linux);
    std::process::Command::new("explorer.exe").arg(&p).spawn().map_err(s)?;
    Ok(())
}

/// Back up the whole sandbox to Lu's data folder (keeps the last 3).
#[tauri::command]
fn sandbox_backup(handle: AppHandle, app: State<App>) -> R<()> {
    let base = app.base;
    sandbox_job(handle, "backing up the sandbox", move |progress| {
        progress("Exporting the sandbox (this can take a few minutes)…");
        let f = sandbox::backup(sandbox::DISTRO, &base.data.join("sandbox").join("backups"), 3).map_err(|e| e.to_string())?;
        keep_alive(false);
        keep_alive(true);
        Ok(format!("Backed up to {}", f.display()))
    })
}

/// Delete the sandbox and every project in it (the user confirmed in the
/// window; a backup first unless they declined).
#[tauri::command]
fn sandbox_delete(handle: AppHandle, app: State<App>, backup_first: bool) -> R<()> {
    let base = app.base;
    base.instruction(&format!("Delete the sandbox and its projects{}", if backup_first { ", after a backup" } else { " without a backup" }))?;
    sandbox_job(handle, "deleting the sandbox", move |progress| {
        if backup_first {
            progress("Backing up first…");
            sandbox::backup(sandbox::DISTRO, &base.data.join("sandbox").join("backups"), 3).map_err(|e| format!("The backup failed, so nothing was deleted: {e}"))?;
        }
        keep_alive(false);
        progress("Deleting the sandbox…");
        let _ = sandbox::terminate(sandbox::DISTRO);
        sandbox::unregister(sandbox::DISTRO).map_err(|e| e.to_string())?;
        sandbox::unroute_distro(sandbox::DISTRO);
        let _ = base.sandbox.forget(sandbox::DISTRO);
        // The work folder leaves the sandbox.
        if sandbox::route_for(&base.workspace()).is_some() || base.catalog.setting("workspace").is_some_and(|w| w.to_lowercase().contains("wsl")) {
            let _ = base.catalog.set_setting("workspace", &base.data.join("workspace").to_string_lossy());
        }
        Ok(if backup_first { "The sandbox is deleted; the backup is in Lu's data folder.".into() } else { "The sandbox is deleted.".into() })
    })
}

// ---------------------------------------------------------------- checkpoints and automatic restore

/// A project Lu manages: the folder holds a project it recognizes.
fn is_managed(base: &Base, root: &Path) -> bool {
    project_profile_of(base, root).components.iter().any(|c| !c.flags.iter().any(|f| f == "unsupported language"))
}

/// The end of a turn that changed a managed project (IDE-06 section 7).
fn turn_end(app: &AppHandle, base: &Base, chat: &str, root: &Path, batch_seq: i64, user_text: &str, stopped_by_user: bool) {
    let ignore = project_profile_of(base, root).ignore;
    // Owner answer Q3: notify, never block, on a large rewrite.
    if let Ok((share, changed, deleted)) = base.checkpoints.change_share_now(root, batch_seq, &ignore) {
        if share > checkpoints::LARGE_CHANGE_SHARE || deleted > checkpoints::LARGE_DELETE_COUNT {
            let _ = app.emit("chat-event", json!({"chat": chat, "type": "note", "text": format!("This answer changed {changed} files ({:.0} % of the project){}. The checkpoint before it is in the Code window if you want it back.", share * 100.0, if deleted > 0 { format!(", {deleted} of them deleted") } else { String::new() })}));
        }
    }
    let _ = app.emit("checkpoints-changed", json!({"root": root.to_string_lossy()}));
    // Owner answer IDE-03 Q3: a lightweight copy of the sandbox's projects
    // on the Windows side after each turn that changed one.
    if sandbox::route_for(root).is_some() {
        let dir = base.data.join("sandbox").join("copies");
        let ignore = ignore.clone();
        std::thread::spawn(move || {
            let _ = sandbox::copy_projects(sandbox::DISTRO, &dir, 3, &ignore);
        });
    }
    // Automatic restore: never mid-turn (this is the turn's end), never
    // when the user stopped it, never with automation off, never without a
    // known-good state, never twice without a pass or a user message in
    // between, never when the user said to keep going.
    let streak = base.results.not_improving(root).unwrap_or(0);
    let good = base.checkpoints.known_good(root).ok().flatten();
    let decide = checkpoints::TurnEnd {
        not_improving: streak,
        has_known_good: good.is_some(),
        guard: base.checkpoints.auto_guard(root).unwrap_or(true),
        automation_on: automation_on(base, root),
        stopped_by_user,
        user_text,
    };
    if !checkpoints::should_auto_restore(&decide) {
        return;
    }
    let Some(good) = good else { return };
    let reason = format!("{streak} test runs or builds in a row did not get better");
    let failed = match base.checkpoints.create(root, checkpoints::Kind::FailedAttempt, "Failed attempt (saved automatically)", &reason, None, None, &ignore) {
        Ok((c, _)) => c,
        Err(_) => return,
    };
    let Ok(r) = base.checkpoints.restore(root, good.seq, None, &reason, None, &ignore) else { return };
    let _ = base.checkpoints.set_auto_guard(root, true);
    let _ = base.results.reset_counter(root);
    let files = r.changed.join(", ");
    // The user: plainly, with a persistent Undo (owner answer Q5).
    let _ = app.emit("chat-event", json!({"chat": chat, "type": "restored", "pre": r.pre_restore, "root": root.to_string_lossy(),
        "text": format!("Lu put the project back to the last state where all tests passed, because {reason}. {} file{} changed. What the answer made is saved as \"Failed attempt\" in the Code window.", r.changed.len(), if r.changed.len() == 1 { "" } else { "s" })}));
    // The model: a host message with the next turn.
    let msg = format!(
        "[Lu: automatic restore] The project was restored to the last state where all tests passed ({}), because {reason}. Your attempt is saved as checkpoint {} (\"Failed attempt\"); its changes can be read with the Code window's diff. These files changed and must be read again before editing: {}.{} Try a different approach.",
        good.label, failed.seq, if files.is_empty() { "none" } else { &files },
        if r.manifests_changed.is_empty() { String::new() } else { format!(" Dependency files changed ({}): the environment may need preparing again.", r.manifests_changed.join(", ")) }
    );
    let _ = base.library.note_message(chat, "user", &msg);
    if let Ok(book) = base.library.book(chat) {
        let _ = book.append_host_chat_event(chat, &LiveEvent { event_id: new_id('e'), kind: LiveKind::User, text: msg, user_turn_id: Some(new_id('g')), legacy_turn_id: None, generation_id: None });
    }
    let _ = app.emit("library-changed", ());
    let _ = app.emit("checkpoints-changed", json!({"root": root.to_string_lossy()}));
    thin_checkpoints(base, root);
}

/// Owner answer IDE-06 Q2: 5 GB per store or 10 % of free disk, whichever
/// is smaller.
fn thin_checkpoints(base: &Base, root: &Path) {
    let free = lu_core::resources::measure(Some(&base.data)).disk_free_mib.map(|m| m * 1024 * 1024 / 10).unwrap_or(u64::MAX);
    let cap = (5u64 * 1024 * 1024 * 1024).min(free);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let _ = base.checkpoints.thin(root, now, cap);
}

fn checkpoint_json(c: &checkpoints::Checkpoint) -> Value {
    json!({"seq": c.seq, "kind": c.kind.as_str(), "label": c.label, "reason": c.reason, "files": c.files_changed, "run": c.run_id, "pinned": c.pinned, "at": c.at})
}

/// A project's history, newest first.
#[tauri::command]
fn project_checkpoints(app: State<App>, dir: Option<String>) -> R<Value> {
    let root = dir.map(PathBuf::from).unwrap_or_else(|| app.base.workspace());
    let list = app.base.checkpoints.list(&root).map_err(s)?;
    Ok(json!({"root": root.to_string_lossy(), "managed": is_managed(app.base, &root), "checkpoints": list.iter().map(checkpoint_json).collect::<Vec<_>>()}))
}

/// The user restores the whole project, or some files, to a checkpoint.
/// A click is the user's instruction: no confirmation is needed because it
/// can be undone. The conversation is told which files changed.
#[tauri::command]
fn checkpoint_restore(handle: AppHandle, app: State<App>, dir: String, seq: i64, paths: Option<Vec<String>>, chat: Option<String>) -> R<Value> {
    let base = app.base;
    let root = PathBuf::from(&dir);
    if let Some(ch) = &chat {
        if LIVE.lock().map_err(s)?.contains_key(ch) {
            return Err("Lu is answering in this conversation. Stop the answer, then restore.".into());
        }
    }
    base.instruction(&format!("Restore {} in {dir} to checkpoint {seq}", paths.as_ref().map(|p| p.join(", ")).unwrap_or_else(|| "everything".into())))?;
    let ignore = project_profile_of(base, &root).ignore;
    let r = base.checkpoints.restore(&root, seq, paths.as_deref(), "the user clicked Restore", None, &ignore).map_err(s)?;
    let _ = base.results.reset_counter(&root);
    if let Some(ch) = &chat {
        if !r.changed.is_empty() {
            let msg = format!("[Lu: the user restored files] These files changed and must be read again before editing: {}.{}", r.changed.join(", "), if r.manifests_changed.is_empty() { String::new() } else { format!(" Dependency files changed ({}): the environment may need preparing again.", r.manifests_changed.join(", ")) });
            let _ = base.library.note_message(ch, "user", &msg);
            if let Ok(book) = base.library.book(ch) {
                let _ = book.append_host_chat_event(ch, &LiveEvent { event_id: new_id('e'), kind: LiveKind::User, text: msg, user_turn_id: Some(new_id('g')), legacy_turn_id: None, generation_id: None });
            }
            let _ = handle.emit("library-changed", ());
        }
    }
    let _ = handle.emit("checkpoints-changed", json!({"root": dir}));
    let _ = handle.emit("code-changed", json!({"chat": chat}));
    Ok(json!({"changed": r.changed, "pre": r.pre_restore, "manifests": r.manifests_changed}))
}

/// What a checkpoint changed (or how the project differs from it now).
#[tauri::command]
fn checkpoint_diff(app: State<App>, dir: String, seq: i64, now: bool) -> R<String> {
    let root = PathBuf::from(&dir);
    let ignore = project_profile_of(app.base, &root).ignore;
    app.base.checkpoints.diff(&root, seq, now, &ignore).map_err(s)
}

#[tauri::command]
fn checkpoint_pin(app: State<App>, dir: String, seq: i64, pinned: bool) -> R<()> {
    app.base.checkpoints.pin(Path::new(&dir), seq, pinned).map_err(s)
}

/// The user saves a checkpoint now (pinned: never thinned).
#[tauri::command]
fn checkpoint_save(handle: AppHandle, app: State<App>, dir: String, label: Option<String>) -> R<Value> {
    let root = PathBuf::from(&dir);
    let ignore = project_profile_of(app.base, &root).ignore;
    let label = format!("Saved by you{}", label.filter(|l| !l.trim().is_empty()).map(|l| format!(": {}", l.trim())).unwrap_or_default());
    let (c, _) = app.base.checkpoints.create(&root, checkpoints::Kind::Manual, &label, "the user clicked Save checkpoint", None, None, &ignore).map_err(s)?;
    let _ = handle.emit("checkpoints-changed", json!({"root": dir}));
    Ok(checkpoint_json(&c))
}

// ---------------------------------------------------------------- test and error pipeline

/// The project a command belongs to: the work folder when the command ran
/// inside it, else the folder it ran in.
fn project_root_for(base: &Base, cwd: &Path) -> PathBuf {
    let ws = base.workspace();
    let plain = |p: &Path| PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\").to_lowercase());
    if plain(cwd).starts_with(plain(&ws)) { ws } else { cwd.to_path_buf() }
}

/// IDE automation for a project (D5): on unless the user switched it off.
fn automation_on(base: &Base, root: &Path) -> bool {
    base.catalog.setting(&format!("ide_off:{}", root.to_string_lossy())).as_deref() != Some("1")
}

/// Understand a finished command in a managed project: record it, update
/// the problems list and counts, and return the digest for the model.
/// Nothing happens with automation off or outside a recognized project.
fn pipeline(app: &AppHandle, base: &Base, chat: Option<&str>, done: &results::Finished, cwd: &Path, out: Option<&Path>) -> Option<String> {
    let root = project_root_for(base, cwd);
    if !automation_on(base, &root) {
        return None;
    }
    let profile = project_profile_of(base, &root);
    if profile.components.iter().all(|c| c.flags.iter().any(|f| f == "unsupported language")) {
        return None;
    }
    let since = std::time::SystemTime::now() - Duration::from_millis(done.duration_ms + 2000);
    let mut r = results::analyze(&root, done, &results::junit_reports(&root, since));
    // IDE-07: a crash record, from the capture files and the output.
    let crashed = crash::collect(&root, done.job_dir, done.command, done.output, done.exit_code, done.timed_out, since);
    if let Some(c) = &crashed {
        if let Some(f) = c.frames.iter().find(|f| f.project) {
            // One entry per crash: the traceback parser found the same place.
            r.problems.retain(|p| !(p.file == f.file && p.line == f.line && (p.source == "crash" || c.summary.contains(&p.message) || p.message.contains(&c.summary))));
            r.problems.insert(0, results::Problem { file: f.file.clone(), line: f.line, column: None, severity: results::Severity::Error, message: crash::plain(c), source: "crash", external: false, count: 1, caused: 0, stale: false });
        }
        let _ = base.results.log_crash(&root, c.kind.as_str(), c.language, &c.summary);
        let cwd_s = cwd.to_string_lossy().into_owned();
        let _ = app.emit("chat-event", json!({"chat": chat, "type": "crash", "text": crash::plain(c), "investigate": c.investigate, "root": root.to_string_lossy(), "cwd": cwd_s}));
    } else if r.status == results::Status::Pass {
        let _ = base.results.resolve_crashes(&root);
    }
    let full = profile.components.iter().any(|c| results::is_full_scope(done.command, &c.test));
    let fp = results::fingerprint(&root, &profile.ignore);
    let out_s = out.map(|p| p.to_string_lossy().into_owned());
    let standing = base.results.record(&root, &r, full, &fp, out_s.as_deref()).ok();
    let _ = app.emit("problems-changed", json!({"root": root.to_string_lossy()}));
    let crash_block = crashed.as_ref().map(|c| crash::digest(c, 3000)).unwrap_or_default();
    if r.flags.iter().any(|f| f == "PARSE FALLBACK") {
        return (!crash_block.is_empty()).then_some(crash_block);
    }
    // The crash first, then the failures (IDE-07 section 10).
    let mut d = crash_block;
    d.push_str(&results::digest(&r, 3000, out_s.as_deref()));
    if let Some(s) = standing {
        if !s.flaky.is_empty() {
            d.push_str(&format!("Flaky (changed result with no file changed): {}. Do not chase these as real failures.\n", s.flaky.join(", ")));
        }
        if s.known_good {
            known_good_checkpoint(app, base, &root, s.run_id, &profile.ignore);
            d.push_str("This full pass is now the project's known-good state.\n");
        } else if s.partial_pass {
            d.push_str("This was a partial test run: it does not make a known-good state.\n");
        }
    }
    Some(d)
}

/// A full pass: the state now is known-good (IDE-06), and automatic
/// restore may act again.
fn known_good_checkpoint(app: &AppHandle, base: &Base, root: &Path, run: i64, ignore: &[String]) {
    if base.checkpoints.create(root, checkpoints::Kind::KnownGood, "All tests passed (known good)", "a full test run passed", None, Some(run), ignore).is_ok() {
        let _ = base.checkpoints.set_auto_guard(root, false);
        let _ = app.emit("checkpoints-changed", json!({"root": root.to_string_lossy()}));
    }
}

/// The capture environment for a command in a managed project with
/// automation on (IDE-07 section 4); nothing otherwise.
fn capture_env_for(base: &Base, cwd: &Path, timeout_s: u64, call_id: &str) -> Vec<(String, String)> {
    let root = project_root_for(base, cwd);
    if !automation_on(base, &root) || !is_managed(base, &root) {
        return Vec::new();
    }
    if let Some((distro, linux_root)) = sandbox::route_for(&root) {
        // Inside the sandbox: Linux paths; Lu reads the job folder through
        // the share.
        if crash::install_capture(&sandbox::host_path(&distro, "/home/lu/.lu-ide/capture")).is_err() {
            return Vec::new();
        }
        let job = format!("/home/lu/.lu-ide/jobs/{}", sandbox::job_id(call_id));
        let mut env = crash::capture_env(Path::new(&job), Path::new("/home/lu/.lu-ide/capture"), Path::new(&linux_root), timeout_s, true);
        env.push(("LU_IDE_JOB_DIR_HOST".into(), sandbox::host_path(&distro, &job).to_string_lossy().into_owned()));
        return env;
    }
    let Ok(capture) = crash::install_capture(&base.data.join("capture")) else { return Vec::new() };
    let jobs = base.data.join("jobs");
    let safe: String = call_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    let job = jobs.join(&safe);
    if std::fs::create_dir_all(job.join("crash")).is_err() {
        return Vec::new();
    }
    prune_jobs(&jobs);
    crash::capture_env(&job, &capture, &root, timeout_s, false)
}

/// Keep the newest 300 job folders.
fn prune_jobs(jobs: &Path) {
    let Ok(rd) = std::fs::read_dir(jobs) else { return };
    let mut all: Vec<(std::time::SystemTime, PathBuf)> = rd.flatten().filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path()))).collect();
    if all.len() <= 300 {
        return;
    }
    all.sort();
    for (_, p) in all.iter().take(all.len() - 300) {
        let _ = std::fs::remove_dir_all(p);
    }
}

/// The crash log in short (D3: whether a step-through debugger is needed;
/// owner answer Q8: review after about 30 crashes or a month).
#[tauri::command]
fn crash_summary(app: State<App>) -> R<Value> {
    let (total, resolved, first, open) = app.base.results.crash_summary()?;
    Ok(json!({"total": total, "resolved": resolved, "first": first, "open": open.iter().map(|(k, l, n)| json!({"kind": k, "language": l, "count": n})).collect::<Vec<_>>()}))
}

/// The problems list of a project (the work folder by default).
#[tauri::command]
fn problems(app: State<App>, dir: Option<String>) -> R<Value> {
    let root = dir.map(PathBuf::from).unwrap_or_else(|| app.base.workspace());
    let list = app.base.results.problems(&root)?;
    Ok(json!({
        "root": root.to_string_lossy(),
        "automation": automation_on(app.base, &root),
        "problems": list.iter().map(|(p, run, test)| json!({
            "file": p.file, "path": if p.file.is_empty() || p.external { None } else { Some(root.join(&p.file).to_string_lossy().into_owned()) },
            "line": p.line, "column": p.column, "severity": p.severity.as_str(), "message": p.message, "source": p.source,
            "external": p.external, "count": p.count, "caused": p.caused, "stale": p.stale, "run": run, "test": test,
        })).collect::<Vec<_>>(),
    }))
}

/// Turn IDE automation for a project on or off (D5): result processing,
/// problems list, failure counting and automatic restore. Checkpoints stay.
#[tauri::command]
fn set_automation(app: State<App>, root: String, on: bool) -> R<()> {
    app.base.instruction(&format!("Turn IDE automation {} for {root}", if on { "on" } else { "off" }))?;
    if !on {
        let _ = app.base.results.reset_counter(Path::new(&root));
    }
    app.base.catalog.set_setting(&format!("ide_off:{root}"), if on { "0" } else { "1" })
}

/// Test runs the user started, by id, so Stop works.
static TEST_RUNS: Mutex<BTreeMap<String, CancelToken>> = Mutex::new(BTreeMap::new());
/// Owner answer IDE-05 Q2: a user-click run ends after 60 minutes.
const TEST_RUN_CAP: Duration = Duration::from_secs(60 * 60);

/// Run a project's test command because the user clicked Run tests. The
/// click is the user's instruction (D2: running it on this PC, outside a
/// sandbox, is what they asked). The result goes into the conversation so
/// the model sees it.
#[tauri::command]
fn run_tests(handle: AppHandle, app: State<App>, chat: Option<String>, root: String, folder: String, language: String) -> R<String> {
    let base = app.base;
    let root_p = PathBuf::from(&root);
    let profile = project_profile_of(base, &root_p);
    let c = profile.components.iter().find(|c| c.folder == folder && c.language == language).ok_or("That project part is no longer detected.")?;
    // Run code (owner, 2026-11-30): the run command, or the tests when the
    // project has no run command.
    let (command, label) = if !c.run.is_empty() { (c.run.clone(), "Run the code") } else { (c.test.clone(), "Run the tests") };
    if command.is_empty() {
        return Err("Nothing to run for this part. Set a run or test command with Change.".into());
    }
    if let Some(ch) = &chat {
        if LIVE.lock().map_err(s)?.contains_key(ch) {
            return Err("Lu is answering in this conversation. Wait or stop it, then run the tests.".into());
        }
    }
    let cwd = if folder.is_empty() { root_p.clone() } else { root_p.join(&folder) };
    start_user_run(handle, base, chat, root, folder, cwd, command, label)
}

/// Investigate a native crash (IDE-07 level 2): re-run the program under a
/// debugger. Only ever on the user's click (owner answer Q3); the user sees
/// and may edit the command first, because the re-run repeats whatever the
/// program does.
#[tauri::command]
fn investigate(handle: AppHandle, app: State<App>, chat: Option<String>, root: String, cwd: String, command: String) -> R<String> {
    if command.trim().is_empty() {
        return Err("No command to run.".into());
    }
    if let Some(ch) = &chat {
        if LIVE.lock().map_err(s)?.contains_key(ch) {
            return Err("Lu is answering in this conversation. Wait or stop it first.".into());
        }
    }
    start_user_run(handle, app.base, chat, root, String::new(), PathBuf::from(cwd), command, "Investigate")
}

/// Run a command the user asked for with a click, in the background, with
/// crash capture; the result goes into the conversation for the model.
#[allow(clippy::too_many_arguments)]
fn start_user_run(handle: AppHandle, base: &'static Base, chat: Option<String>, root: String, folder: String, cwd: PathBuf, command: String, label: &'static str) -> R<String> {
    let id = new_id('t');
    let cancel = CancelToken::default();
    TEST_RUNS.lock().map_err(s)?.insert(id.clone(), cancel.clone());
    let text = format!("{label}: {command} (in {})", cwd.display());
    let turn = match &chat {
        Some(ch) => {
            base.library.note_message(ch, "user", &text).map_err(s)?;
            let book = base.library.book(ch).map_err(s)?;
            let t = new_id('g');
            book.append_host_chat_event(ch, &LiveEvent { event_id: new_id('e'), kind: LiveKind::User, text: text.clone(), user_turn_id: Some(t.clone()), legacy_turn_id: None, generation_id: None }).map_err(|e| format!("{e:?}"))?;
            t
        }
        None => base.instruction(&text)?,
    };
    let _ = handle.emit("test-run", json!({"id": id, "root": root, "folder": folder, "state": "running", "command": command}));
    let _ = handle.emit("library-changed", ());
    let rid = id.clone();
    std::thread::spawn(move || {
        let result = (|| -> Result<(String, String), String> {
            let book_holder;
            let (book, session): (&AnsfStore, &str) = match &chat {
                Some(ch) => {
                    book_holder = base.library.book(ch).map_err(s)?;
                    (&book_holder, ch.as_str())
                }
                None => (&base.control, CONTROL),
            };
            let rec = Recorder::new(book, &base.journal, session);
            let runner = CommandRunner::new(&rec, &base.snapshots, &base.gate, SnapshotLimits::default(), &base.data.join("runner")).map_err(|e| format!("{e:?}"))?;
            let call_id = new_id('c');
            let env = capture_env_for(base, &cwd, TEST_RUN_CAP.as_secs(), &call_id);
            let job_dir = env.iter().find(|(k, _)| k == "LU_IDE_JOB_DIR").map(|(_, v)| PathBuf::from(v));
            let req = lu_core::runner::RunRequest { call_id, turn_id: turn, command: command.clone(), cwd: cwd.clone(), timeout: TEST_RUN_CAP, snapshot: true, env };
            let r = runner.run(&req, &cancel).map_err(|e| format!("{e:?}"))?;
            let full = r.output_file.as_deref().and_then(|f| std::fs::read(f).ok()).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_else(|| r.output_for_model.clone());
            let done = results::Finished { command: &command, output: &full, exit_code: r.exit_code, timed_out: r.timed_out, cancelled: r.cancelled, duration_ms: r.duration_ms, job_dir: job_dir.as_deref() };
            let state = match (r.exit_code, r.timed_out, r.cancelled) {
                (_, true, _) => "timeout",
                (_, _, true) => "cancelled",
                (Some(0), _, _) => "pass",
                _ => "fail",
            };
            let digest = pipeline(&handle, base, chat.as_deref(), &done, &cwd, r.output_file.as_deref())
                .unwrap_or_else(|| format!("exit code {}\n{}", r.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "none".into()), r.output_for_model));
            Ok((state.to_owned(), digest))
        })();
        TEST_RUNS.lock().map(|mut m| m.remove(&rid)).ok();
        let (state, summary) = match &result {
            Ok((st, d)) => (st.clone(), d.clone()),
            Err(e) => ("error".into(), format!("It could not be run: {e}")),
        };
        // The model sees the result with the next message.
        if let Some(ch) = &chat {
            let msg = format!("[{label}, started by you] {command}\n{summary}");
            let _ = base.library.note_message(ch, "user", &msg);
            if let Ok(book) = base.library.book(ch) {
                let _ = book.append_host_chat_event(ch, &LiveEvent { event_id: new_id('e'), kind: LiveKind::User, text: msg, user_turn_id: Some(new_id('g')), legacy_turn_id: None, generation_id: None });
            }
            let _ = handle.emit("library-changed", ());
        }
        let _ = handle.emit("test-run", json!({"id": rid, "root": root, "folder": folder, "state": state, "summary": summary, "command": command, "label": label, "in_chat": chat.is_some()}));
        let _ = handle.emit("problems-changed", json!({"root": root}));
    });
    Ok(id)
}

/// Empty a project's problems list (the user's click).
#[tauri::command]
fn clear_problems(handle: AppHandle, app: State<App>, dir: String) -> R<()> {
    app.base.results.clear_problems(Path::new(&dir))?;
    let _ = handle.emit("problems-changed", json!({"root": dir}));
    Ok(())
}

/// The command that runs one script file, by its kind.
fn file_command(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    let quoted = format!("\"{name}\"");
    let in_sandbox = sandbox::route_for(path.parent()?).is_some();
    Some(match path.extension()?.to_string_lossy().to_ascii_lowercase().as_str() {
        "py" => format!("{} {quoted}", if in_sandbox { "python3" } else { "python" }),
        "js" | "mjs" | "cjs" => format!("node {quoted}"),
        "ps1" if !in_sandbox => format!("powershell -NoProfile -ExecutionPolicy Bypass -File {quoted}"),
        "sh" if in_sandbox => format!("bash {quoted}"),
        _ => return None,
    })
}

/// Run the script open in the code view (the user's click), in its folder.
#[tauri::command]
fn run_file(handle: AppHandle, app: State<App>, chat: Option<String>, path: String) -> R<String> {
    let p = PathBuf::from(&path);
    let command = file_command(&p).ok_or("Lu does not know how to run this kind of file. Use Run code with a run command instead.")?;
    let cwd = p.parent().ok_or("no folder")?.to_path_buf();
    if let Some(ch) = &chat {
        if LIVE.lock().map_err(s)?.contains_key(ch) {
            return Err("Lu is answering in this conversation. Wait or stop it, then run the file.".into());
        }
    }
    let root = project_root_for(app.base, &cwd).to_string_lossy().into_owned();
    start_user_run(handle, app.base, chat, root, String::new(), cwd, command, "Run the file")
}

/// Stop a test run the user started.
#[tauri::command]
fn stop_tests(id: String) -> R<()> {
    TEST_RUNS.lock().map_err(s)?.get(&id).ok_or("That run already ended.")?.cancel();
    Ok(())
}

// ---------------------------------------------------------------- commands: DX

fn finding_json(f: &Finding) -> Value {
    json!({"check": f.check, "severity": f.severity.as_str(), "summary": f.summary, "cause": f.cause, "fix": f.fix, "evidence": f.evidence, "private": f.private_detail})
}
/// Read-only checks of Lu's own records (costs nothing, changes nothing).
#[tauri::command]
async fn dx_check(app: State<'_, App>) -> R<Value> {
    let base = app.base;
    let rec = Recorder::new(&base.control, &base.journal, CONTROL);
    let store = EngineStore::open(&base.data.join("engines"), shipped_pins(), &base.source, &rec, &base.gate, &base.governor).map_err(s)?;
    let findings = dx::passive_checks(&Sources { engines: Some(&store), governor: Some(&base.governor), journal: Some(&base.journal), gate: Some((&base.gate, CONTROL)), environment: Some(&base.environment) });
    let run = base.dx.record("passive", &findings)?;
    Ok(json!({"run": run, "findings": findings.iter().map(finding_json).collect::<Vec<_>>()}))
}
/// Lu's own tools on a scratch folder (the user's files are not touched).
#[tauri::command]
async fn dx_self_test(app: State<'_, App>) -> R<Value> {
    let base = app.base;
    let scratch = base.data.join("dx-scratch");
    std::fs::create_dir_all(&scratch).map_err(s)?;
    let findings = dx::tool_self_test(&scratch);
    let run = base.dx.record("active", &findings)?;
    Ok(json!({"run": run, "findings": findings.iter().map(finding_json).collect::<Vec<_>>()}))
}
/// Start a benchmark on the loaded model; the result arrives as `dx-event`.
#[tauri::command]
fn dx_benchmark(app: State<App>, kind: String) -> R<()> {
    if !matches!(kind.as_str(), "speed" | "memory") {
        return Err("unknown benchmark".into());
    }
    app.base.instruction(&format!("Run the {kind} benchmark"))?;
    app.jobs.lock().map_err(s)?.send(Job::Bench(kind)).map_err(s)
}
/// Write a sanitized report of a run into <data>/dx and show the folder.
#[tauri::command]
fn dx_export(app: State<App>, run: i64) -> R<String> {
    let (txt, _json) = app.base.dx.export(run)?;
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer.exe").arg("/select,").arg(&txt).spawn();
    Ok(txt.to_string_lossy().into_owned())
}

/// Open a web address in the user's own browser.
#[tauri::command]
fn open_link(url: String) -> R<()> {
    let u = url.trim();
    if !(u.starts_with("https://") || u.starts_with("http://")) || u.chars().any(|c| c.is_control() || c == '"') {
        return Err("Lu only opens web addresses (http or https).".into());
    }
    #[cfg(windows)]
    let r = std::process::Command::new("rundll32.exe").arg("url.dll,FileProtocolHandler").arg(u).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(u).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(u).spawn();
    r.map(|_| ()).map_err(|e| format!("Could not open the browser: {e}"))
}

#[tauri::command]
fn transfers() -> R<Vec<Value>> {
    Ok(TRANSFERS.lock().map_err(s)?.values().cloned().collect())
}
#[tauri::command]
fn download_history(app: State<App>) -> R<Vec<catalog::DownloadRow>> {
    app.base.catalog.downloads()
}
#[tauri::command]
fn clear_download_history(app: State<App>) -> R<()> {
    app.base.catalog.clear_download_history()
}
/// The user allows Lu to work in a folder from now on.
#[tauri::command]
fn allow_folder(app: State<App>, path: String) -> R<()> {
    let p = PathBuf::from(path.trim().trim_matches('"'));
    if !p.is_dir() {
        return Err("That folder does not exist.".into());
    }
    app.base.instruction(&format!("Allow Lu to work in {}", p.display()))?;
    app.base.catalog.allow_folder(&p)
}
#[tauri::command]
fn forget_folder(app: State<App>, path: String) -> R<()> {
    app.base.catalog.forget_folder(&path)
}

#[tauri::command]
fn set_workspace(app: State<App>, path: String) -> R<()> {
    let p = PathBuf::from(path.trim().trim_matches('"'));
    std::fs::create_dir_all(&p).map_err(|e| format!("That folder cannot be used: {e}"))?;
    app.base.catalog.set_setting("workspace", &p.to_string_lossy())
}

#[tauri::command]
/// Async on purpose: creating a window from a synchronous command
/// deadlocks on Windows (WebView2 needs the main thread the command holds).
async fn open_window(handle: AppHandle, kind: String, tab: Option<String>) -> R<()> {
    let (label, title, file, w, h) = match kind.as_str() {
        "models" => ("models", "Lu · Models", "models.html", 980.0, 680.0),
        "manager" => ("manager", "Lu · Conversations", "manager.html", 900.0, 640.0),
        "diagnostics" => ("diagnostics", "Lu · Diagnostics", "diagnostics.html", 900.0, 680.0),
        "code" => ("code", "Lu · Code", "code.html", 1100.0, 760.0),
        _ => return Err("unknown window".into()),
    };
    if let Some(win) = handle.get_webview_window(label) {
        let _ = win.set_focus();
        if let Some(t) = tab {
            let _ = win.emit("open-tab", t);
        }
        return Ok(());
    }
    let url = match tab {
        Some(t) => format!("{file}#{t}"),
        None => file.to_owned(),
    };
    webview_data(WebviewWindowBuilder::new(&handle, label, WebviewUrl::App(url.into()))).title(title).inner_size(w, h).min_inner_size(640.0, 420.0).build().map_err(s)?;
    Ok(())
}

fn main() {
    let data = data_dir();
    let base: &'static Base = match Base::open(&data) {
        Ok(b) => Box::leak(Box::new(b)),
        Err(e) => {
            eprintln!("Lu could not open its data folder {}: {e}", data.display());
            std::process::exit(1);
        }
    };
    let (tx, rx) = mpsc::channel();
    let status = Arc::new(Mutex::new(ModelStatus { state: "unloaded".into(), ..Default::default() }));
    let thread_status = status.clone();
    tauri::Builder::default()
        .manage(App { base, jobs: Mutex::new(tx), status })
        .setup(move |app| {
            let handle = app.handle().clone();
            thread::spawn(move || model_thread(handle, base, thread_status, rx));
            let setup_handle = app.handle().clone();
            thread::spawn(move || setup_bundled(setup_handle, base));
            // The compiler registry: refresh what is installed.
            thread::spawn(move || {
                let _ = base.toolchains.detect();
            });
            let sandbox_handle = app.handle().clone();
            thread::spawn(move || sandbox_start(sandbox_handle, base));
            webview_data(WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))).title("Lu").inner_size(1180.0, 760.0).min_inner_size(720.0, 480.0).build()?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            library, new_chat, rename_chat, delete_chat, new_folder, rename_folder, delete_folder, move_chat, search_chats, chat_messages, trash, restore_chat, erase_chat, send_message, chat_live, stop_chat, answer_approval,
            model_status, load_model, unload_model, models, save_model_settings, rename_model, remove_model, delete_model, import_model, scan_models,
            hf_search, hf_recommended, hf_card, hf_files, hf_download, engines, install_engine, rollback_engine, app_settings, set_loop_guard, code_files, code_open, code_timeline, code_restore, code_point, project_profile, project_set, project_checkpoints, checkpoint_restore, checkpoint_diff, checkpoint_pin, checkpoint_save, problems, set_automation, run_tests, stop_tests, investigate, crash_summary, clear_problems, run_file, save_pasted, pick_files, set_open_chat, open_chat_id, toolchains_list, toolchains_detect, toolchain_save, toolchain_remove, pasted_info, pasted_open, pasted_clear, sandbox_status, sandbox_create, sandbox_check, sandbox_repair, sandbox_install, sandbox_new_project, sandbox_use, sandbox_open, sandbox_backup, sandbox_delete, set_workspace, open_window, open_link, dx_check, dx_self_test, dx_benchmark, dx_export, transfers, download_history, clear_download_history, allow_folder, forget_folder
        ])
        .run(tauri::generate_context!())
        .expect("Lu failed to start");
}
