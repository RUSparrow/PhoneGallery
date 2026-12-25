"use strict";
const $ = (s, r = document) => r.querySelector(s);
const MONTHS = ["Январь","Февраль","Март","Апрель","Май","Июнь","Июль","Август","Сентябрь","Октябрь","Ноябрь","Декабрь"];
const MONTHS_G = ["января","февраля","марта","апреля","мая","июня","июля","августа","сентября","октября","ноября","декабря"];
const WD = ["вс","пн","вт","ср","чт","пт","сб"];

const st = {
  items: [], gen: -1, order: [], sel: new Set(), last: null,
  kind: "all", onlyNew: false, src: "", local: null, scan: {}, settings: {}, dirty: true,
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
      st.gen = d.gen; st.items = []; st.sel.clear(); tiles.clear(); $("#gallery").innerHTML = "";
      if (lbI != null) closeLb();     // its index belongs to the old list
      st.dirty = true;
      if (since) return loadState();
    }
    if (st.local !== d.local) { st.local = d.local; document.body.classList.toggle("local", !!d.local); st.dirty = true; }
    if (d.since === st.items.length && d.items.length) { st.items.push(...d.items); st.dirty = true; }
    st.scan = d.scan; st.settings = d.settings;
    const n = st.items.length;
    const s = d.scan;
    $("#scanInfo").textContent = s.state === "scanning"
      ? `Сканирую… ${n} файлов · ${s.current || ""}`
      : s.state === "error" ? "Ошибка: " + s.error
      : n ? `${n} файлов · ${fmtSize(st.items.reduce((a, b) => a + b.size, 0))}` : "";
    $("#scanInfo").title = s.current || $("#scanInfo").textContent;
    updateDest();
    if (st.dirty) scheduleRender();
  } catch (e) { console.warn(e); }
}

