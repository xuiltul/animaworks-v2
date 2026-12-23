// ── Pane header: face / name / status ──
import { presence, displayStatus } from "../../modules/anima-presence.js";
import { openWaitingList } from "./waiting-list.js";
import { faceUrl } from "../../shared/chat/emotion-face.js";

/** Letter-in-a-circle placeholder used when no image can be loaded. */
export function initialFaceUri(name) {
  const ch = (String(name || "?").trim().charAt(0) || "?").toUpperCase()
    .replace(/&/g, "&amp;").replace(/</g, "&lt;");
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 44 44"><rect width="44" height="44" fill="#cbd5e1"/><text x="22" y="29" font-size="20" font-family="sans-serif" text-anchor="middle" fill="#475569">${ch}</text></svg>`;
  return `data:image/svg+xml;utf8,${encodeURIComponent(svg)}`;
}

/** Swap a failed face image for its fallback (the plain icon, else an initial). */
export function attachFaceFallback(rootEl, resolveFallback) {
  rootEl.addEventListener("error", (e) => {
    const img = e.target;
    if (!(img instanceof HTMLImageElement) || img.dataset.face == null) return;
    if (img.dataset.faceFailed) return;
    const fb = resolveFallback(img.dataset.face) || initialFaceUri(img.dataset.face);
    img.dataset.faceFailed = "1";
    img.src = fb;
  }, true);
}

export function statusText(t, entry, bgTasks = []) {
  const kind = displayStatus(entry);
  let base;
  if (kind === "waiting") base = t("chat.presence.status_waiting");
  else if (kind === "calling") base = t("chat.presence.status_calling");
  else if (kind === "working") {
    const working = t("chat.presence.status_working");
    base = entry.label ? `${working} · ${entry.label}` : working;
  } else base = t("chat.presence.status_idle");
  const count = Array.isArray(bgTasks) ? bgTasks.length : 0;
  return count > 0 ? t("chat.presence.status_bg_tasks", { status: base, count }) : base;
}

/** Tooltip listing the titles of tasks still running in the background. */
export function backgroundTaskTitles(tasks) {
  return (Array.isArray(tasks) ? tasks : [])
    .map((task) => String(task?.title || task?.task_id || "").trim())
    .filter(Boolean)
    .join(" · ");
}

export function createPaneHead(ctx) {
  const $ = ctx.$;
  const { state, deps } = ctx;
  const { t } = deps;

  const root = ctx.state.container;
  attachFaceFallback(root, (name) => state.animaTabAvatarUrls?.[name] || "");

  // The face in the header is the way into the anima's memory.
  root?.addEventListener("click", (e) => {
    const face = e.target.closest?.('[data-chat-id="chatPaneHeadFace"]');
    if (face && state.selectedAnima) ctx.controllers.memoryPopover?.open(face);
  });

  // "Waiting for reply" in the header opens the list of notifications to answer.
  root?.addEventListener("click", (e) => {
    const status = e.target.closest?.('[data-chat-id="chatPaneHeadStatus"].wait');
    if (!status || !state.selectedAnima) return;
    openWaitingList({
      anchor: status,
      anima: state.selectedAnima,
      getFocused: () => ({ ctx }),
      t,
      escapeHtml: deps.escapeHtml,
    });
  });

  function refresh() {
    const name = state.selectedAnima;
    const face = $("chatPaneHeadFace");
    const nameEl = $("chatPaneHeadName");
    const statusEl = $("chatPaneHeadStatus");
    if (!face || !nameEl || !statusEl) return;
    if (!name) {
      face.hidden = true;
      nameEl.textContent = "";
      statusEl.textContent = "";
      statusEl.removeAttribute("title");
      return;
    }
    const entry = presence.get(name);
    const src = faceUrl(name, presence.emotionFor(name), "S");
    face.hidden = false;
    face.dataset.face = name;
    if (face.dataset.src !== src) {
      face.dataset.src = src;
      delete face.dataset.faceFailed;
      face.src = src;
    }
    nameEl.textContent = name;
    const bgTasks = ctx.controllers?.workIndicator?.getTasks?.() || [];
    statusEl.textContent = statusText(t, entry, bgTasks);
    const titles = backgroundTaskTitles(bgTasks);
    if (titles) statusEl.title = titles;
    else statusEl.removeAttribute("title");
    const kind = displayStatus(entry);
    statusEl.classList.toggle("on", kind === "working" || kind === "calling");
    statusEl.classList.toggle("wait", kind === "waiting");
  }

  return { refresh };
}
