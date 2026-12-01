import { call, on, el, $, toast, confirmBox, promptBox, applyTheme } from "./common.js";
import { highlighter } from "./vendor/shiki/shiki.js";

// Lu IDE phase 1. Read only: Lu writes the code, you watch and point.
// - The view follows each file Lu reads or writes (switch off: Follow Lu).
// - Click a line number (Shift+click for a range), select lines, or click a
//   definition in the outline; "Point at this" attaches it to your next
//   message, with the definition's name and the version you saw.
// - Checkpoints: what each answer changed; Restore puts it back. A restore
//   is a checkpoint too, so it can be undone.

applyTheme();
const T = window.__TAURI__;
const state = {
  chat: decodeURIComponent(location.hash.slice(1)) || null,
  file: null, // { path, text, lang, symbols }
  sel: null, // [first, last]
  anchor: null,
  roots: [],
  dir: null,
};
let hl = null;
const hlReady = highlighter().then((h) => (hl = h)).catch((e) => { console.error(e); });

const baseName = (p) => p.split(/[\\/]/).pop();

// ---------------------------------------------------------------- files

async function listDir(dir, into, depth) {
  let r;
  try { r = await call("code_files", { dir }); } catch (e) { into.append(el("div", { class: "faint", style: "padding:4px 8px", text: String(e) })); return null; }
  for (const e of r.entries) {
    const row = el("div", { class: "code-entry " + (e.dir ? "dir" : "file"), style: `padding-left:${8 + depth * 14}px`, title: e.path }, el("span", { class: "i", text: e.dir ? "▸" : "" }), el("span", { text: e.name }));
    row.dataset.path = e.path;
    into.append(row);
    if (e.dir) {
      const kids = el("div", { class: "hidden" });
      into.append(kids);
      let loaded = false;
      const toggle = async () => {
        const open = kids.classList.toggle("hidden") === false;
        row.firstChild.textContent = open ? "▾" : "▸";
        if (open) openDirs.add(e.path); else openDirs.delete(e.path);
        if (open && !loaded) { loaded = true; await listDir(e.path, kids, depth + 1); }
      };
      row.addEventListener("click", toggle);
      if (openDirs.has(e.path)) { openDirs.delete(e.path); await toggle(); }
    } else {
      row.addEventListener("click", () => openFile(e.path));
    }
  }
  return r;
}

const openDirs = new Set(); // folders open in the tree, kept across refreshes
let refreshing = null;
// Draw the tree again, keeping open folders and the file shown.
function refreshTree() {
  clearTimeout(refreshing);
  refreshing = setTimeout(async () => {
    const tree = $("#tree");
    const scroll = tree.scrollTop;
    tree.textContent = "";
    await listDir(state.dir, tree, 0);
    tree.scrollTop = scroll;
    if (state.file) markTree(state.file.path);
  }, 150);
}

async function showRoot(dir) {
  state.dir = dir;
  drawProject();
  drawProblems();
  const tree = $("#tree");
  tree.textContent = "";
  const r = await listDir(dir, tree, 0);
  if (!r) return;
  if (!state.roots.length) {
    state.roots = r.roots;
    const sel = $("#roots");
    for (const p of r.roots) sel.append(el("option", { value: p, text: p }));
    sel.append(el("option", { value: "", text: "Another folder…" }));
    sel.value = r.dir;
  }
}
$("#roots").addEventListener("change", async (e) => {
  let dir = e.target.value;
  if (!dir) {
    dir = prompt("Folder to show (read only):", state.dir || "");
    if (!dir) { e.target.value = state.dir; return; }
    if (![...e.target.options].some((o) => o.value === dir)) e.target.insertBefore(el("option", { value: dir, text: dir }), e.target.lastChild);
    e.target.value = dir;
  }
  showRoot(dir);
});

function markTree(path) {
  for (const r of document.querySelectorAll(".code-entry.file")) r.classList.toggle("on", r.dataset.path === path);
}

// ---------------------------------------------------------------- the view

