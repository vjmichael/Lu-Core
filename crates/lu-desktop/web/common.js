import { parseChart, drawChart, drawTable } from "./charts.js";
import { mediaItem, embeddable, youtubeId, parseGallery, drawGallery } from "./media.js";
// Shared by Lu's windows: commands, events, theme, menus, dialogs, and a
// safe formatter for replies (text nodes only; model output is never HTML).

const T = window.__TAURI__;
export const call = (cmd, args = {}) => T.core.invoke(cmd, args);
export const on = (event, fn) => T.event.listen(event, (e) => fn(e.payload));

// ---------- theme: light, dark, or follow Windows ----------
const media = matchMedia("(prefers-color-scheme: dark)");
export function themeChoice() {
  try { return localStorage.getItem("lu-theme") || "light"; } catch { return "light"; }
}
export function applyTheme() {
  const c = themeChoice();
  const dark = c === "dark" || (c === "system" && media.matches);
  document.documentElement.dataset.theme = dark ? "dark" : "light";
}
export function setTheme(c) {
  try { localStorage.setItem("lu-theme", c); } catch {}
  applyTheme();
}
applyTheme();
media.addEventListener("change", applyTheme);
addEventListener("storage", (e) => { if (e.key === "lu-theme") applyTheme(); });

// ---------- small DOM helpers ----------
export function el(tag, attrs = {}, ...kids) {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v == null || v === false) continue;
    if (k === "class") n.className = v;
    else if (k.startsWith("on")) n.addEventListener(k.slice(2), v);
    else if (k === "text") n.textContent = v;
    else n.setAttribute(k, v === true ? "" : v);
  }
  for (const k of kids.flat()) if (k != null) n.append(k.nodeType ? k : document.createTextNode(String(k)));
  return n;
}
export const $ = (s, r = document) => r.querySelector(s);

export function bytes(n) {
  if (!n) return "0 B";
  const u = ["B", "KB", "MB", "GB", "TB"];
  const i = Math.min(u.length - 1, Math.floor(Math.log(n) / Math.log(1024)));
  return `${(n / 1024 ** i).toFixed(i >= 3 ? 1 : 0)} ${u[i]}`;
}
export function when(iso) {
  const d = new Date(iso.endsWith("Z") ? iso : iso + "Z");
  const days = (Date.now() - d) / 864e5;
  if (days < 1 && new Date().getDate() === d.getDate()) return d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  if (days < 7) return d.toLocaleDateString([], { weekday: "short" });
  return d.toLocaleDateString([], { month: "short", day: "numeric" });
}

// ---------- menus, dialogs, notices ----------
let openMenu = null;
export function menu(x, y, items) {
  closeMenu();
  const m = el("div", { class: "menu" });
  for (const it of items) {
    if (it === "-") { m.append(el("hr")); continue; }
    m.append(el("button", { class: it.danger ? "danger" : null, onclick: () => { closeMenu(); it.run(); } }, it.label));
  }
  document.body.append(m);
  const r = m.getBoundingClientRect();
  m.style.left = Math.min(x, innerWidth - r.width - 8) + "px";
  m.style.top = Math.min(y, innerHeight - r.height - 8) + "px";
  openMenu = m;
  setTimeout(() => addEventListener("click", closeMenu, { once: true }), 0);
}
export function closeMenu() { if (openMenu) { openMenu.remove(); openMenu = null; } }
addEventListener("keydown", (e) => { if (e.key === "Escape") closeMenu(); });

