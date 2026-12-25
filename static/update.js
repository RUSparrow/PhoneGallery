"use strict";
// Quiet updates: a badge in the header when a newer version is out, and a window with "Обновить" / "Позже".
let updInfo = null, updTimer = null, updLocal = null;

async function pollUpdate() {
  clearTimeout(updTimer);
  const u = await api("/api/update").catch(() => null);
  if (u) {
    if (updLocal && updLocal !== u.local) return location.reload();   // the new version is running already
    updLocal = u.local; updInfo = u;
    $("#updBtn").classList.toggle("hidden", u.state === "idle");
    $("#updBtn").title = `Вышла версия ${u.version}. Нажмите, чтобы обновить`;
    if ($("#updGo")) drawUpdate();
  }
  // while the program restarts there is no answer at all: keep asking
  const quick = updInfo && (updInfo.state === "downloading" || updInfo.state === "restarting");
  updTimer = setTimeout(pollUpdate, quick ? 500 : updInfo && updInfo.state === "available" ? 60000 : 10000);
}

function drawUpdate() {
  const u = updInfo, run = u.state === "downloading", re = u.state === "restarting";
  $("#updText").textContent = re ? "Устанавливаю. Программа откроется снова через несколько секунд."
    : run ? `Скачиваю… ${fmtSize(u.done)} из ${fmtSize(u.total)}`
    : u.error ? "Не удалось обновить: " + u.error
    : `У вас ${u.local}. ` + (u.can_install ? "Обновление займёт меньше минуты, настройки сохранятся." : "Скачайте новую версию со страницы релиза.");
  $("#updText").style.color = u.error && !run && !re ? "var(--err)" : "";
  $("#updBar").classList.toggle("hidden", !run && !re);
  $("#updBar div").style.width = (re ? 100 : u.total ? u.done / u.total * 100 : 0) + "%";
  $("#updGo").classList.toggle("hidden", !u.can_install);
  $("#updGo").disabled = run || re;
  $("#updGo").textContent = u.error ? "Попробовать ещё раз" : "Обновить";
  $("#updLater").textContent = run ? "Отмена" : "Позже";
  $("#updLater").classList.toggle("hidden", re);
}

$("#updBtn").onclick = () => {
  const u = updInfo;
  openModal(`<h3>⬆ Вышла PhoneGallery ${esc(u.version)}</h3>
    <div id="updText"></div>
    <div id="updBar" class="prog hidden"><div></div></div>
    <div class="muted" style="white-space:pre-line;margin-top:10px">${esc(u.notes)}</div>
    <div class="row">${/^https:\/\//.test(u.page) ? `<a class="muted" style="margin-right:auto" target="_blank" rel="noreferrer" href="${esc(u.page)}">Что нового</a>` : ""}
    <button class="ghost" id="updLater">Позже</button><button class="primary" id="updGo">Обновить</button></div>`);
  $("#updLater").onclick = async () => {
    if (updInfo.state === "downloading") { await api("/api/update/cancel", {}).catch(() => {}); return pollUpdate(); }
    closeModal();
  };
  $("#updGo").onclick = async () => {
    $("#updGo").disabled = true;
    try { await api("/api/update/install", {}); } catch (e) { toast(e.message, true, 6000); }
    pollUpdate();
  };
  drawUpdate();
};

window.addEventListener("DOMContentLoaded", pollUpdate);
