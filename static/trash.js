"use strict";
// Deleting files and the phone's trash. Uses st, api, $, openModal… from app.js and the viewer from viewer.js.

const plural = (n, one, few, many) => {
  const d = n % 10, h = n % 100;
  return n + " " + (d === 1 && h !== 11 ? one : d >= 2 && d <= 4 && (h < 12 || h > 14) ? few : many);
};
const nFiles = (n) => plural(n, "файл", "файла", "файлов");
const sizeOf = (ids) => ids.reduce((a, i) => a + st.items[i].size, 0);

// ------------------------------------------------------------------ trash view
function updateTrash() {
  if (st.trash && st.local) return showTrash(false);   // switched from the phone to a folder
  const t = st.items.filter(it => it.trashed && !it.deleted);
  $("#trashN").textContent = !st.local && t.length ? ` ${t.length}` : "";
  $("#trashBtn").title = st.local ? "Открыть корзину Windows" : "Корзина телефона";
  $("#trashInfo").textContent = t.length
    ? `${nFiles(t.length)} · ${fmtSize(t.reduce((a, b) => a + b.size, 0))}. Место на телефоне освободится после очистки. Android сам удаляет файлы из корзины через 30 дней.`
    : st.scan.state === "scanning" ? "Сканирую телефон…" : "пуста";
  $("#trashEmpty").disabled = !t.length;
}
function showTrash(on) {
  if (st.trash === on) return;
  setSel([...st.sel], false);
  st.trash = on; st.last = null;
  document.body.classList.toggle("trash", on);
  $("#trashHead").classList.toggle("hidden", !on);
  $("#delBtn").textContent = on ? "Удалить насовсем…" : "🗑 Удалить…";
  updateTrash(); render(); $("#main").scrollTop = 0;
}
$("#trashBtn").onclick = () => {
  if (st.local) return api("/api/open", { recycle_bin: true }).catch(e => toast(e.message, true));
  showTrash(!st.trash);
};
$("#trashBack").onclick = () => showTrash(false);
$("#trashEmpty").onclick = () => deleteModal(st.items.filter(it => it.trashed && !it.deleted).map(it => it.i), true);
$("#restoreBtn").onclick = () => runDelete(withLive([...st.sel]), "restore");
$("#delBtn").onclick = () => deleteModal([...st.sel]);

// ------------------------------------------------------------------ delete dialog
async function deleteModal(ids, emptying = false) {
  ids = ids.filter(i => st.items[i] && inView(st.items[i]));
  if (!ids.length) return;
  const one = ids.length === 1 && st.items[ids[0]];
  ids = withLive(ids);
  const gen = st.gen, inTrash = st.trash;
  const missing = st.local ? 0 : (await api("/api/delete/check", { ids }).catch(() => ({}))).not_on_pc;
  if (gen !== st.gen) return;                          // the list was replaced meanwhile
  const what = one ? `«${esc(one.name)}»${ids.length > 1 ? " вместе с живым видео" : ""}` : nFiles(ids.length);
  const where = st.local ? "из папки на ПК" : "с телефона";
  const warn = st.local ? "" : missing === undefined
    ? `<p class="warn">⚠ Не удалось проверить, есть ли копии на ПК.</p>`
    : missing ? `<p class="warn">⚠ ${ids.length === 1 ? "Копии этого файла на ПК нет." : `Без копии на ПК: ${missing} из ${ids.length}.`}</p>`
    : `<p class="muted">✓ ${ids.length === 1 ? "Копия есть" : "Копии всех файлов есть"} на ПК.</p>`;
  openModal(`<h3>${emptying ? "Очистить корзину телефона?" : `Удалить ${what} ${where}?`}</h3>
    <div class="muted">${emptying ? nFiles(ids.length) + " · " : ""}${fmtSize(sizeOf(ids))}</div>${warn}
    <p class="muted">${inTrash ? "Файлы удалятся насовсем, вернуть их будет нельзя."
      : st.local ? "Из корзины Windows файлы можно вернуть. Удалённое насовсем вернуть нельзя."
      : "Из корзины телефона файлы можно вернуть в течение 30 дней. Удалённое насовсем вернуть нельзя."}</p>
    <div class="row"><button class="ghost" id="delCancel">Отмена</button>
      <button class="danger" id="delForever">Удалить насовсем</button>
      ${inTrash ? "" : '<button class="primary" id="delTrash">В корзину</button>'}</div>`);
  const go = (mode) => { closeModal(); runDelete(ids, mode, gen); };
  $("#delCancel").onclick = closeModal;
  $("#delForever").onclick = (e) => {                  // the second click confirms: this cannot be undone
    if (e.target.dataset.sure) return go("forever");
    e.target.dataset.sure = "1"; e.target.textContent = "Точно насовсем?";
  };
  if ($("#delTrash")) $("#delTrash").onclick = () => go("trash");
  (inTrash ? $("#delCancel") : $("#delTrash")).focus();
}