function dialog(build) {
  return new Promise((resolve) => {
    const veil = el("div", { class: "veil" });
    const box = el("div", { class: "panel lit dialog" });
    const done = (v) => { veil.remove(); resolve(v); };
    build(box, done);
    veil.append(box);
    veil.addEventListener("mousedown", (e) => { if (e.target === veil) done(null); });
    box.addEventListener("keydown", (e) => { if (e.key === "Escape") done(null); });
    document.body.append(veil);
    (box.querySelector("input,button.primary,button.danger-main") || box.querySelector("button"))?.focus();
  });
}
export function confirmBox(title, text, yes = "Delete", danger = true) {
  return dialog((box, done) => {
    box.append(el("h3", { text: title }), el("p", { text }),
      el("div", { class: "row" },
        el("button", { class: "btn", onclick: () => done(false) }, "Cancel"),
        el("button", { class: danger ? "btn amber danger-main" : "btn primary", onclick: () => done(true) }, yes)));
  });
}
export function choiceBox(title, text, choices) {
  return dialog((box, done) => {
    box.append(el("h3", { text: title }), el("p", { text }),
      el("div", { class: "row" },
        el("button", { class: "btn", onclick: () => done(null) }, "Cancel"),
        ...choices.map((c) => el("button", { class: c.primary ? "btn amber danger-main" : "btn", onclick: () => done(c.value) }, c.label))));
  });
}
export function promptBox(title, value = "", placeholder = "", yes = "Save") {
  return dialog((box, done) => {
    const input = el("input", { class: "input", value, placeholder });
    input.addEventListener("keydown", (e) => { if (e.key === "Enter") done(input.value.trim() || null); });
    box.append(el("h3", { text: title }), input,
      el("div", { class: "row" },
        el("button", { class: "btn", onclick: () => done(null) }, "Cancel"),
        el("button", { class: "btn primary", onclick: () => done(input.value.trim() || null) }, yes)));
    setTimeout(() => { input.focus(); input.select(); }, 0);
  });
}
export function toast(text, ms = 4200) {
  const t = el("div", { class: "toast", text });
  document.body.append(t);
  setTimeout(() => t.remove(), ms);
}

// ---------- replies: a small Markdown subset, as DOM nodes ----------
// TeX as KaTeX HTML; the source as plain text if KaTeX is missing or the TeX
// is broken past what KaTeX shows in red.
export function mathNode(tex, display) {
  const n = el(display ? "div" : "span", { class: display ? "math math-block" : "math" });
  if (window.katex) {
    try { window.katex.render(tex, n, { displayMode: display, throwOnError: false, strict: "ignore", trust: false, maxExpand: 500, maxSize: 20 }); return n; }
    catch {}
  }
  n.textContent = display ? tex : `$${tex}$`;
  return n;
}
// Inline math: $…$ (not prices like "$5 and $10": no space just inside the
// dollars, no digit right after the closing one, not \$), $$…$$ and \(…\).
const MATH = String.raw`\$\$[^$]+?\$\$|(?<![\\$])\$(?=[^\s$])(?:[^$\n\\]|\\.)+?(?<=[^\s\\])\$(?![\d$])|\\\(.+?\\\)`;
function inline(text, parent) {
  // `code`, math, **bold**, *italic*, [links](https://…) and bare https://
  // links; everything else is plain text.
  const re = new RegExp(String.raw`(\x60[^\x60\n]+\x60|` + MATH + String.raw`|\*\*[^*\n]+\*\*|\*[^*\n]+\*|\[[^\]\n]+\]\(https?:\/\/[^)\s]+\)|https?:\/\/[^\s<>()]+[^\s<>().,;:!?'"\]])`, "g");
  let last = 0, m;
  while ((m = re.exec(text))) {
    if (m.index > last) parent.append(unescapeDollar(text.slice(last, m.index)));
    const t = m[0];
    if (t.startsWith("$$")) parent.append(mathNode(t.slice(2, -2).trim(), true));
    else if (t.startsWith("$")) parent.append(mathNode(t.slice(1, -1), false));
    else if (t.startsWith("\\(")) parent.append(mathNode(t.slice(2, -2), false));
    else if (t.startsWith("[")) { const m = t.match(/^\[([^\]]+)\]\((.+)\)$/); parent.append(link(m[1], m[2])); }
    else if (/^https?:/.test(t)) parent.append(link(t, t));
    else if (t.startsWith("`")) parent.append(el("code", { text: t.slice(1, -1) }));
    else if (t.startsWith("**")) parent.append(el("strong", { text: t.slice(2, -2) }));
    else parent.append(el("em", { text: t.slice(1, -1) }));
    last = m.index + t.length;
  }
  if (last < text.length) parent.append(unescapeDollar(text.slice(last)));
}
// "\$" is how a model writes a plain dollar sign next to math.
const unescapeDollar = (s) => s.replaceAll("\\$", "$");
// Links open in the user's own browser, never inside Lu.
function link(text, url) {
  const a = el("a", { class: "link", href: url, title: url, text });
  a.addEventListener("click", (e) => { e.preventDefault(); call("open_link", { url }).catch((err) => toast(String(err))); });
  return a;
}
// "![caption](src)" lines (one or more images on a line, or a bare YouTube /
// media address on its own line): the items to embed, or null.
function mediaLine(line) {
  const t = line.trim();
  const imgs = [...t.matchAll(/!\[([^\]]*)\]\(([^)\s]+)\)/g)];
  if (imgs.length && !t.replace(/!\[[^\]]*\]\([^)\s]+\)/g, "").trim()) return imgs.map((m) => ({ src: m[2], caption: m[1] }));
  if (/^(https?:\/\/|[a-z]:[\\/])\S+$/i.test(t) && (youtubeId(t) || embeddable(t))) return [{ src: t }];
  return null;
}