async function openFile(path, why) {
  let f;
  try { f = await call("code_open", { path }); } catch (e) {
    // A file a restore or the model removed: say so in the view.
    if (/cannot find|not find|No such file|os error 2/i.test(String(e))) {
      if (state.file?.path === path) {
        state.file = null;
        setSel(null);
        $("#outline").classList.add("hidden");
        $("#view").textContent = "";
        $("#view").append(el("div", { class: "muted", style: "padding:12px", text: `${baseName(path)} no longer exists. It may have been undone or moved to Lu's trash; the histories on the right can bring it back.` }));
      }
      refreshTree();
      return;
    }
    toast(String(e));
    return;
  }
  const same = state.file?.path === f.path;
  const scroll = $("#view").scrollTop;
  state.file = f;
  if (!same) setSel(null);
  $("#path").textContent = "";
  $("#path").append(el("span", { class: "mono", text: f.path }));
  if (why) $("#path").append(el("span", { class: "code-why", text: why }));
  markTree(f.path);
  await draw();
  if (same) $("#view").scrollTop = scroll;
  drawOutline();
}

function tokenLine(line) {
  const row = el("span", { class: "code-text" });
  for (const t of line) {
    const s = el("span", { text: t.content });
    const st = t.htmlStyle;
    if (typeof st === "string") s.setAttribute("style", st);
    else if (st) for (const [k, v] of Object.entries(st)) s.style.setProperty(k, v);
    else if (t.color) s.style.color = t.color;
    row.append(s);
  }
  return row;
}

async function draw() {
  const f = state.file;
  const view = $("#view");
  view.textContent = "";
  if (!f) return;
  await hlReady;
  let lines;
  try {
    if (hl && f.lang !== "text") lines = hl.codeToTokens(f.text, { lang: f.lang, themes: { light: "github-light", dark: "github-dark" } }).tokens;
  } catch (e) { console.warn("no colours for", f.lang, e); }
  if (!lines) lines = f.text.split("\n").map((l) => [{ content: l }]);
  if (lines.length && f.text.endsWith("\n") && lines[lines.length - 1].every((t) => !t.content)) lines.pop();
  const frag = document.createDocumentFragment();
  lines.forEach((line, i) => {
    const n = i + 1;
    const num = el("span", { class: "code-num", text: String(n), title: "Click to point at this line (Shift+click for a range)" });
    num.addEventListener("click", (e) => {
      if (e.shiftKey && state.anchor) setSel([Math.min(state.anchor, n), Math.max(state.anchor, n)]);
      else { state.anchor = n; setSel([n, n]); }
    });
    const row = el("div", { class: "code-line" }, num, tokenLine(line));
    row.dataset.n = n;
    frag.append(row);
  });
  view.append(frag);
  paintSel();
}

// Selecting text in the code selects those lines.
document.addEventListener("selectionchange", () => {
  const s = document.getSelection();
  if (!s || s.isCollapsed || !state.file) return;
  const line = (node) => (node?.nodeType === 3 ? node.parentElement : node)?.closest?.(".code-line");
  const a = line(s.anchorNode), b = line(s.focusNode);
  if (!a || !b) return;
  const x = +a.dataset.n, y = +b.dataset.n;
  setSel([Math.min(x, y), Math.max(x, y)], true);
});

function symbolAt(first, last) {
  const s = (state.file?.symbols || []).filter((d) => d.start <= first && last <= d.end);
  return s.sort((a, b) => (a.end - a.start) - (b.end - b.start))[0] || null;
}

function setSel(sel, fromText = false) {
  state.sel = sel;
  if (!fromText) document.getSelection()?.removeAllRanges();
  paintSel();
  const bar = $("#point");
  $("#hint").classList.toggle("hidden", !!sel);
  if (!sel || !state.file) { bar.classList.add("hidden"); return; }
  const [a, b] = sel;
  const sym = symbolAt(a, b);
  const lines = a === b ? `line ${a}` : `lines ${a}–${b}`;
  $("#point-what").textContent = `${baseName(state.file.path)}, ${lines}${sym ? ` · inside ${sym.kind} ${sym.name}` : ""}`;
  bar.classList.remove("hidden");
}
function paintSel() {
  for (const r of document.querySelectorAll(".code-line.sel")) r.classList.remove("sel");
  if (!state.sel) return;
  const [a, b] = state.sel;
  for (let n = a; n <= b; n++) document.querySelector(`.code-line[data-n="${n}"]`)?.classList.add("sel");
}