// ------------------------------------------------------------------ filtering + rendering
function computeOrder() {
  const srcs = new Map();
  for (const it of st.items) srcs.set(it.source, (srcs.get(it.source) || 0) + 1);
  const ss = $("#srcSel"), cur = ss.value;
  const html = '<option value="">Все источники</option>' +
    [...srcs.entries()].sort((a, b) => b[1] - a[1]).map(([k, v]) => `<option value="${k}">${k} (${v})</option>`).join("");
  if (ss.dataset.h !== html) { ss.innerHTML = html; ss.dataset.h = html; ss.value = cur; }
  st.order = st.items.filter(it =>
    (st.kind === "all" || it.kind === st.kind) && (!st.onlyNew || st.local || !it.copied) && (!st.src || it.source === st.src)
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
  let done = t.querySelector(".done");
  if (it.copied && !done) { done = document.createElement("div"); done.className = "done"; done.textContent = "✓ на ПК"; t.appendChild(done); }
  if (!it.copied && done) done.remove();
  return t;
}

const EMPTY_PHONE = [$("#empty h2").textContent, $("#empty p").innerHTML];
function render() {
  st.dirty = false;
  computeOrder();
  const g = $("#gallery");
  $("#empty").classList.toggle("hidden", st.items.length > 0 || st.scan.state === "scanning");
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
  const show = st.items.length > 0 && st.order.length === 0 && !scanning;
  $("#emptyFilter").classList.toggle("hidden", !show);
  if (!show) return;
  const allCopied = st.onlyNew && !st.local && st.items.some(it => (st.kind === "all" || it.kind === st.kind) && (!st.src || it.source === st.src));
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
      sizes.set(k, (sizes.get(k) || 0) + it.size);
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
  for (const i of st.sel) { const it = st.items[i]; if (!it) continue; n++; size += it.size; if (!it.copied) newN++; }
  $("#selInfo").textContent = n ? `Выбрано: ${n} · ${fmtSize(size)}` + (n !== newN ? ` (новых ${newN})` : "") : "Ничего не выбрано";
  $("#goBtn").disabled = !n;
  $("#goBtn").textContent = n ? `Перенести ${n}` : "Перенести";
  $("#selClear").classList.toggle("hidden", !n);
  document.body.classList.toggle("selecting", n > 0);
}
function setSel(ids, on) {
  if (st.local) return;             // a folder on this PC is only viewed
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
  if (st.local) return openLb(i);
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

$("#selClear").onclick = () => setSel([...st.sel], false);
$("#selNew").onclick = () => setSel(st.order.filter(i => !st.items[i].copied), true);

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
let lbI = null, lbPoll = null;
function openLb(i) {
  lbI = i; $("#lb").classList.remove("hidden"); showLb();
}
function closeLb() {
  $("#lb").classList.add("hidden"); $("#lbStage").innerHTML = ""; lbI = null; clearTimeout(lbPoll);
}
async function showLb() {
  clearTimeout(lbPoll);
  const it = st.items[lbI], stage = $("#lbStage");
  const d = new Date(it.date);
  $("#lbInfo").innerHTML = `<b>${it.name}</b><span>${d.getDate()} ${MONTHS_G[d.getMonth()]} ${d.getFullYear()}, ${it.date.slice(11, 16)}${it.dsrc === "mtime" ? " (дата файла)" : ""}</span>
    <span>${fmtSize(it.size)}</span><span>${it.path}</span>${it.copied ? (st.local ? "" : '<span style="color:var(--ok)">✓ уже на ПК</span> ') + '<button class="ghost" id="lbShow">Показать в папке</button>' : ""}
    <span style="margin-left:auto"></span>${st.local ? "" : `<button class="ghost" id="lbSel">${st.sel.has(lbI) ? "✓ Выбрано" : "Выбрать"}</button>`}`;
  if ($("#lbSel")) $("#lbSel").onclick = () => { setSel([lbI], !st.sel.has(lbI)); showLb(); };
  if ($("#lbShow")) $("#lbShow").onclick = () => api("/api/open", { i: lbI });
  if (it.kind === "image") {
    stage.innerHTML = `<div class="loading">Загрузка…</div>`;
    const img = new Image(); const want = lbI;
    img.onload = () => { if (lbI === want) stage.replaceChildren(img); };
    img.onerror = () => { if (lbI === want) stage.innerHTML = `<div class="loading">Этот формат браузер не показывает (${it.name.split(".").pop()}).<br>${st.local ? "Нажмите «Показать в папке», чтобы открыть его в другой программе." : "Файл всё равно перенесётся."}</div>`; };
    img.src = "/api/view?i=" + it.i;
  } else {
    const want = lbI;
    const step = async () => {
      if (lbI !== want) return;
      const p = await api("/api/video_prep?i=" + it.i).catch(() => ({}));
      if (p.state === "ready") {
        stage.innerHTML = `<video controls autoplay src="/api/view?i=${it.i}"></video>`;
      } else if ((p.state || "").startsWith("error")) {
        stage.innerHTML = `<div class="loading">Не удалось загрузить видео: ${p.state}</div>`;
      } else {
        const pct = p.total ? Math.floor(p.done / p.total * 100) : 0;
        stage.innerHTML = `<div class="loading">🎬 Загружаю видео с телефона для просмотра… ${pct}%<br><span class="muted">${fmtSize(p.done)} из ${fmtSize(p.total)}<br>(MTP не умеет перематывать, поэтому видео сначала копируется во временный кэш)</span></div>`;
        lbPoll = setTimeout(step, 400);
      }
    };
    step();
  }
}
function lbGo(delta) {
  const k = st.order.indexOf(lbI) + delta;
  if (k >= 0 && k < st.order.length) { lbI = st.order[k]; showLb(); }
}
$("#lbClose").onclick = closeLb; $("#lbPrev").onclick = () => lbGo(-1); $("#lbNext").onclick = () => lbGo(1);
$("#lb").addEventListener("click", (e) => { if (e.target.id === "lb" || e.target.id === "lbStage") closeLb(); });

document.addEventListener("keydown", (e) => {
  if (!$("#modal").classList.contains("hidden")) { if (e.key === "Escape") closeModal(); return; }
  if (lbI != null) {
    if (e.key === "Escape") closeLb();
    else if (e.key === "ArrowLeft") lbGo(-1);
    else if (e.key === "ArrowRight") lbGo(1);
    else if (e.key === " " && !st.local) { e.preventDefault(); setSel([lbI], !st.sel.has(lbI)); showLb(); }
    return;
  }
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
    <div class="row"><button class="ghost" id="destCancel">Отмена</button><button class="primary" id="destOk">${thenTransfer ? "Сохранить и перенести" : "Сохранить"}</button></div>`);
  document.querySelectorAll(".drive").forEach(el => el.onclick = () => { $("#destIn").value = el.dataset.root + "Фото с телефона"; });
  $("#destPick").onclick = async () => { const r = await api("/api/pickfolder", {}); if (r.dest) $("#destIn").value = r.dest; };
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
  const ids = [...st.sel].sort((a, b) => (st.items[a].date < st.items[b].date ? -1 : 1));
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
  $("#xErr").innerHTML = t.errors.length ? `<b>Ошибки (${t.errors.length}):</b><br>` + t.errors.map(e => `${e.name}: ${e.error}`).join("<br>") : "";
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
pollDevices(); setInterval(pollDevices, 4000);
pollState();
pollTransfer();