// ---------------------------------------------------------------- choices

// Lu can ask with buttons or a short questionnaire: a ```choices block of
// JSON. One question with plain options: buttons, a click answers. Several
// questions, several answers, or typed answers: a small form. The answer
// goes back as the user's own message (the window sets the sender).
let choiceSender = null;
export function onChoice(fn) { choiceSender = fn; }

function parseChoices(src) {
  const o = JSON.parse(src);
  const qs = Array.isArray(o.questions) ? o.questions : [o];
  const questions = qs.slice(0, 8).map((q) => ({
    question: String(q.question || q.text || "").slice(0, 300),
    options: (Array.isArray(q.options) ? q.options : []).slice(0, 8).map((x) => String(typeof x === "object" && x ? x.label ?? x.value ?? "" : x).slice(0, 120)).filter(Boolean),
    multiple: !!q.multiple,
    other: !!q.other || q.type === "text",
    text: q.type === "text" || !Array.isArray(q.options) || !q.options.length,
  })).filter((q) => q.question);
  if (!questions.length) throw new Error("no question");
  return { title: String(o.title || "").slice(0, 200), questions };
}

function drawChoices(c) {
  const box = el("div", { class: "choices" });
  if (c.title) box.append(el("div", { class: "choices-title", text: c.title }));
  const send = (text) => {
    if (!choiceSender) return;
    box.classList.add("answered");
    for (const x of box.querySelectorAll("button, input, textarea")) x.disabled = true;
    choiceSender(text);
  };
  const single = c.questions.length === 1 && !c.questions[0].multiple && !c.questions[0].text && !c.questions[0].other;
  if (single) {
    const q = c.questions[0];
    box.append(el("div", { class: "choices-q", text: q.question }));
    box.append(el("div", { class: "choices-buttons" }, q.options.map((o, i) => el("button", { class: "btn" + (i === 0 ? " primary" : ""), onclick: (e) => { e.currentTarget.classList.add("chosen"); send(o); } }, o))));
    return box;
  }
  const fields = [];
  c.questions.forEach((q, n) => {
    const block = el("div", { class: "choices-block" }, el("div", { class: "choices-q", text: `${c.questions.length > 1 ? n + 1 + ". " : ""}${q.question}` }));
    const name = `q${Math.random().toString(36).slice(2)}`;
    const inputs = q.options.map((o) => {
      const input = el("input", { type: q.multiple ? "checkbox" : "radio", name, value: o });
      block.append(el("label", { class: "choices-opt" }, input, el("span", { text: o })));
      return input;
    });
    let other = null;
    if (q.other || q.text) {
      other = el("input", { class: "input", placeholder: q.text ? "Your answer" : "Other (type your own)" });
      block.append(other);
    }
    fields.push(() => {
      const picked = inputs.filter((x) => x.checked).map((x) => x.value);
      if (other && other.value.trim()) picked.push(other.value.trim());
      return [q.question, picked.join(", ")];
    });
    box.append(block);
  });
  box.append(el("div", { class: "choices-buttons" }, el("button", { class: "btn primary", onclick: () => {
    const answers = fields.map((f) => f());
    if (answers.every(([, a]) => !a)) return;
    send(answers.length === 1 ? answers[0][1] : answers.map(([q, a]) => `${q}\n→ ${a || "(no answer)"}`).join("\n"));
  } }, "Send answers")));
  return box;
}

