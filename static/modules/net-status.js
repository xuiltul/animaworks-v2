/* ── Connection state ──────────────────────────
   Shows a small line while the server cannot be reached, and tells the rest of the UI
   ("aw:net-recovered") when it can be again, so nothing waits for its next timer. */

import { t } from "/shared/i18n.js";

const FAILURES_BEFORE_NOTICE = 2;
let _failures = 0;
let _down = false;
let _started = false;

function _render() {
  let el = document.getElementById("awNetStatus");
  if (!el) {
    el = document.createElement("div");
    el.id = "awNetStatus";
    el.className = "aw-net-status";
    el.setAttribute("role", "status");
  }
  // Over the talk, clear of the header's buttons; other pages have no such place.
  const host = document.querySelector(".chat-messages-area") || document.body;
  if (el.parentElement !== host) host.appendChild(el);
  el.textContent = _down ? t("pwa.offline") : "";
  el.classList.toggle("visible", _down);
}

function _set(down) {
  if (_down === down) return;
  _down = down;
  _render();
  if (!down) window.dispatchEvent(new CustomEvent("aw:net-recovered"));
}

/**
 * Run `fn` when the line is back after a read failed, for as long as the page now in
 * `container` is open. One lost request is enough: the page may show a kept answer.
 * @param {(path: string) => boolean | void} [onMiss] - Told of each failed read; false ignores it
 */
export function onLineBack(container, fn, onMiss) {
  const page = container.firstElementChild;
  let missed = false;
  const gone = () => {
    if (page?.isConnected) return false;
    document.removeEventListener("aw:read-missed", miss);
    document.removeEventListener("aw:net", net);
    return true;
  };
  const miss = ({ detail }) => {
    if (!gone() && onMiss?.(detail.path) !== false) missed = true;
  };
  const net = ({ detail }) => {
    if (gone() || !detail.ok || !missed) return;
    missed = false;
    setTimeout(() => { if (!gone()) fn(); }, 200);
  };
  document.addEventListener("aw:read-missed", miss);
  document.addEventListener("aw:net", net);
}

export function initNetStatus() {
  if (_started) return;
  _started = true;
  document.addEventListener("aw:net", ({ detail }) => {
    _failures = detail.ok ? 0 : _failures + 1;
    if (detail.ok) _set(false);
    else if (_failures >= FAILURES_BEFORE_NOTICE || navigator.onLine === false) _set(true);
  });
  // The notice sits inside the page; opening another one takes it away.
  new MutationObserver(() => {
    if (_down && !document.getElementById("awNetStatus")) _render();
  }).observe(document.body, { childList: true, subtree: true });
  window.addEventListener("offline", () => _set(true));
  // "online" only means there is a network; the next request says whether the server answers.
  window.addEventListener("online", () => window.dispatchEvent(new CustomEvent("aw:net-recovered")));
  if (navigator.onLine === false) _set(true);
}