$("#point-clear").addEventListener("click", () => setSel(null));
$("#point-go").addEventListener("click", async () => {
  if (!state.sel || !state.file) return;
  try {
    const r = await call("code_point", { chat: state.chat, path: state.file.path, start: state.sel[0], end: state.sel[1] });
    toast(`Attached to your next message: ${r.label}`);
    setSel(null);
  } catch (e) { toast(String(e)); }
});

function drawOutline() {
  const box = $("#outline");
  box.textContent = "";
  const syms = state.file?.symbols || [];
  box.classList.toggle("hidden", !syms.length);
  if (!syms.length) return;
  box.append(el("div", { class: "faint code-outline-head", text: "In this file" }));
  for (const s of syms) {
    const depth = syms.filter((o) => o !== s && o.start <= s.start && s.end <= o.end).length;
    box.append(el("div", { class: "code-sym", style: `padding-left:${6 + depth * 12}px`, title: `Lines ${s.start}–${s.end}. Click to select it.`, onclick: () => {
      setSel([s.start, s.end]);
      document.querySelector(`.code-line[data-n="${s.start}"]`)?.scrollIntoView({ block: "center" });
    } }, el("span", { class: "k", text: s.kind }), el("span", { text: s.name })));
  }
}

// ---------------------------------------------------------------- problems

// What the last builds and test runs found, errors first. Click one to see
// the code. Stale: the file changed since; a new run will check it again.
let problemsOpen = true;
async function drawProblems() {
  const box = $("#problems");
  box.textContent = "";
  let r;
  try { r = await call("problems", { dir: state.dir || null }); } catch { return; }
  const list = r.problems;
  const errors = list.filter((p) => p.severity === "error").length;
  const warnings = list.filter((p) => p.severity === "warning").length;
  const head = el("div", { class: "code-problems-head", onclick: () => { problemsOpen = !problemsOpen; drawProblems(); } },
    el("b", { text: "Problems" }),
    el("span", { class: "faint", text: r.automation ? (list.length ? `${errors} error${errors === 1 ? "" : "s"}, ${warnings} warning${warnings === 1 ? "" : "s"}` : "none found by the last runs") : "IDE automation is off for this project" }),
    el("span", { class: "faint", style: "margin-left:auto", text: problemsOpen ? "▾" : "▸" }));
  box.append(head);
  if (!problemsOpen || !list.length) return;
  const rows = el("div", { class: "scroll code-problems-list" });
  for (const p of list.slice(0, 300)) {
    const where = p.file ? `${p.file}${p.line ? ":" + p.line : ""}` : "";
    rows.append(el("div", { class: `code-problem sev-${p.severity}${p.stale ? " stale" : ""}${p.external ? " external" : ""}`, title: p.stale ? "The file changed after this was found" : p.external ? "Outside the project" : "Show this in the code", onclick: () => p.path && showProblem(p) },
      el("span", { class: "sev", text: p.severity === "error" ? "●" : p.severity === "warning" ? "▲" : "·" }),
      el("span", { class: "msg", text: p.message + (p.count > 1 ? ` (×${p.count})` : "") + (p.caused ? ` — and ${p.caused} more caused by this` : "") }),
      el("span", { class: "faint where", text: where + (p.stale ? " · changed since" : "") + (p.external ? " · outside" : "") })));
  }
  if (list.length > 300) rows.append(el("div", { class: "faint", style: "padding:4px 10px", text: `${list.length - 300} more not shown` }));
  box.append(rows);
}
async function showProblem(p) {
  if (state.file?.path !== p.path) await openFile(p.path);
  if (p.line) {
    setSel([p.line, p.line]);
    document.querySelector(`.code-line[data-n="${p.line}"]`)?.scrollIntoView({ block: "center" });
  }
}
on("problems-changed", () => drawProblems());

// ---------------------------------------------------------------- project