// ------------------------------------------------------------------ progress
async function runDelete(ids, mode, gen = st.gen) {
  try { await api("/api/delete", { ids, mode, gen }); } catch (e) { return toast(e.message, true, 6000); }
  pollDelete();
}
let delTimer = null;
async function pollDelete(atStart) {
  clearTimeout(delTimer);
  const d = await api("/api/delete").catch(() => null);
  if (!d) { delTimer = setTimeout(() => pollDelete(atStart), 1500); return; }
  const run = d.state === "running";
  if (d.state === "idle" || (atStart && !run)) return;
  if (d.gen === st.gen) applyDeleted(d);
  const title = { trash: ["Перемещаю в корзину…", "В корзине"], forever: ["Удаляю…", "Удалено"], restore: ["Восстанавливаю…", "Восстановлено"] }[d.mode];
  // a short job only shows the toast at the end
  $("#dpan").classList.toggle("hidden", run ? Date.now() / 1000 - d.started < 0.7 : !d.errors.length);
  $("#dTitle").textContent = run ? title[0] : `${title[1]}: ${d.ids.length} из ${d.total}`;
  $("#dBar").style.width = d.done / Math.max(1, d.total) * 100 + "%";
  $("#dStats").textContent = run ? `${d.done} из ${d.total} · ${d.current}` : "";
  $("#dErr").innerHTML = d.errors.length ? `<b>Не получилось (${d.errors.length}):</b><br>` + d.errors.map(e => `${esc(e.name)}: ${esc(e.error)}`).join("<br>") : "";
  $("#dCancel").classList.toggle("hidden", !run);
  if (run) { delTimer = setTimeout(pollDelete, 300); return; }
  toast(`${title[1]}: ${nFiles(d.ids.length)}` + (d.state === "cancelled" ? ", остановлено" : "") + (d.errors.length ? `, ошибок ${d.errors.length}` : ""), !!d.errors.length);
}
function applyDeleted(d) {
  const flags = d.mode === "forever" || st.local ? { deleted: true } : { trashed: d.mode === "trash" };
  const gone = d.ids.filter(i => st.items[i] && Object.keys(flags).some(k => !!st.items[i][k] !== flags[k]));
  if (!gone.length) return;
  // keep the viewer open on the next photo that is left
  let next = null;
  if (lbI != null && gone.includes(lbI)) {
    const k = st.order.indexOf(lbI), left = (i) => !gone.includes(i);
    next = st.order.slice(k + 1).find(left) ?? st.order.slice(0, Math.max(0, k)).reverse().find(left) ?? -1;
  }
  for (const i of gone) { Object.assign(st.items[i], flags); st.sel.delete(i); }
  updateTrash(); render(); pollState();
  if (next === -1) closeLb();
  else if (next != null) openLb(next);
}
$("#dCancel").onclick = () => api("/api/delete/cancel", {});
$("#dClose").onclick = () => $("#dpan").classList.add("hidden");
