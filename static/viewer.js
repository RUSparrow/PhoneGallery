"use strict";
// Full-window photo/video viewer: zoom with the wheel, drag to pan, film strip at the bottom.
// Loaded before app.js; uses its helpers ($, st, api, fmtSize…) only after initViewer() is called from there.
let lbI = null, lbPoll = null;

const STRIP = 9;                  // thumbnails on each side of the current one
const lbCache = new Map();        // url -> Image: the current photo and its neighbours, already loaded
const strip = new Map();          // i -> film strip element
// el: what is shown (img/video), nw × nh: its own size, s: scale, x/y: offset of its centre from the centre of the free area
const vw = { el: null, nw: 0, nh: 0, s: 1, x: 0, y: 0, full: false, dir: 1, timer: null };

const isVideo = () => vw.el && vw.el.tagName === "VIDEO";
const viewUrl = (it) => `/api/view?i=${it.i}&g=${st.gen}&s=${it.size}`;
const thumbUrl = (i) => `/api/thumb?i=${i}&g=${st.gen}`;

// ------------------------------------------------------------------ zoom & pan
// The free area: the whole window in full screen, otherwise without the panels.
function lbArea() {
  const w = innerWidth, h = innerHeight;
  if (document.fullscreenElement) return { w, h, cx: w / 2, cy: h / 2 };
  const top = 52, bottom = 128, side = w > 700 ? 64 : 0;
  return { w: w - side * 2, h: h - top - bottom, cx: w / 2, cy: top + (h - top - bottom) / 2 };
}
const oneToOne = () => 1 / (window.devicePixelRatio || 1);   // scale at which a photo pixel is a screen pixel
function fitScale() {
  const a = lbArea(), k = Math.min(a.w / vw.nw, a.h / vw.nh);
  return vw.full && !isVideo() ? Math.min(k, oneToOne()) : k;  // small photos are not blown up
}
const maxScale = () => Math.max(8 * oneToOne(), fitScale() * 4);
const isZoomed = () => vw.el != null && vw.s > fitScale() * 1.001;

function applyView() {
  if (!vw.el || !vw.nw) return;
  const a = lbArea(), fit = fitScale();
  vw.s = Math.max(fit, Math.min(maxScale(), vw.s));
  const mx = Math.max(0, (vw.nw * vw.s - a.w) / 2), my = Math.max(0, (vw.nh * vw.s - a.h) / 2);
  vw.x = Math.max(-mx, Math.min(mx, vw.x)); vw.y = Math.max(-my, Math.min(my, vw.y));
  const e = vw.el.style;
  e.width = vw.nw * fit + "px"; e.height = vw.nh * fit + "px";
  e.left = a.cx + "px"; e.top = a.cy + "px";
  e.transform = `translate(calc(-50% + ${vw.x}px), calc(-50% + ${vw.y}px)) scale(${vw.s / fit})`;
  if (lv.v) lv.v.style.cssText = e.cssText;   // the live video lies exactly over its photo
  const z = isZoomed();
  $("#lb").classList.toggle("zoomed", z);
  if (isVideo()) vw.el.controls = !z;   // zoomed controls would be out of the window
  $("#lbPct").textContent = vw.full ? Math.round(vw.s / oneToOne() * 100) + "%" : "…";
}
// Zoom so that the point (px, py) of the window stays where it is.
function zoomTo(s, px, py) {
  if (!vw.el || !vw.nw) return;
  const a = lbArea();
  if (px == null) { px = a.cx; py = a.cy; }
  s = Math.max(fitScale(), Math.min(maxScale(), s));
  const k = s / vw.s, dx = px - a.cx, dy = py - a.cy;
  vw.x = dx - (dx - vw.x) * k; vw.y = dy - (dy - vw.y) * k; vw.s = s;
  applyView();
}
function zoomFit() { vw.s = 0; vw.x = vw.y = 0; applyView(); }
function toggleZoom(px, py) {
  if (isZoomed()) return zoomFit();
  zoomTo(fitScale() < oneToOne() * 0.95 ? oneToOne() : fitScale() * 2, px, py);
}

// The window has changed: a zoomed photo stays zoomed, a fitted one is fitted again.
function refit() {
  if (lbI == null) return;
  if ($("#lb").classList.contains("zoomed")) applyView(); else zoomFit();
}

