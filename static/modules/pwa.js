/* ── Home-screen app: service worker and updates ──
   A new version is fetched in the background and swapped in while the app is out of
   sight, so nobody watches it reload or loses what they were doing. */

import { basePath } from "/shared/base-path.js";
import { t } from "/shared/i18n.js";
import { ChatSessionManager } from "../shared/chat/session-manager.js";

const CHECK_EVERY_MS = 30 * 60 * 1000;
let _lastCheck = 0;
let _waiting = null;
let _reloadDue = false;

/** Reloading now would cut off something that is not stored anywhere. */
function _busy() {
  if (ChatSessionManager.getInstance().isAnyStreaming()) return true;
  if (document.querySelector(".aw-call-screen, .editing")) return true;
  return [...document.querySelectorAll('[data-chat-id="chatPagePreviewBar"]')]
    .some((bar) => bar.childElementCount > 0);
}

function _swap() {
  if (_waiting) _waiting.postMessage("skip-waiting");
  else if (_reloadDue) window.location.reload();
}

function _swapIfUnseen() {
  if (document.visibilityState === "hidden" && !_busy()) _swap();
}

function _offerUpdate() {
  if (document.getElementById("awUpdateChip")) return;
  const chip = document.createElement("button");
  chip.id = "awUpdateChip";
  chip.type = "button";
  chip.className = "aw-update-chip";
  chip.textContent = t("pwa.update_ready");
  chip.addEventListener("click", () => { chip.remove(); _swap(); });
  document.body.appendChild(chip);
  setTimeout(() => chip.remove(), 15000); // it is swapped in later by itself
}

function _onWaiting(worker) {
  _waiting = worker;
  _swapIfUnseen();
  if (document.visibilityState === "visible") _offerUpdate();
}

function _watch(registration) {
  const follow = (worker) => worker?.addEventListener("statechange", () => {
    if (worker.state === "installed" && navigator.serviceWorker.controller) _onWaiting(worker);
  });
  if (registration.waiting && navigator.serviceWorker.controller) _onWaiting(registration.waiting);
  follow(registration.installing);
  registration.addEventListener("updatefound", () => follow(registration.installing));
}

export async function initPwa() {
  // Only the bundled UI ships a worker, and only a secure address may run one.
  if (!("serviceWorker" in navigator) || !document.querySelector('meta[name="aw-bundled"]')) return;
  const hadController = Boolean(navigator.serviceWorker.controller);
  navigator.serviceWorker.addEventListener("controllerchange", () => {
    if (!hadController && !_waiting) return; // the very first install takes over silently
    _waiting = null;
    _reloadDue = true;
    if (!_busy()) window.location.reload();
  });
  try {
    const registration = await navigator.serviceWorker.register(`${basePath}/sw.js`, {
      scope: `${basePath}/`, updateViaCache: "none",
    });
    _lastCheck = Date.now();
    _watch(registration);
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "hidden") { _swapIfUnseen(); return; }
      if (Date.now() - _lastCheck < CHECK_EVERY_MS) return;
      _lastCheck = Date.now();
      registration.update().catch(() => {});
    });
  } catch (err) {
    console.warn("[pwa] service worker not registered:", err?.message);
  }
  // Ask the system not to clear the kept conversations when it runs short of space.
  navigator.storage?.persist?.().catch(() => {});
}
