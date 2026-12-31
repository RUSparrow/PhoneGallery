"use strict";
const $ = (s, r = document) => r.querySelector(s);
const MONTHS = ["Январь","Февраль","Март","Апрель","Май","Июнь","Июль","Август","Сентябрь","Октябрь","Ноябрь","Декабрь"];
const MONTHS_G = ["января","февраля","марта","апреля","мая","июня","июля","августа","сентября","октября","ноября","декабря"];
const WD = ["вс","пн","вт","ср","чт","пт","сб"];

const st = {
  items: [], gen: -1, order: [], sel: new Set(), last: null,
  kind: "all", onlyNew: false, src: "", local: null, scan: {}, settings: {}, dirty: true,
  trash: false,                   // showing the phone's trash instead of the gallery
};
const tiles = new Map();          // i -> element
let renderTimer = null;

// ------------------------------------------------------------------ utils
// Decimal units (1 ГБ = 1 000 000 000 байт), the same as the free-space check on the server.
function fmtSize(b) {
  if (b == null) return "";
  const u = ["Б","КБ","МБ","ГБ","ТБ"]; let i = 0;
  while (b >= 1000 && i < u.length - 1) { b /= 1000; i++; }
  return (i >= 3 ? b.toFixed(2) : i === 2 ? b.toFixed(1) : String(Math.round(b))).replace(".", ",") + " " + u[i];
}
function fmtTime(s) {
  if (!isFinite(s) || s < 0) return "—";
  s = Math.round(s); if (s < 60) return s + " с";
  const m = Math.floor(s / 60); if (m < 60) return m + " мин " + (s % 60) + " с";
  return Math.floor(m / 60) + " ч " + (m % 60) + " мин";
}
async function api(path, body) {
  const opt = body === undefined ? {} : { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
  const r = await fetch(path, opt);
  const j = await r.json().catch(() => ({}));
  if (!r.ok || j.error) throw new Error(j.error || ("HTTP " + r.status));
  return j;
}
function toast(msg, err = false, ms = 3500) {
  const t = document.createElement("div"); t.className = "toast" + (err ? " err" : ""); t.textContent = msg;
  document.body.appendChild(t); setTimeout(() => t.remove(), ms);
}
const esc = (s) => String(s).replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`);
const FOLDER = "folder:";         // prefix of folder entries in the device list
const dkey = (it) => it.date.slice(0, 10);
const mkey = (it) => it.date.slice(0, 7);
// Deleted and trashed files stay in st.items (their numbers must not shift) but leave the gallery.
const inGallery = (it) => !it.trashed && !it.deleted;
const inView = (it) => !it.deleted && !!it.trashed === st.trash;

// ------------------------------------------------------------------ live photos
// An iPhone keeps a live photo as two files, IMG_1.HEIC and IMG_1.MOV side by side. The gallery shows them as one photo
// (live: number of its video), and whatever is done to the photo is done to both files (withLive).
const LIVE_MAX = 30e6;            // the video lasts 3 seconds; a longer one only happens to have the same name
function pairLive() {
  const stem = (it) => it.path + "/" + it.name.replace(/\.[^.]*$/, "").toLowerCase(), movs = new Map();
  for (const it of st.items) {
    delete it.live; delete it.liveOf;
    if (inView(it) && /\.mov$/i.test(it.name) && it.size < LIVE_MAX) movs.set(stem(it), it);
  }
  if (movs.size) for (const it of st.items) {
    if (!inView(it) || !/\.(hei[cf]|jpe?g)$/i.test(it.name)) continue;
    const v = movs.get(stem(it));
    if (!v || v.liveOf !== undefined || Math.abs(new Date(v.date) - new Date(it.date)) > 864e5) continue;
    it.live = v.i; v.liveOf = it.i;
    st.sel.delete(v.i);           // a file that is not shown must not stay selected
  }
}
const withLive = (ids) => [...new Set(ids.flatMap(i => st.items[i] && st.items[i].live !== undefined ? [i, st.items[i].live] : [i]))];
const fullSize = (it) => it.size + (it.live !== undefined ? st.items[it.live].size : 0);
const isCopied = (it) => it.copied && (it.live === undefined || st.items[it.live].copied);

// ------------------------------------------------------------------ devices & polling
async function pollDevices() {
  try {
    const d = await api("/api/devices");
    const sel = $("#devSel");
    const opts = (d.connected || d.local ? "" : '<option value="">Нет устройств</option>') +
      d.devices.map(x => `<option value="${encodeURIComponent(x.pnp)}">${esc(x.name)}</option>`).join("") +
      d.folders.map(x => `<option value="${FOLDER + encodeURIComponent(x.path)}" title="${esc(x.path)}">📂 ${esc(x.name)}</option>`).join("");
    if (sel.dataset.opts !== opts) { sel.innerHTML = opts; sel.dataset.opts = opts; }
    if (document.activeElement !== sel || sel.dataset.cur !== String(d.connected || d.local)) {
      sel.value = d.connected ? encodeURIComponent(d.connected) : d.local ? FOLDER + encodeURIComponent(d.local) : "";
      sel.dataset.cur = String(d.connected || d.local);
    }
    const present = d.devices.some(x => x.pnp === d.connected);
    // Connecting a newly plugged or replugged phone is done by the server itself (device watcher).
    if (d.connected && !present) { $("#scanInfo").textContent = "Телефон отключён — подключите снова"; st.gone = true; }
    if (d.connected && present && st.gone) { st.gone = false; toast("Телефон снова подключён"); }
  } catch (e) { console.warn(e); }
}
$("#devSel").onchange = async (e) => {
  const v = e.target.value; if (!v) return;
  if (v.startsWith(FOLDER)) await openFolder(decodeURIComponent(v.slice(FOLDER.length)));
  else await api("/api/connect", { pnp: decodeURIComponent(v) }).catch(err => toast(err.message, true));
  e.target.dataset.cur = ""; pollDevices();
};
// Show a folder of this PC as the gallery; without a path the server asks with the Windows folder dialog.
async function openFolder(path) {
  try {
    const r = await api("/api/folder", path ? { path } : {});
    if (r.ok) { pollDevices(); pollState(); }
    return r.ok;
  } catch (e) { toast(e.message, true, 6000); }
}
$("#folderBtn").onclick = $("#emptyFolder").onclick = () => openFolder();
$("#rescan").onclick = () => api("/api/rescan", {}).catch(e => toast(e.message, true));

let stateTimer = null, stateBusy = false;
async function pollState() {
  if (stateBusy) return;
  stateBusy = true; clearTimeout(stateTimer);
  try { await loadState(); } finally {
    stateBusy = false; stateTimer = setTimeout(pollState, st.scan.state === "scanning" ? 1200 : 4000);
  }
}
async function loadState() {
  try {
    const since = st.items.length;
    const d = await api("/api/state?since=" + since);
    if (d.gen !== st.gen) {           // device changed / rescan
      mqEnd();
      st.gen = d.gen; st.items = []; st.sel.clear(); tiles.clear(); $("#gallery").innerHTML = "";
      if (lbI != null) closeLb();     // its index belongs to the old list
      st.dirty = true;
      if (since) return loadState();
    }
    if (st.local !== d.local) { st.local = d.local; document.body.classList.toggle("local", !!d.local); st.dirty = true; }
    if (d.since === st.items.length && d.items.length) { st.items.push(...d.items); st.dirty = true; }
    st.scan = d.scan; st.settings = d.settings;
    const live = st.items.filter(inGallery), n = live.length;
    const s = d.scan;
    $("#scanInfo").textContent = s.state === "scanning"
      ? `Сканирую… ${n} файлов · ${s.current || ""}`
      : s.state === "error" ? "Ошибка: " + s.error
      : n ? `${n} файлов · ${fmtSize(live.reduce((a, b) => a + b.size, 0))}` : "";
    $("#scanInfo").title = s.current || $("#scanInfo").textContent;
    updateDest(); updateTrash();
    if (st.dirty) scheduleRender();
  } catch (e) { console.warn(e); }
}

// ------------------------------------------------------------------ filtering + rendering
function computeOrder() {
  pairLive();
  const srcs = new Map();
  for (const it of st.items) if (inView(it) && it.liveOf === undefined) srcs.set(it.source, (srcs.get(it.source) || 0) + 1);
  const ss = $("#srcSel"), cur = ss.value;
  const html = '<option value="">Все источники</option>' +
    [...srcs.entries()].sort((a, b) => b[1] - a[1]).map(([k, v]) => `<option value="${k}">${k} (${v})</option>`).join("");
  if (ss.dataset.h !== html) { ss.innerHTML = html; ss.dataset.h = html; ss.value = cur; }
  st.order = st.items.filter(it => inView(it) && it.liveOf === undefined &&
    (st.kind === "all" || it.kind === st.kind) && (!st.onlyNew || st.local || st.trash || !isCopied(it)) && (!st.src || it.source === st.src)
  ).sort((a, b) => (a.date < b.date ? 1 : a.date > b.date ? -1 : b.i - a.i)).map(it => it.i);
}

function scheduleRender() {
  if (renderTimer) return;
  renderTimer = setTimeout(() => { renderTimer = null; render(); }, st.scan.state === "scanning" ? 600 : 30);
}

function tileFor(it) {
  let t = tiles.get(it.i);
  if (!t) {
    t = document.createElement("div");
    t.className = "tile " + it.kind; t.dataset.i = it.i;
    const ph = it.kind === "video"
      ? `<div class="ph"><span class="ic">🎬</span>${fmtSize(it.size)}</div>`
      : `<div class="ph"><span class="ic">🖼️</span></div>`;
    t.innerHTML = `${ph}<img alt="" draggable="false"><div class="ck"></div>` +
      (it.kind === "video" ? `<div class="vb">▶ ${fmtSize(it.size)}</div>` : "") +
      (it.dsrc === "mtime" ? `<div class="dsrc" title="Дата взята из даты изменения файла">~</div>` : "");
    t.title = `${it.name}\n${it.path}\n${it.date.replace("T", " ")} · ${fmtSize(it.size)}`;
    tiles.set(it.i, t);
    thumbObs.observe(t);
  }
  t.classList.toggle("sel", st.sel.has(it.i));
  t.classList.toggle("live", it.live !== undefined);
  let done = t.querySelector(".done");
  if (isCopied(it) && !done) { done = document.createElement("div"); done.className = "done"; done.textContent = "✓ на ПК"; t.appendChild(done); }
  if (!isCopied(it) && done) done.remove();
  return t;
}

const EMPTY_PHONE = [$("#empty h2").textContent, $("#empty p").innerHTML];
function render() {
  st.dirty = true;
  if (mq) return;                 // not under the user's hand: mqEnd() renders
  st.dirty = false;
  computeOrder();
  const g = $("#gallery");
  $("#empty").classList.toggle("hidden", st.trash || st.items.some(inGallery) || st.scan.state === "scanning");
  $("#empty h2").textContent = st.local ? "В этой папке нет фото и видео" : EMPTY_PHONE[0];
  $("#empty p").innerHTML = st.local ? `${esc(st.local)}<br>Выберите другую папку или подключите телефон.` : EMPTY_PHONE[1];
  updateFilterEmpty();
  const scrollTop = $("#main").scrollTop;
  const frag = document.createDocumentFragment();
  let curM = null, curD = null, mEl, grid;
  for (const i of st.order) {
    const it = st.items[i];
    const m = mkey(it), d = dkey(it);
    if (m !== curM) {
      curM = m; curD = null;
      mEl = document.createElement("section"); mEl.className = "month"; mEl.dataset.m = m;
      const [y, mo] = m.split("-");
      mEl.innerHTML = `<div class="mhead"><span class="selc" data-g="m:${m}"></span>${MONTHS[+mo - 1]} ${y}<span class="cnt"></span></div>`;
      frag.appendChild(mEl);
    }
    if (d !== curD) {
      curD = d;
      const dt = new Date(d + "T12:00:00");
      const day = document.createElement("div"); day.className = "day";
      day.innerHTML = `<div class="dhead"><span class="selc" data-g="d:${d}"></span>${dt.getDate()} ${MONTHS_G[dt.getMonth()]}, ${WD[dt.getDay()]}<span class="dc"></span></div><div class="grid"></div>`;
      mEl.appendChild(day);
      grid = day.lastChild;
    }
    grid.appendChild(tileFor(st.items[i]));
  }
  g.replaceChildren(frag);
  $("#main").scrollTop = scrollTop;
  updateGroupHeads();
  updateSel();
  buildRail();
}

// Files exist but the filters hide all of them: say why instead of showing a blank screen.
function updateFilterEmpty() {
  const scanning = st.scan.state === "scanning";
  const show = !st.trash && st.items.some(inGallery) && st.order.length === 0 && !scanning;
  $("#emptyFilter").classList.toggle("hidden", !show);
  if (!show) return;
  const allCopied = st.onlyNew && !st.local && st.items.some(it => inGallery(it) && (st.kind === "all" || it.kind === st.kind) && (!st.src || it.source === st.src));
  const what = st.kind === "image" ? "фото" : st.kind === "video" ? "видео" : "фото и видео";
  $("#emptyFilter .big").textContent = allCopied ? "✅" : "🔍";
  $("#emptyFilter h2").textContent = allCopied ? "Всё уже на ПК" : "Ничего не найдено";
  $("#emptyFilter p").textContent = allCopied
    ? `Все ${what}${st.src ? " из «" + st.src + "»" : ""} с телефона уже перенесены. Новые появятся здесь, когда вы снимете что-то ещё.`
    : "Под выбранные фильтры нет файлов. Выберите «Все» или другой источник.";
}

function groupItems(g) {
  const [type, key] = [g.slice(0, 1), g.slice(2)];
  return st.order.filter(i => (type === "m" ? mkey(st.items[i]) : dkey(st.items[i])) === key);
}
function updateGroupHeads() {
  const counts = new Map(), sels = new Map(), sizes = new Map();
  for (const i of st.order) {
    const it = st.items[i];
    for (const k of ["m:" + mkey(it), "d:" + dkey(it)]) {
      counts.set(k, (counts.get(k) || 0) + 1);
      sizes.set(k, (sizes.get(k) || 0) + fullSize(it));
      if (st.sel.has(i)) sels.set(k, (sels.get(k) || 0) + 1);
    }
  }
  document.querySelectorAll(".selc").forEach(el => {
    const k = el.dataset.g, c = counts.get(k) || 0, s = sels.get(k) || 0;
    el.classList.toggle("on", c > 0 && s === c);
    el.classList.toggle("part", s > 0 && s < c);
    const cnt = el.parentElement.querySelector(".cnt, .dc");
    if (cnt) cnt.textContent = ` · ${c} · ${fmtSize(sizes.get(k))}`;
  });
}

// ------------------------------------------------------------------ thumbnails (lazy, limited concurrency)
const thumbQ = new Set(); let thumbActive = 0;
const thumbObs = new IntersectionObserver(entries => {
  for (const e of entries) {
    const t = e.target;
    if (e.isIntersecting) { if (!t.dataset.th) { thumbQ.add(t); pumpThumbs(); } }
    else thumbQ.delete(t);
  }
}, { root: $("#main"), rootMargin: "800px 0px" });
function pumpThumbs() {
  while (thumbActive < 4 && thumbQ.size) {
    const t = thumbQ.values().next().value; thumbQ.delete(t);
    if (t.dataset.th) continue;
    t.dataset.th = "loading"; thumbActive++;
    const img = t.querySelector("img");
    const done = (ok) => {
      thumbActive--; t.dataset.th = ok ? "ok" : "none";
      if (ok) { img.classList.add("ld"); t.querySelector(".ph").style.display = "none"; }
      pumpThumbs();
    };
    img.onload = () => done(true); img.onerror = () => done(false);
    img.src = "/api/thumb?i=" + t.dataset.i + "&g=" + st.gen + (t.dataset.retry || "");
  }
}
function retryVideoThumbs() {
  for (const [i, t] of tiles) {
    if (t.dataset.th === "none" && st.items[i] && st.items[i].copied) {
      delete t.dataset.th; t.dataset.retry = "&r=" + Date.now(); thumbObs.unobserve(t); thumbObs.observe(t);
    }
  }
}

// ------------------------------------------------------------------ selection
function updateSel() {
  let n = 0, size = 0, newN = 0;
  for (const i of st.sel) { const it = st.items[i]; if (!it) continue; n++; size += fullSize(it); if (!isCopied(it)) newN++; }
  $("#selInfo").textContent = n ? `Выбрано: ${n} · ${fmtSize(size)}` + (!st.local && n !== newN ? ` (новых ${newN})` : "") : "Ничего не выбрано";
  $("#goBtn").disabled = !n;
  $("#goBtn").textContent = n ? `Перенести ${n}` : "Перенести";
  $("#selClear").classList.toggle("hidden", !n);
  $("#delBtn").classList.toggle("hidden", !n);
  $("#restoreBtn").classList.toggle("hidden", !n || !st.trash);
  document.body.classList.toggle("selecting", n > 0);
}
function setSel(ids, on) {
  for (const i of ids) { on ? st.sel.add(i) : st.sel.delete(i); const t = tiles.get(i); if (t) t.classList.toggle("sel", on); }
  updateGroupHeads(); updateSel();
}
$("#gallery").addEventListener("click", (e) => {
  const sc = e.target.closest(".selc");
  if (sc) {
    const ids = groupItems(sc.dataset.g);
    setSel(ids, !ids.every(i => st.sel.has(i)));
    return;
  }
  const t = e.target.closest(".tile"); if (!t) return;
  const i = +t.dataset.i;
  const onCheck = e.target.closest(".ck");
  if (e.shiftKey && st.last != null) {
    const a = st.order.indexOf(st.last), b = st.order.indexOf(i);
    if (a >= 0 && b >= 0) { setSel(st.order.slice(Math.min(a, b), Math.max(a, b) + 1), true); st.last = i; return; }
  }
  if (onCheck || e.ctrlKey || st.sel.size) { setSel([i], !st.sel.has(i)); st.last = i; return; }
  openLb(i);
});
// drag-select: press on a checkbox and sweep across tiles
let dragSel = null;
$("#gallery").addEventListener("mousedown", (e) => {
  const ck = e.target.closest(".ck"); if (!ck || e.button) return;
  const i = +ck.parentElement.dataset.i; dragSel = { on: !st.sel.has(i), start: i, moved: false };
});
$("#gallery").addEventListener("mouseover", (e) => {
  if (!dragSel) return;
  const t = e.target.closest(".tile"); if (!t) return;
  const a = st.order.indexOf(dragSel.start), b = st.order.indexOf(+t.dataset.i);
  if (a !== b) { dragSel.moved = true; setSel(st.order.slice(Math.min(a, b), Math.max(a, b) + 1), dragSel.on); }
});
window.addEventListener("mouseup", () => { if (dragSel && dragSel.moved) { st.last = null; setTimeout(() => (dragSel = null)); } else dragSel = null; });
$("#gallery").addEventListener("click", (e) => { if (dragSel && dragSel.moved) e.stopImmediatePropagation(); }, true);

// ------------------------------------------------------------------ rubber-band selection, as in a Windows folder
// Press anywhere in the gallery and drag. Plain: selects what the frame touches; Shift: adds to the selection; Ctrl: inverts.
const GAP = 4;                    // .grid gap in style.css
let mqStart = null, mq = null, mqClick = false;
$("#main").addEventListener("mousedown", (e) => {
  if (e.button || !st.order.length || e.target.closest(".ck, .selc, button")) return;
  mqStart = { x: e.clientX, y: e.clientY };
});
window.addEventListener("mousemove", (e) => {
  if (!mqStart && !mq) return;
  if (!(e.buttons & 1)) return mqEnd();   // released outside the window
  if (!mq) {
    if (Math.hypot(e.clientX - mqStart.x, e.clientY - mqStart.y) < 6) return;
    if (!mqBegin(e)) return;
  }
  mq.cx = e.clientX; mq.cy = e.clientY;
});
window.addEventListener("mouseup", () => {
  if (mq || mqClick) { mqClick = true; setTimeout(() => (mqClick = false)); }   // this click ends the frame, it is not for the tile
  mqEnd();
});
window.addEventListener("click", (e) => { if (mqClick) { mqClick = false; e.stopImmediatePropagation(); } }, true);

function mqBegin(e) {
  const days = [...document.querySelectorAll("#gallery .day")].map(el => ({ el, ids: null }));
  if (!days.length) { mqStart = null; return false; }
  // The start point is tied to its day, because days get their real height only when they are scrolled into view.
  const a = (days.find(d => d.el.getBoundingClientRect().bottom >= mqStart.y) || days[days.length - 1]).el;
  const r = a.getBoundingClientRect(), box = document.createElement("div");
  box.id = "marquee"; document.body.appendChild(box);
  mq = { days, a, ax: mqStart.x - r.left, ay: mqStart.y - r.top, box, before: new Set(st.sel), hits: new Set(),
         mode: e.ctrlKey ? "xor" : e.shiftKey ? "add" : "new", cx: e.clientX, cy: e.clientY, raf: 0 };
  mqStart = null;
  if (mq.mode === "new") for (const i of mq.before) mqSet(i, false);
  document.body.classList.add("marquee");
  mq.raf = requestAnimationFrame(mqFrame);
  return true;
}
function mqSet(i, on) {
  if (on) st.sel.add(i); else st.sel.delete(i);
  const t = tiles.get(i); if (t) t.classList.toggle("sel", on);
}
function mqFrame() {
  if (!mq) return;
  mqUpdate(); mq.raf = requestAnimationFrame(mqFrame);
}
function mqUpdate() {
  const main = $("#main"), view = main.getBoundingClientRect();
  const over = mq.cy < view.top + 30 ? mq.cy - view.top - 30 : mq.cy > view.bottom - 30 ? mq.cy - view.bottom + 30 : 0;
  if (over) main.scrollTop += Math.max(-60, Math.min(60, over));   // scroll at the edges, faster further out
  const r = mq.a.getBoundingClientRect(), sx = r.left + mq.ax, sy = r.top + mq.ay;
  const L = Math.min(sx, mq.cx), R = Math.max(sx, mq.cx), T = Math.min(sy, mq.cy), B = Math.max(sy, mq.cy);
  const cl = (v, a, b) => Math.max(a, Math.min(b, v));
  const x = cl(L, view.left, view.right), y = cl(T, view.top, view.bottom);
  Object.assign(mq.box.style, { left: x + "px", top: y + "px",
    width: cl(R, view.left, view.right) - x + "px", height: cl(B, view.top, view.bottom) - y + "px" });
  const hits = mqHits(L, R, T, B);
  let changed = hits.size !== mq.hits.size;
  for (const i of hits) if (!mq.hits.has(i)) { changed = true; mqSet(i, mq.mode !== "xor" || !mq.before.has(i)); }
  for (const i of mq.hits) if (!hits.has(i)) { changed = true; mqSet(i, mq.mode !== "new" && mq.before.has(i)); }
  mq.hits = hits;
  if (changed) updateSel();
}
// Tiles touched by the frame. Their places are computed from the grid: asking the browser would lay out every hidden day.
function mqHits(L, R, T, B) {
  const hits = new Set(), size = +$("#zoom").value;
  for (const d of mq.days) {
    const r = d.el.getBoundingClientRect();
    if (r.bottom < T || r.top > B) continue;
    if (!d.ids) d.ids = [...d.el.lastChild.children].map(t => +t.dataset.i);
    const cols = Math.max(1, Math.floor((r.width + GAP) / (size + GAP))), cell = (r.width - GAP * (cols - 1)) / cols, step = cell + GAP;
    const top = r.bottom - Math.ceil(d.ids.length / cols) * step + GAP;
    const whole = T <= r.top && B >= r.bottom;
    d.ids.forEach((i, n) => {
      const x = r.left + (n % cols) * step, y = top + Math.floor(n / cols) * step;
      if (x <= R && x + cell >= L && (whole || (y <= B && y + cell >= T))) hits.add(i);
    });
  }
  return hits;
}
function mqEnd() {
  mqStart = null;
  if (!mq) return;
  mqUpdate();                     // the last move may not have been drawn yet
  cancelAnimationFrame(mq.raf); mq.box.remove();
  if (mq.hits.size) st.last = [...mq.hits].pop();
  mq = null; document.body.classList.remove("marquee");
  updateGroupHeads(); updateSel();
  if (st.dirty) render();
}
function mqCancel() {
  const before = mq.before;
  mqEnd(); mqClick = true;
  for (const i of [...st.sel]) if (!before.has(i)) mqSet(i, false);
  for (const i of before) mqSet(i, true);
  updateGroupHeads(); updateSel();
}

$("#selClear").onclick = () => setSel([...st.sel], false);
$("#selNew").onclick = () => setSel(st.order.filter(i => !isCopied(st.items[i])), true);

// ------------------------------------------------------------------ filters
$("#kindSeg").onclick = (e) => {
  const b = e.target.closest("button"); if (!b) return;
  st.kind = b.dataset.k; document.querySelectorAll("#kindSeg button").forEach(x => x.classList.toggle("on", x === b)); render();
};
$("#onlyNew").onchange = (e) => { st.onlyNew = e.target.checked; render(); };
$("#srcSel").onchange = (e) => { st.src = e.target.value; render(); };
$("#zoom").oninput = (e) => { document.documentElement.style.setProperty("--tile", e.target.value + "px"); localStorage.zoom = e.target.value; buildRail(); };
if (localStorage.zoom) { $("#zoom").value = localStorage.zoom; document.documentElement.style.setProperty("--tile", localStorage.zoom + "px"); }

// ------------------------------------------------------------------ timeline rail
function buildRail() {
  const rail = $("#rail"), main = $("#main");
  const H = rail.clientHeight, total = main.scrollHeight - main.clientHeight;
  const months = [...document.querySelectorAll("section.month")];
  let html = "", lastY = null, lastPos = -100;
  st.railMarks = months.map(m => ({ m: m.dataset.m, top: m.offsetTop }));
  for (const mk of st.railMarks) {
    const pos = total > 0 ? Math.min(mk.top / (total + main.clientHeight) * H, H - 8) + 6 : 6;
    const y = mk.m.slice(0, 4);
    if (y !== lastY && pos - lastPos > 14) { html += `<div class="y" style="top:${pos}px">${y}</div>`; lastPos = pos; lastY = y; }
    else html += `<div class="m" style="top:${pos}px"></div>`;
  }
  rail.innerHTML = html + '<div class="pos" id="railPos"></div>';
  railPos();
}
function railPos() {
  const main = $("#main"), p = $("#railPos"); if (!p) return;
  p.style.top = (main.scrollTop / Math.max(1, main.scrollHeight) * $("#rail").clientHeight) + "px";
}
function monthAt(frac) {
  const main = $("#main"); const y = frac * main.scrollHeight;
  let best = st.railMarks && st.railMarks[0];
  for (const mk of st.railMarks || []) { if (mk.top <= y) best = mk; else break; }
  return best;
}
let railDrag = false;
function railMove(e, jump) {
  const r = $("#rail").getBoundingClientRect(); const frac = Math.max(0, Math.min(1, (e.clientY - r.top) / r.height));
  const mk = monthAt(frac); const tip = $("#railTip");
  if (mk) { const [y, m] = mk.m.split("-"); tip.textContent = MONTHS[+m - 1] + " " + y; tip.style.top = e.clientY + "px"; tip.style.display = "block"; }
  if (jump && mk) $("#main").scrollTop = mk.top;
}
$("#rail").addEventListener("mousedown", (e) => { railDrag = true; railMove(e, true); e.preventDefault(); });
$("#rail").addEventListener("mousemove", (e) => railMove(e, railDrag));
window.addEventListener("mousemove", (e) => { if (railDrag) railMove(e, true); });
window.addEventListener("mouseup", () => { railDrag = false; });
$("#rail").addEventListener("mouseleave", () => { if (!railDrag) $("#railTip").style.display = "none"; });
window.addEventListener("mouseup", () => { if (!$("#rail").matches(":hover")) $("#railTip").style.display = "none"; });
$("#main").addEventListener("scroll", railPos, { passive: true });
window.addEventListener("resize", () => buildRail());

// ------------------------------------------------------------------ lightbox
initViewer();                     // viewer.js

document.addEventListener("keydown", (e) => {
  if (!$("#modal").classList.contains("hidden")) { if (e.key === "Escape") closeModal(); return; }
  if (lbI != null) return lbKey(e);
  if (mq) { if (e.key === "Escape") mqCancel(); return; }
  if (e.key === "Delete" && st.sel.size && e.target.tagName !== "INPUT") return deleteModal([...st.sel]);
  if (e.key === "Escape") setSel([...st.sel], false);
  if (e.key === "a" && e.ctrlKey && e.target.tagName !== "INPUT") { e.preventDefault(); setSel(st.order, true); }
});

// ------------------------------------------------------------------ modal helpers
function openModal(html) { $("#mbox").innerHTML = html; $("#modal").classList.remove("hidden"); }
function closeModal() { $("#modal").classList.add("hidden"); $("#mbox").innerHTML = ""; clearTimeout(wifiTimer); }
$("#modal").addEventListener("mousedown", (e) => { if (e.target.id === "modal") closeModal(); });

// ------------------------------------------------------------------ destination
const LAYOUTS = {
  month: ["По годам и месяцам", "2026\\2026-11\\IMG_….jpg"],
  day: ["По дням", "2026\\2026-11-25\\IMG_….jpg"],
  year: ["По годам", "2026\\IMG_….jpg"],
  phone: ["Как на телефоне", "DCIM\\Camera\\IMG_….jpg"],
  flat: ["Всё в одну папку", "IMG_….jpg"],
};
function updateDest() {
  const d = st.settings.dest;
  $("#destTxt").textContent = d ? d + "  ·  " + LAYOUTS[st.settings.layout || "month"][0].toLowerCase() : "Выбрать папку…";
}
async function destModal(thenTransfer = false) {
  const { drives } = await api("/api/drives");
  const cur = st.settings.dest || "";
  openModal(`<h3>Куда сохранять</h3>
    <div class="muted">Нажмите на диск — файлы попадут в папку «Фото с телефона» на нём. Или выберите любую папку.</div>
    <div class="drives">${drives.map(d => `<div class="drive" data-root="${d.root}">
      <span style="font-size:22px">${d.removable ? "💽" : "🖴"}</span>
      <div style="min-width:150px"><b>${d.label || "Диск"} (${d.root.slice(0, 2)})</b><div class="muted">${fmtSize(d.free)} свободно из ${fmtSize(d.total)}</div></div>
      <div class="bar"><div style="width:${100 - d.free / d.total * 100}%"></div></div></div>`).join("")}</div>
    <div style="display:flex;gap:8px;align-items:center"><input id="destIn" style="flex:1;background:var(--panel2);border:1px solid var(--line);border-radius:8px;padding:7px 10px" value="${cur.replace(/"/g, "&quot;")}" placeholder="E:\\Фото с телефона">
    <button id="destPick">Обзор…</button></div>
    <h3 style="margin-top:18px">Как раскладывать</h3>
    <div class="layouts">${Object.entries(LAYOUTS).map(([k, [t, ex]]) => `<label><input type="radio" name="lay" value="${k}" ${k === (st.settings.layout || "month") ? "checked" : ""}> ${t} <code>${ex}</code></label>`).join("")}</div>
    <div class="muted" style="margin-top:8px;font-size:12px">Уже перенесённые файлы (то же имя и размер) пропускаются, повторно ничего не копируется. Дата файла на ПК ставится по дате съёмки.</div>
    <label class="chk" style="margin-top:12px"><input type="checkbox" id="updChk" ${st.settings.check_updates === false ? "" : "checked"}> Проверять обновления программы</label>
    <div class="row"><button class="ghost" id="destCancel">Отмена</button><button class="primary" id="destOk">${thenTransfer ? "Сохранить и перенести" : "Сохранить"}</button></div>`);
  document.querySelectorAll(".drive").forEach(el => el.onclick = () => { $("#destIn").value = el.dataset.root + "Фото с телефона"; });
  $("#destPick").onclick = async () => { const r = await api("/api/pickfolder", {}); if (r.dest) $("#destIn").value = r.dest; };
  $("#updChk").onchange = async (e) => { st.settings = await api("/api/settings", { check_updates: e.target.checked }); };
  $("#destCancel").onclick = closeModal;
  $("#destOk").onclick = async () => {
    const dest = $("#destIn").value.trim();
    if (!dest) return toast("Укажите папку", true);
    const layout = document.querySelector('input[name="lay"]:checked').value;
    st.settings = await api("/api/settings", { dest, layout });
    updateDest(); closeModal(); refreshCopied();
    if (thenTransfer) startTransfer();
  };
}
$("#destBtn").onclick = () => destModal(false);

// ------------------------------------------------------------------ transfer
$("#goBtn").onclick = () => (st.settings.dest ? startTransfer() : destModal(true));
async function startTransfer() {
  const ids = withLive([...st.sel]).sort((a, b) => (st.items[a].date < st.items[b].date ? -1 : 1));
  try { await api("/api/transfer", { ids }); } catch (e) { return toast(e.message, true, 6000); }
  $("#xfer").classList.remove("hidden"); pollTransfer();
}
let xTimer = null;
async function pollTransfer() {
  clearTimeout(xTimer);
  const t = await api("/api/transfer").catch(() => null); if (!t || t.state === "idle") return;
  $("#xfer").classList.remove("hidden");
  const run = t.state === "running";
  $("#xTitle").textContent = run ? "Переношу на диск…" : t.state === "done" ? "Готово ✓" : "Остановлено";
  $("#xBar").style.width = (t.total_bytes ? t.done_bytes / t.total_bytes * 100 : 100) + "%";
  $("#xCurBar").style.width = (t.cur_total ? t.cur_done / t.cur_total * 100 : 0) + "%";
  const left = t.total_bytes - t.done_bytes - (t.cur_done || 0);
  const el = ((t.finished || Date.now() / 1000) - t.started);
  $("#xStats").textContent = `${t.done_files} из ${t.total_files} файлов · ${fmtSize(t.done_bytes + (run ? t.cur_done : 0))} из ${fmtSize(t.total_bytes)}` +
    (run ? ` · ${fmtSize(t.speed)}/с · осталось ${fmtTime(left / t.speed)}` : ` · скопировано ${t.copied}, пропущено ${t.skipped} (уже были) · ${fmtTime(el)}`);
  $("#xCur").textContent = run ? `${t.current} (${fmtSize(t.cur_done)} / ${fmtSize(t.cur_total)})` : t.dest;
  $("#xErr").innerHTML = t.errors.length ? `<b>Ошибки (${t.errors.length}):</b><br>` + t.errors.map(e => `${esc(e.name)}: ${esc(e.error)}`).join("<br>") : "";
  $("#xCancel").classList.toggle("hidden", !run);
  $("#xOpen").classList.toggle("hidden", run);
  if (run) xTimer = setTimeout(pollTransfer, 600);
  else if (!t.seen) {
    t.seen = true; await refreshCopied();
    const done = [...st.sel].filter(i => st.items[i] && st.items[i].copied); setSel(done, false);
    if (t.state === "done") toast(`Перенесено ${t.copied}, пропущено ${t.skipped}` + (t.errors.length ? `, ошибок ${t.errors.length}` : ""), !!t.errors.length, 6000);
  }
}
$("#xCancel").onclick = () => api("/api/transfer/cancel", {});
$("#xClose").onclick = () => $("#xfer").classList.add("hidden");
$("#xOpen").onclick = () => api("/api/open", {});
async function refreshCopied() {
  const { copied } = await api("/api/copied").catch(() => ({ copied: [] }));
  const set = new Set(copied);
  for (const it of st.items) it.copied = set.has(it.i);
  render(); retryVideoThumbs();
}

// ------------------------------------------------------------------ Wi-Fi
let wifiTimer = null;
$("#wifiBtn").onclick = async () => {
  let w;
  try { w = await api("/api/wifi/start", {}); } catch (e) { return toast(e.message, true); }
  const dest = st.settings.dest;
  openModal(`<h3>📶 Телефон по Wi-Fi</h3>
    <div class="muted">Телефон и компьютер должны быть в одной сети Wi-Fi.</div>
    <h4>Вся галерея телефона, без кабеля</h4>
    <div id="phoneList"></div>
    <details class="muted" id="byHost"><summary>Телефон не находится</summary>
      <form class="phone"><input name="host" placeholder="Адрес из приложения, например 192.168.1.20" style="flex:1"><input name="code" class="code" inputmode="numeric" placeholder="Код" autocomplete="off"><button>Подключить</button></form>
    </details>
    <h4>Нет приложения на телефоне или нужно отправить только часть фото</h4>
    <div class="qr">${w.qr}<div>Наведите камеру телефона на QR-код или откройте в его браузере:<div class="url" style="margin:6px 0">${esc(w.url)}</div>
      Там можно скачать приложение или выбрать фото и отправить их сюда.
      <div class="muted" style="font-size:12px;margin-top:8px">${dest ? `Отправленное сохраняется в <b>${esc(dest)}</b> по датам.` : "Чтобы принимать фото, сначала выберите внизу окна, куда сохранять."} Если Windows спросит про доступ к сети для PhoneGallery, разрешите для частных сетей.</div>
    </div></div>
    <div id="wifiRecv" class="recv muted"></div>
    <div class="row"><button class="ghost" id="wifiStop">Выключить приём</button>${dest ? '<button class="ghost" id="wifiView">📂 Смотреть принятое</button>' : ""}<button class="primary" id="wifiClose">Свернуть</button></div>`);
  $("#wifiStop").onclick = async () => { await api("/api/wifi/stop", {}); closeModal(); toast("Приём по Wi-Fi выключен"); };
  $("#wifiClose").onclick = closeModal;
  if (dest) $("#wifiView").onclick = async () => { if (await openFolder(dest)) closeModal(); };
  $("#byHost form").onsubmit = (e) => { e.preventDefault(); const f = e.target; pairPhone(f, { host: f.host.value, code: f.code.value }); };
  const tick = async () => {
    const [s, p] = await Promise.all([api("/api/wifi").catch(() => null), api("/api/phones").catch(() => null)]);
    if (!$("#wifiRecv")) return;
    if (p) showPhones(p.phones);
    if (s && !s.on) { closeModal(); return toast("Приём по Wi-Fi выключился сам: им давно не пользовались", false, 6000); }
    if (s) {
      const act = s.active.map(a => `⏳ ${esc(a.name)} — ${Math.floor(a.done / Math.max(1, a.size) * 100)}% из ${fmtSize(a.size)}`);
      const rec = s.received.slice().reverse().map(r => `✓ ${r.kind === "video" ? "🎬 " : ""}${esc(r.name)} · ${fmtSize(r.size)}`);
      $("#wifiRecv").innerHTML = [...act, ...rec].join("<br>");
    }
    wifiTimer = setTimeout(tick, 1000);
  };
  tick();
};
// Phones with the app that answer on this network. Redrawn only on a change: the user may be typing a code.
function showPhones(phones) {
  const box = $("#phoneList");
  const html = phones.map(p => `<form class="phone" data-id="${esc(p.id)}" data-pnp="${esc(p.pnp)}"><b>📱 ${esc(p.name)}</b>` +
    (p.paired ? "" : '<input name="code" class="code" inputmode="numeric" placeholder="Код с телефона" autocomplete="off">') +
    `<button class="primary">${p.paired ? "Открыть" : "Подключить"}</button></form>`).join("") ||
    '<div class="muted">Ищу телефон… Откройте на нём приложение PhoneGallery и нажмите «Включить».</div>';
  if (box.dataset.h === html) return;
  box.innerHTML = html; box.dataset.h = html;
  box.querySelectorAll("form").forEach(f => f.onsubmit = (e) => {
    e.preventDefault();
    if (f.code) pairPhone(f, { id: f.dataset.id, code: f.code.value });
    else usePhone(f, () => api("/api/connect", { pnp: f.dataset.pnp }));
  });
}
const pairPhone = (f, body) => usePhone(f, () => api("/api/phones/pair", body));
async function usePhone(form, call) {
  const btn = form.querySelector("button"); btn.disabled = true;
  try {
    const r = await call();
    const s = await api("/api/wifi").catch(() => null);
    if (s && !s.active.length) await api("/api/wifi/stop", {}).catch(() => {});   // sending from the browser is not needed now
    closeModal(); pollDevices(); pollState();
    toast(r.later ? "Телефон подключён. Он откроется из списка сверху, когда закончится перенос." : "Телефон подключён по Wi-Fi");
  } catch (e) { toast(e.message, true, 6000); btn.disabled = false; }
}

// ------------------------------------------------------------------ boot
// after every script is loaded: polling uses functions from the other files too
window.addEventListener("DOMContentLoaded", () => {
  pollDevices(); setInterval(pollDevices, 4000);
  pollState();
  pollTransfer();
  pollDelete(true);
});