// Put a loaded img/video on the stage. With keep, the part being looked at stays (thumbnail -> full photo).
function setView(el, nw, nh, full, keep) {
  const zoomed = keep && isZoomed(), shown = vw.nw * vw.s;
  if (vw.el && vw.el !== el) vw.el.remove();
  Object.assign(vw, { el, nw, nh, full });
  if (el.parentElement !== $("#lbStage")) $("#lbStage").prepend(el);
  if (zoomed) { vw.s = shown / nw; applyView(); } else zoomFit();
}
function clearView() {
  liveClear();
  clearTimeout(lbPoll); clearTimeout(vw.timer);
  if (isVideo()) { vw.el.pause(); vw.el.removeAttribute("src"); vw.el.load(); }
  if (vw.el) vw.el.remove();
  Object.assign(vw, { el: null, nw: 0, nh: 0, s: 1, x: 0, y: 0, full: false });
  $("#lb").classList.remove("zoomed"); $("#lbPct").textContent = "…"; lbNote("");
}
function lbNote(html) { $("#lbNote").innerHTML = html; $("#lbNote").classList.toggle("hidden", !html); }

// ------------------------------------------------------------------ open / close / turn over
function openLb(i) {
  lbI = i; vw.dir = 1; $("#lb").classList.remove("hidden"); showLb();
}
function closeLb() {
  const t = tiles.get(lbI);
  $("#lb").classList.add("hidden"); clearView(); lbI = null; for (const u of lbCache.keys()) dropPhoto(u);
  strip.clear(); $("#lbStrip").replaceChildren(); heicStop();
  if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
  if (t && t.isConnected) t.scrollIntoView({ block: "nearest" });   // the gallery stays at the last viewed photo
}
function lbGo(delta) {
  const k = st.order.indexOf(lbI) + delta;
  if (k >= 0 && k < st.order.length && delta) { vw.dir = Math.sign(delta); lbI = st.order[k]; showLb(); }
}
function showLb() {
  clearView(); lbInfo(); lbStrip();
  const it = st.items[lbI];
  if (it.kind === "video") return showVideo(it);
  showPhoto(it);
}

function showPhoto(it) {
  const want = lbI, url = viewUrl(it);
  const ready = lbCache.get(url);
  if (ready && ready.complete && ready.naturalWidth) {
    setView(ready, ready.naturalWidth, ready.naturalHeight, true); liveOpen(it); preload(); return;
  }
  // The thumbnail is there at once; the photo replaces it when it has arrived.
  const th = new Image(); th.draggable = false;
  th.onload = () => { if (lbI === want && !vw.full) setView(th, th.naturalWidth, th.naturalHeight, false); };
  th.src = thumbUrl(it.i);
  const slow = setTimeout(() => { if (lbI === want && !vw.full) lbNote("Загрузка…"); }, 400);
  // A short pause: while an arrow key is held, photos flying past are not read from the phone.
  vw.timer = setTimeout(() => {
    const img = loadPhoto(it);
    const ok = () => { clearTimeout(slow); if (lbI === want) { lbNote(""); setView(img, img.naturalWidth, img.naturalHeight, true, true); liveOpen(it); preload(); } };
    const bad = () => {
      clearTimeout(slow); if (lbI !== want) return;
      lbNote(`Не удалось показать это фото (${esc(it.name.split(".").pop())}).<br>${st.local ? "Нажмите «Показать в папке», чтобы открыть его в другой программе." : "Файл всё равно перенесётся."}`);
    };
    if (img.complete && img.naturalWidth) ok(); else { img.onload = ok; img.onerror = bad; }
  }, 70);
}
function loadPhoto(it) {
  const url = viewUrl(it);
  let img = lbCache.get(url);
  if (!img) {
    img = new Image(); img.draggable = false; lbCache.set(url, img);
    img.addEventListener("error", () => { if (lbCache.get(url) === img) dropPhoto(url); });   // tried again when opened again
    if (/\.hei[cf]$/i.test(it.name)) heicLoad(url, img); else img.src = url;
  }
  return img;
}
function dropPhoto(url) {
  const img = lbCache.get(url); lbCache.delete(url);
  if (img && img.src.startsWith("blob:")) URL.revokeObjectURL(img.src);
}