const runs = new Map(); // root|folder -> running test run id
on("test-run", (ev) => {
  const key = `${ev.root}|${ev.folder}`;
  if (ev.state === "running") runs.set(key, ev.id);
  else {
    runs.delete(key);
    toast(`Tests ${ev.state === "pass" ? "passed" : ev.state === "fail" ? "failed" : ev.state}. ${ev.state === "error" ? ev.summary : "The result is in the conversation."}`, 6000);
  }
  drawProject();
});

// What Lu detected in the folder on the left: the model gets the same, in
// short, with every message. Your own commands win.
async function drawProject() {
  const box = $("#project");
  box.textContent = "";
  let p;
  try { p = await call("project_profile", { dir: state.dir || null }); } catch (e) { box.append(el("div", { class: "faint", text: String(e) })); return; }
  const head = el("div", { class: "code-time-head" }, el("b", { text: "Project" }), el("span", { class: "faint", title: p.root, text: p.root }));
  const auto = await call("problems", { dir: p.root }).then((r) => r.automation).catch(() => true);
  head.append(el("div", { style: "display:flex;gap:6px;margin-top:4px;flex-wrap:wrap" },
    el("button", { class: "btn ghost code-cp-one", title: "Look at the folder again", onclick: drawProject }, "Detect again"),
    el("label", { class: "faint", style: "display:flex;gap:4px;align-items:center;font-size:12px", title: "Read build and test output, keep the problems list and failure counts. Checkpoints stay on either way." },
      el("input", { type: "checkbox", checked: auto, onchange: async (e) => { try { await call("set_automation", { root: p.root, on: e.target.checked }); drawProblems(); } catch (err) { toast(String(err)); } } }), "IDE automation")));
  box.append(head);
  const list = el("div", { class: "code-project-list" });
  box.append(list);
  // D3 evidence: the crash log (owner answer IDE-07 Q8: review after about
  // 30 crashes or a month).
  call("crash_summary").then((cs) => {
    if (!cs.total) return;
    const open = cs.open.map((o) => `${o.count} ${o.kind.toLowerCase()} (${o.language})`).join(", ");
    head.append(el("div", { class: "faint", style: "font-size:12px;margin-top:4px", title: "Kept on this PC only. It helps decide whether Lu needs a step-through debugger.", text: `Crash log: ${cs.total} crash${cs.total === 1 ? "" : "es"}, ${cs.resolved} resolved${open ? ` · open: ${open}` : ""}` }));
  }).catch(() => {});
  for (const n of p.notes) list.append(el("div", { class: "muted code-empty", text: n.charAt(0).toUpperCase() + n.slice(1) + "." }));
  for (const c of p.components) {
    const card = el("div", { class: "code-cp" });
    card.append(el("div", { class: "code-cp-q" }, el("b", { text: c.language }), c.folder ? ` in ${c.folder}` : "", c.tool ? ` · ${c.tool}` : ""));
    card.append(el("div", { class: "faint", style: "font-size:12px;margin-bottom:4px", text: [`Confidence ${c.confidence.toLowerCase()}`, c.pin ? `version ${c.pin}` : null, c.tests == null ? null : c.tests ? `about ${c.tests} test${c.tests === 1 ? "" : "s"} in the source` : "no tests found"].filter(Boolean).join(" · ") }));
    if (!c.flags.includes("unsupported language")) {
      for (const [field, label] of [["prepare", "Prepare"], ["build", "Build"], ["test", "Test"], ["run", "Run"]]) {
        const v = c[field];
        const mine = c.overridden.includes(field);
        if (!v && !mine && field !== "test") continue;
        const cmd = el("div", { class: "code-cmd-v", text: v || "—" });
        card.append(el("div", { class: "code-cmd" }, el("div", { class: "code-cp-f" },
          el("span", { class: "faint", style: "flex:1", text: label + (mine ? " (yours)" : "") }),
          mine ? el("button", { class: "btn ghost code-cp-one", title: "You set this command. Go back to what Lu detected.", onclick: async () => { try { await call("project_set", { root: p.root, folder: c.folder, language: c.language, field, value: null }); drawProject(); } catch (e) { toast(String(e)); } } }, "Use Lu's") : null,
          el("button", { class: "btn ghost code-cp-one", title: `Change the ${label.toLowerCase()} command`, onclick: async () => {
            const nv = await promptBox(`${label} command`, v, "The command to use", "Save");
            if (nv === null || nv === undefined) return;
            try { await call("project_set", { root: p.root, folder: c.folder, language: c.language, field, value: nv }); drawProject(); } catch (e) { toast(String(e)); }
          } }, "Change")), cmd));
      }
    }
    if (c.test && !c.flags.includes("unsupported language")) {
      const run = runs.get(`${p.root}|${c.folder}`);
      card.append(el("div", { style: "display:flex;gap:6px;align-items:center;margin-top:6px" },
        run ? el("button", { class: "btn", onclick: () => call("stop_tests", { id: run }).catch((e) => toast(String(e))) }, "Stop") : el("button", { class: "btn primary", title: `Run ${c.test} on this PC`, onclick: async () => {
          try { const id = await call("run_tests", { chat: state.chat, root: p.root, folder: c.folder, language: c.language }); runs.set(`${p.root}|${c.folder}`, id); drawProject(); } catch (e) { toast(String(e), 6000); }
        } }, "Run tests"),
        run ? el("span", { class: "faint", text: "Running…" }) : null));
    }
    const warn = { "toolchain missing": `${c.needs} is not installed on this PC`, ambiguous: `also found: ${c.alternatives.join(", ")}`, "env not prepared": "environment not prepared yet", "unsupported language": "Lu has no recipe for this language yet" };
    const notes = c.flags.filter((f) => warn[f]).map((f) => warn[f]);
    if (notes.length) card.append(el("div", { class: "faint", style: "font-size:12px;margin-top:4px", text: notes.join(" · ") }));
    list.append(card);
  }
}