// `streaming`: the answer is still being written. Pictures, music and
// video wait for the end (owner, 2026-11-30), so the text does not jump
// around while it streams; one quiet line says they are coming.
export function renderReply(text, into, opts = {}) {
  into.textContent = "";
  let waitNote = false;
  const mediaLater = () => {
    if (waitNote) return;
    waitNote = true;
    into.append(el("div", { class: "note-line media-later", text: "Pictures and videos appear when the answer is finished." }));
  };
  const lines = text.split("\n");
  let i = 0, list = null, para = [];
  const flush = () => {
    if (para.length) { const p = el("p"); inline(para.join("\n"), p); into.append(p); para = []; }
  };
  while (i < lines.length) {
    const line = lines[i];
    if (line.startsWith("```")) {
      flush(); list = null;
      const lang = line.slice(3).trim().toLowerCase();
      const code = [];
      i++;
      while (i < lines.length && !lines[i].startsWith("```")) code.push(lines[i++]);
      const closed = i < lines.length;
      i++;
      if (lang === "choices" || lang === "questions") {
        if (!closed) { into.append(el("div", { class: "chart chart-wait", text: "Preparing a question…" })); continue; }
        try { into.append(drawChoices(parseChoices(code.join("\n")))); }
        catch { into.append(el("pre", {}, el("code", { text: code.join("\n") }))); }
        continue;
      }
      if (lang === "gallery") {
        if (!closed || opts.streaming) { mediaLater(); continue; }
        try { into.append(drawGallery(parseGallery(code.join("\n")))); }
        catch (e) { into.append(el("div", { class: "note-line", text: `This gallery could not be shown: ${e.message}.` })); }
        continue;
      }
      // Chart data in a plain or json block counts too (models drop the word).
      let isChart = lang === "chart";
      if (!isChart && closed && (lang === "" || lang === "json")) {
        try { const o = JSON.parse(code.join("\n")); isChart = !!o && typeof o === "object" && !Array.isArray(o) && Array.isArray(o.series) && ["bar", "line", "area", "pie", "scatter"].includes(String(o.type).toLowerCase()); } catch {}
      }
      if (isChart) {
        // Still streaming: a placeholder, not half-written JSON.
        if (!closed) { into.append(el("div", { class: "chart chart-wait", text: "Drawing a chart…" })); continue; }
        try { into.append(drawChart(parseChart(code.join("\n")))); }
        catch (e) {
          into.append(el("div", { class: "note-line", text: `This chart could not be drawn: ${e.message}.` }));
          into.append(el("pre", {}, el("code", { text: code.join("\n") })));
        }
        continue;
      }
      into.append(el("pre", {}, el("code", { text: code.join("\n") })));
      continue;
    }
    // Display math: $$…$$ or \[…\] starting a line, on one line or several.
    const open = line.trim().match(/^(\$\$|\\\[)/);
    const close = open && (open[1] === "$$" ? "$$" : "\\]");
    const first = open ? line.trim().slice(2) : "";
    const firstAt = open ? first.indexOf(close) : -1;
    // "$$x$$ and more" is inline math in a sentence, not a block.
    if (open && !(firstAt >= 0 && first.slice(firstAt + 2).trim())) {
      const tex = [];
      let closed = false;
      i++;
      if (firstAt >= 0) { tex.push(first.slice(0, firstAt)); closed = true; }
      else {
        if (first.trim()) tex.push(first);
        while (i < lines.length) {
          const l = lines[i++];
          const at = l.indexOf(close);
          if (at >= 0) { tex.push(l.slice(0, at)); closed = true; break; }
          tex.push(l);
        }
      }
      flush(); list = null;
      // Still streaming: the source as it comes, drawn once it closes.
      into.append(closed ? mathNode(tex.join("\n").trim(), true) : el("div", { class: "math-block faint", text: tex.join("\n") }));
      continue;
    }
    // A markdown table: a header row, a |---| row, then rows.
    if (/^\s*\|.*\|\s*$/.test(line) && /^\s*\|?\s*:?-{2,}/.test(lines[i + 1] || "")) {
      flush(); list = null;
      const rows = [];
      while (i < lines.length && /^\s*\|.*\|\s*$/.test(lines[i])) rows.push(lines[i++]);
      const t = drawTable(rows);
      t.paint(inline);
      into.append(t.node);
      continue;
    }
    // Pictures, music and video on their own lines; several on one line make a row.
    const media = mediaLine(line);
    if (media) {
      flush(); list = null;
      if (opts.streaming) { mediaLater(); i++; continue; }
      const items = [...media];
      into.append(items.length === 1 ? mediaItem(items[0]) : drawGallery({ title: "", layout: "row", columns: items.length, items }));
      i++;
      continue;
    }
    const h = line.match(/^(#{1,3})\s+(.*)/);
    const li = line.match(/^\s*([-*]|\d+\.)\s+(.*)/);
    if (h) { flush(); list = null; const n = el("h" + h[1].length); inline(h[2], n); into.append(n); }
    else if (li) {
      flush();
      const ordered = /\d/.test(li[1]);
      if (!list || (list.tagName === "OL") !== ordered) { list = el(ordered ? "ol" : "ul"); into.append(list); }
      const item = el("li"); inline(li[2], item); list.append(item);
    } else if (!line.trim()) { flush(); list = null; }
    else { list = null; para.push(line); }
    i++;
  }
  flush();
}