// HEIC goes through a worker (heic.js) that turns it into JPEG, one photo at a time.
const heic = { worker: null, job: null, queue: [] };
function heicLoad(url, img) { heic.queue.push({ url, img }); heicNext(); }
function heicNext() {
  if (heic.job) return;
  heic.queue = heic.queue.filter(j => lbCache.get(j.url) === j.img);   // turned over already
  const cur = lbI == null ? "" : viewUrl(st.items[lbI]), k = heic.queue.findIndex(j => j.url === cur);
  const job = heic.queue.splice(Math.max(k, 0), 1)[0];
  if (!job) return;
  heic.job = job;
  const done = (blob) => {
    heic.job = null;
    if (lbCache.get(job.url) === job.img) {
      if (blob) job.img.src = URL.createObjectURL(blob); else job.img.dispatchEvent(new Event("error"));
    }
    heicNext();
  };
  if (!heic.worker) heic.worker = new Worker("/static/heic.js");
  heic.worker.onmessage = (e) => { if (e.data.error) console.warn("HEIC", e.data.error); done(e.data.blob); };
  heic.worker.onerror = () => { heic.worker.terminate(); heic.worker = null; done(null); };
  heic.worker.postMessage({ url: new URL(job.url, location.href).href });
}
// The decoder keeps hundreds of megabytes once it has worked, so it goes away with the viewer.
function heicStop() {
  if (heic.worker) heic.worker.terminate();
  Object.assign(heic, { worker: null, job: null, queue: [] });
}
// Load the next photo in the direction of turning over; drop the ones further away.
function preload() {
  const k = st.order.indexOf(lbI), near = [-1, 0, 1].map(d => st.items[st.order[k + d]]).filter(Boolean).map(viewUrl);
  for (const u of lbCache.keys()) if (!near.includes(u)) dropPhoto(u);
  const next = st.items[st.order[k + vw.dir]];
  if (next && next.kind === "image") loadPhoto(next);
}

// ------------------------------------------------------------------ live photos, as on an iPhone:
// the video plays once without sound when the photo opens, and with sound while the photo is held or the mouse is on LIVE.
const lv = { v: null, i: null, timer: null, ready: false, bad: false, want: false };
function liveOpen(it) {              // after the photo itself: a phone gives one file at a time
  if (it.live === undefined) return;
  lv.i = it.live; $("#lbLive").classList.remove("hidden");
  const prep = async () => {
    const p = await api("/api/video_prep?i=" + it.live).catch(() => ({ state: "error" }));
    if (lv.i !== it.live) return;
    if ((p.state || "").startsWith("error")) return liveBad();
    if (p.state !== "ready") { lv.timer = setTimeout(prep, 200); return; }
    const v = lv.v = document.createElement("video");
    v.className = "live"; v.muted = true; v.preload = "auto"; v.disablePictureInPicture = true;
    v.onloadeddata = () => { if (lv.v === v) { if (!v.videoWidth) return liveBad(); lv.ready = true; livePlay(lv.want); } };
    v.onended = () => { if (lv.v === v) liveStop(); };
    v.onerror = () => { if (lv.v === v) liveBad(); };
    v.src = viewUrl(st.items[it.live]);
    $("#lbStage").insertBefore(v, $("#lbNote")); applyView();
  };
  lv.timer = setTimeout(prep, 350);   // photos flying past do not read their videos from the phone
}
function livePlay(sound) {
  if (lv.i == null) return;
  if (lv.bad) return liveNote();
  lv.want = sound;
  if (!lv.ready) return;              // starts by itself when it has arrived
  lv.v.muted = !sound; lv.v.currentTime = 0;
  lv.v.play().then(() => { if (lv.v && !lv.v.paused) { lv.v.classList.add("on"); $("#lbLive").classList.add("on"); } }, () => {});
}
function liveStop() {
  lv.want = false; $("#lbLive").classList.remove("on");
  if (lv.v) { lv.v.pause(); lv.v.classList.remove("on"); }
  if (lv.bad) lbNote("");
}
function liveBad() {
  const want = lv.want; lv.bad = true; $("#lbLive").classList.add("bad");
  if (want) liveNote();
}
function liveNote() { lbNote("Не удалось проиграть видео этого живого фото."); }
function liveClear() {
  clearTimeout(lv.timer);
  if (lv.v) { lv.v.onerror = null; lv.v.pause(); lv.v.removeAttribute("src"); lv.v.load(); lv.v.remove(); }
  Object.assign(lv, { v: null, i: null, ready: false, bad: false, want: false });
  $("#lbLive").className = "hidden";
}