// ---------------------------------------------------------------- checkpoints

// Two histories: the project's checkpoints (every answer's changes, test
// passes, restores, your saves) and what this conversation changed.
let timeTab = "project";
for (const b of document.querySelectorAll(".code-tabs .subtab")) b.addEventListener("click", () => {
  timeTab = b.dataset.t;
  for (const x of document.querySelectorAll(".code-tabs .subtab")) x.classList.toggle("on", x === b);
  drawTimeline();
});

const kindWords = { "before-batch": "Before Lu's changes", "known-good": "All tests passed", "pre-restore": "Before restore", "failed-attempt": "Failed attempt", restored: "Restored", manual: "Saved by you" };
const ago = (s) => { const m = Math.round((Date.now() / 1000 - s) / 60); return m < 1 ? "just now" : m < 60 ? `${m} min ago` : m < 1440 ? `${Math.round(m / 60)} h ago` : new Date(s * 1000).toLocaleDateString(); };

async function drawProjectHistory(box) {
  let r;
  try { r = await call("project_checkpoints", { dir: state.dir || null }); } catch (e) { box.append(el("div", { class: "notice", text: String(e) })); return; }
  const list = r.checkpoints;
  const lastPre = list.find((c) => c.kind === "pre-restore");
  box.append(el("div", { style: "display:flex;gap:6px;margin:0 0 8px;flex-wrap:wrap" },
    el("button", { class: "btn ghost code-cp-one", title: "Keep the project as it is now; never thinned", onclick: async () => {
      const label = await promptBox("Save checkpoint", "", "A name (optional)", "Save");
      try { await call("checkpoint_save", { dir: r.root, label }); toast("Checkpoint saved."); drawTimeline(); } catch (e) { toast(String(e)); }
    } }, "Save checkpoint"),
    lastPre && list[0]?.kind === "restored" ? el("button", { class: "btn ghost code-cp-one", title: "Put back what was there before the last restore", onclick: () => projectRestore(r.root, lastPre.seq, null, "Undo the last restore") }, "Undo last restore") : null));
  if (!list.length) {
    box.append(el("div", { class: "muted code-empty", text: r.managed ? "No checkpoints yet. Lu makes one before each answer's first change or command." : "Lu keeps checkpoints for folders it recognizes as a project (see Project above)." }));
    return;
  }
  for (const c of list) {
    const card = el("div", { class: "code-cp" + (c.kind === "restored" || c.kind === "pre-restore" ? " restore" : "") + (c.kind === "known-good" ? " good" : "") });
    card.append(el("div", { class: "code-cp-q", title: c.reason, text: c.label }));
    card.append(el("div", { class: "faint", style: "font-size:12px;margin-bottom:6px", text: [kindWords[c.kind] !== c.label ? kindWords[c.kind] : null, ago(c.at), `${c.files} file${c.files === 1 ? "" : "s"} changed`, c.pinned ? "pinned" : null].filter(Boolean).join(" · ") }));
    card.append(el("div", { style: "display:flex;gap:6px;flex-wrap:wrap" },
      el("button", { class: "btn code-cp-one", onclick: () => projectRestore(r.root, c.seq, null, c.label) }, "Restore"),
      el("button", { class: "btn ghost code-cp-one", title: "What this checkpoint changed", onclick: () => showDiff(r.root, c, false) }, "Changes"),
      el("button", { class: "btn ghost code-cp-one", title: "How the project differs from this checkpoint now", onclick: () => showDiff(r.root, c, true) }, "Compare to now"),
      el("button", { class: "btn ghost code-cp-one", title: c.pinned ? "Let it be thinned with age" : "Never thin this one", onclick: async () => { try { await call("checkpoint_pin", { dir: r.root, seq: c.seq, pinned: !c.pinned }); drawTimeline(); } catch (e) { toast(String(e)); } } }, c.pinned ? "Unpin" : "Pin")));
    box.append(card);
  }
}