function showVideo(it) {
  const want = lbI;
  const step = async () => {
    const p = await api("/api/video_prep?i=" + it.i).catch(() => ({}));
    if (lbI !== want) return;
    if (p.state === "ready") {
      lbNote("");
      const v = document.createElement("video");
      v.controls = v.autoplay = true; v.setAttribute("controlslist", "nofullscreen");
      v.onloadedmetadata = () => {
        if (lbI !== want) return;
        if (v.videoWidth) setView(v, v.videoWidth, v.videoHeight, true); else v.onerror();
      };
      v.onerror = () => { if (lbI === want) lbNote(`Это видео браузер не показывает.<br>${st.local ? "Нажмите «Показать в папке», чтобы открыть его в другой программе." : "Файл всё равно перенесётся."}`); };
      v.src = viewUrl(it);
    } else if ((p.state || "").startsWith("error")) {
      lbNote("Не удалось загрузить видео: " + esc(p.state));
    } else {
      const pct = p.total ? Math.floor(p.done / p.total * 100) : 0;
      lbNote(`🎬 Загружаю видео с телефона для просмотра… ${pct}%<br><span class="muted">${fmtSize(p.done)} из ${fmtSize(p.total)}<br>(MTP не умеет перематывать, поэтому видео сначала копируется во временный кэш)</span>`);
      lbPoll = setTimeout(step, 400);
    }
  };
  step();
}

// ------------------------------------------------------------------ panels
function lbInfo() {
  const it = st.items[lbI], d = new Date(it.date);
  $("#lbInfo").innerHTML = `<span>${st.order.indexOf(lbI) + 1} из ${st.order.length}</span><b>${esc(it.name)}</b>
    <span>${d.getDate()} ${MONTHS_G[d.getMonth()]} ${d.getFullYear()}, ${it.date.slice(11, 16)}${it.dsrc === "mtime" ? " (дата файла)" : ""}</span>
    <span>${fmtSize(fullSize(it))}</span><span class="ell" title="${esc(it.path)}">${esc(it.path)}</span>
    <span style="margin-left:auto"></span>${it.copied ? (st.local || !isCopied(it) ? "" : '<span style="color:var(--ok)">✓ уже на ПК</span>') + '<button class="ghost" id="lbShow">Показать в папке</button>' : ""}
    <button class="ghost" id="lbSel">${st.sel.has(lbI) ? "✓ Выбрано" : "Выбрать"}</button>
    <button class="ghost danger" id="lbDel" title="Удалить (Delete)">🗑 Удалить</button>`;
  $("#lbDel").onclick = () => deleteModal([lbI]);
  $("#lbSel").onclick = lbToggleSel;
  if ($("#lbShow")) $("#lbShow").onclick = () => api("/api/open", { i: lbI }).catch(e => toast(e.message, true));
}
function lbToggleSel() { setSel([lbI], !st.sel.has(lbI)); lbInfo(); lbStrip(); }

function lbStrip() {
  const k = st.order.indexOf(lbI), box = $("#lbStrip"), keep = new Set();
  for (let d = -STRIP; d <= STRIP; d++) {
    const i = st.order[k + d]; if (i === undefined) continue;
    keep.add(i);
    let c = strip.get(i);
    if (!c) {
      c = document.createElement("div"); c.className = "sth " + st.items[i].kind; c.dataset.i = i;
      const img = new Image(); img.draggable = false; img.fetchPriority = "low";
      img.onload = () => img.classList.add("ld");
      img.src = thumbUrl(i); c.appendChild(img);
      strip.set(i, c); box.appendChild(c);
    }
    c.style.transform = `translateX(${d * 66 - 31}px)`;
    c.classList.toggle("cur", !d); c.classList.toggle("sel", st.sel.has(i));
  }
  for (const [i, c] of strip) if (!keep.has(i)) { c.remove(); strip.delete(i); }
}

function lbFullscreen() {
  if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
  else document.documentElement.requestFullscreen().catch(() => {});
}
// In full screen the panels hide while the mouse is still.
let idleTimer = null;
function lbWake() {
  const lb = $("#lb"); lb.classList.remove("idle"); clearTimeout(idleTimer);
  if (document.fullscreenElement) idleTimer = setTimeout(() => lb.classList.add("idle"), 2000);
}

// ------------------------------------------------------------------ keyboard; called by app.js while the viewer is open
function lbKey(e) {
  if (e.ctrlKey || e.altKey || e.metaKey) return;
  const k = e.key, end = st.order.length - 1 - st.order.indexOf(lbI);
  if (k === "Escape") closeLb();
  else if (k === "ArrowLeft") lbGo(-1);
  else if (k === "ArrowRight") lbGo(1);
  else if (k === "Delete") deleteModal([lbI]);
  else if (k === "Home") lbGo(-st.order.indexOf(lbI));
  else if (k === "End") lbGo(end);
  else if (k === "+" || k === "=") zoomTo(vw.s * 1.25);
  else if (k === "-") zoomTo(vw.s / 1.25);
  else if (k === "0") zoomFit();
  else if (k === "1") zoomTo(oneToOne());
  else if (e.code === "KeyL") { if (!e.repeat) livePlay(true); }
  else if (e.code === "KeyF") lbFullscreen();   // the same key in the Russian layout
  else if (k === " ") { if (isVideo()) playPause(); else lbToggleSel(); }
  else return;
  e.preventDefault();
}
function playPause() { if (vw.el.paused) vw.el.play().catch(() => {}); else vw.el.pause(); }

// ------------------------------------------------------------------ mouse
function initViewer() {
  const lb = $("#lb"), stage = $("#lbStage");
  $("#lbClose").onclick = closeLb; $("#lbPrev").onclick = () => lbGo(-1); $("#lbNext").onclick = () => lbGo(1);
  $("#lbIn").onclick = () => zoomTo(vw.s * 1.25); $("#lbOut").onclick = () => zoomTo(vw.s / 1.25);
  $("#lbPct").onclick = () => toggleZoom(); $("#lbFull").onclick = lbFullscreen;
  $("#lbStrip").onclick = (e) => {
    const c = e.target.closest(".sth"); if (c) lbGo(st.order.indexOf(+c.dataset.i) - st.order.indexOf(lbI));
  };
  stage.addEventListener("wheel", (e) => {
    e.preventDefault();
    const dy = e.deltaMode ? e.deltaY * 33 : e.deltaY;   // a pinch on a touchpad comes as small steps with ctrlKey
    zoomTo(vw.s * Math.exp(-dy * (e.ctrlKey ? 0.01 : 0.002)), e.clientX, e.clientY);
  }, { passive: false });

  $("#lbLive").onmouseenter = $("#lbLive").onclick = () => livePlay(true);
  $("#lbLive").onmouseleave = liveStop;

  let drag = null, hold = null;
  const overEl = (e) => {
    if (!vw.el) return false;
    const r = vw.el.getBoundingClientRect();
    return e.clientX >= r.left && e.clientX <= r.right && e.clientY >= r.top && e.clientY <= r.bottom;
  };
  stage.addEventListener("pointerdown", (e) => {
    if (e.button || (isVideo() && !isZoomed() && overEl(e))) return;   // leave the video its own controls
    e.preventDefault();
    drag = { px: e.clientX, py: e.clientY, x: vw.x, y: vw.y, moved: false, over: overEl(e) };
    stage.setPointerCapture(e.pointerId);
    clearTimeout(hold);
    if (drag.over && lv.i != null) hold = setTimeout(() => { if (drag && !drag.moved) { drag.held = true; livePlay(true); } }, 250);
  });
  stage.addEventListener("pointermove", (e) => {
    if (!drag) return;
    const dx = e.clientX - drag.px, dy = e.clientY - drag.py;
    if (!drag.moved && Math.hypot(dx, dy) < 4) return;
    if (!drag.moved && drag.held) liveStop();
    drag.moved = true; stage.classList.add("drag");
    vw.x = drag.x + dx; vw.y = drag.y + dy; applyView();
  });
  const drop = (e) => {
    const d = drag; drag = null; stage.classList.remove("drag"); clearTimeout(hold);
    if (d && d.held) { if (!d.moved) liveStop(); return; }
    if (!d || d.moved || e.type !== "pointerup") return;
    if (!d.over) closeLb();                // a click beside the photo
    else if (isVideo()) playPause();
  };
  stage.addEventListener("pointerup", drop); stage.addEventListener("pointercancel", drop);
  stage.addEventListener("dblclick", (e) => { if (!isVideo() && overEl(e)) toggleZoom(e.clientX, e.clientY); });

  lb.addEventListener("mousemove", lbWake);
  document.addEventListener("fullscreenchange", () => { lbWake(); refit(); });
  window.addEventListener("resize", refit);
}