// No confirmation: every restore can be undone (IDE-06 principle 7).
async function projectRestore(root, seq, paths, what) {
  try {
    const r = await call("checkpoint_restore", { dir: root, seq, paths, chat: state.chat });
    const n = r.changed.length;
    toast(`Restored to “${what}”. ${n} file${n === 1 ? "" : "s"} changed.${r.manifests.length ? " Dependency files changed; the environment may need preparing again." : ""}`, 7000);
    if (state.file) openFile(state.file.path).catch(() => {});
  } catch (e) { toast(String(e), 7000); }
  drawTimeline();
  drawProblems();
  refreshTree();
}

// A read-only coloured diff in place of the code view.
async function showDiff(root, c, now) {
  let text;
  try { text = await call("checkpoint_diff", { dir: root, seq: c.seq, now }); } catch (e) { toast(String(e)); return; }
  state.file = null;
  setSel(null);
  $("#outline").classList.add("hidden");
  $("#path").textContent = "";
  $("#path").append(el("span", { text: now ? `How the project differs from “${c.label}” now` : `What changed in “${c.label}”` }));
  const view = $("#view");
  view.textContent = "";
  if (!text.trim()) { view.append(el("div", { class: "muted", style: "padding:12px", text: "No differences." })); return; }
  const frag = document.createDocumentFragment();
  for (const line of text.split("\n")) {
    const cls = line.startsWith("diff --git") ? "d-file" : line.startsWith("@@") ? "d-hunk" : line.startsWith("+") && !line.startsWith("+++") ? "d-add" : line.startsWith("-") && !line.startsWith("---") ? "d-del" : "";
    frag.append(el("div", { class: "code-line diff " + cls }, el("span", { class: "code-text", text: line || " " })));
  }
  view.append(frag);
}

async function drawTimeline() {
  const box = $("#timeline");
  box.textContent = "";
  if (timeTab === "project") { await drawProjectHistory(box); return; }
  if (!state.chat) {
    box.append(el("div", { class: "muted code-empty", text: "Open the code view from a conversation to see what its answers changed." }));
    return;
  }
  let list;
  try { list = await call("code_timeline", { chat: state.chat }); } catch (e) { box.append(el("div", { class: "notice", text: String(e) })); return; }
  if (!list.length) {
    box.append(el("div", { class: "muted code-empty", text: "No changes yet. Each answer that changes files becomes a checkpoint here." }));
    return;
  }
  for (const c of list) {
    const card = el("div", { class: "code-cp" + (c.restore ? " restore" : "") });
    card.append(el("div", { class: "code-cp-q", text: c.restore ? "You restored files" : (c.asked || "An answer") }));
    const by = c.restore ? "this restore" : "this answer";
    for (const f of c.files) {
      const what = f.made ? `made by ${by}` : f.removed ? `removed by ${by}` : `changed by ${by}`;
      const undoTip = f.made ? `Undo: move this file to Lu's trash (it did not exist before ${by})` : f.removed ? `Undo: bring this file back` : `Undo: put this file back as it was before ${by}`;
      card.append(el("div", { class: "code-cp-f" },
        el("span", { class: "code-cp-name", title: f.path, text: baseName(f.path), onclick: () => !f.removed && openFile(f.path) }),
        el("span", { class: "faint", text: what }),
        el("button", { class: "btn ghost code-cp-one", title: undoTip, onclick: () => restore(c, f.path) }, "Undo")));
    }
    card.append(el("button", { class: "btn", style: "margin-top:6px", title: `Put every file back as it was before ${by}`, onclick: () => restore(c, null) }, c.restore ? "Undo this restore" : "Undo this answer"));
    if (!c.restore) card.append(el("div", { class: "faint", style: "font-size:11.5px;margin-top:4px", text: "To go back to a version instead, use Project history." }));
    box.append(card);
  }
}

async function restore(c, path) {
  const by = c.restore ? "this restore" : "this answer";
  const files = path ? c.files.filter((f) => f.path === path) : c.files;
  const made = files.filter((f) => f.made).map((f) => baseName(f.path));
  const back = files.filter((f) => !f.made).map((f) => baseName(f.path));
  const lines = [];
  if (back.length) lines.push(`Back to how they were before ${by}: ${back.join(", ")}.`);
  if (made.length) lines.push(`${by.charAt(0).toUpperCase() + by.slice(1)} made ${made.join(", ")}, so ${made.length === 1 ? "it goes" : "they go"} to Lu's trash.`);
  lines.push("This is recorded too, so you can undo it the same way.");
  const ok = await confirmBox(c.restore ? "Undo this restore?" : path ? `Undo ${baseName(path)}?` : "Undo this answer?", lines.join(" "), "Undo", false);
  if (!ok) return;
  try {
    const r = await call("code_restore", { chat: state.chat, turn: c.turn, path });
    toast(r.summary.split("\n")[0], 6000);
    if (state.file) openFile(state.file.path).catch(() => {});
  } catch (e) { toast(String(e), 6000); }
  drawTimeline();
  refreshTree();
}

// ---------------------------------------------------------------- events

async function setChat(id) {
  state.chat = id || null;
  $("#chat-name").textContent = "";
  if (state.chat) {
    try {
      const lib = await call("library");
      const c = lib.chats.find((x) => x.id === state.chat);
      $("#chat-name").textContent = c ? c.title : "";
    } catch {}
  }
  drawTimeline();
}

on("open-tab", (id) => setChat(id));
on("code-chat", (id) => { if (id !== state.chat) setChat(id); });
on("code-changed", (ev) => { if (ev.chat === state.chat || !ev.chat) drawTimeline(); });
on("checkpoints-changed", () => { if (timeTab === "project") drawTimeline(); refreshTree(); });
on("library-changed", () => refreshTree());
on("chat-event", (ev) => {
  // Not tied to a conversation yet: take the one Lu is answering in.
  if (!state.chat && ev.chat) setChat(ev.chat);
  if (ev.chat !== state.chat) return;
  if (ev.type === "file" && $("#follow").checked) openFile(ev.path, ev.changed ? "Lu just wrote this" : "Lu is reading this");
  if ((ev.type === "file" && ev.changed) || ev.type === "finished" || ev.type === "action-done") refreshTree();
  if (ev.type === "finished" || (ev.type === "file" && ev.changed)) drawTimeline();
  if (ev.type === "finished") drawProject();
});
window.matchMedia("(prefers-color-scheme: dark)").addEventListener("change", applyTheme);
window.addEventListener("storage", (e) => { if (e.key === "lu-theme") applyTheme(); });

showRoot(undefined);
setChat(state.chat);
// Ask the main window which conversation is open (it answers with code-chat).
if (!state.chat) T.event.emit("code-ask", null).catch(() => {});
$("#refresh").addEventListener("click", () => { refreshTree(); drawProject(); drawTimeline(); });
