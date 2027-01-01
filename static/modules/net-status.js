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

/** Run `fn` when the line is back, for as long as the page now in `container` is open. */
export function onLineBack(container, fn) {
  const page = container.firstElementChild;
  const back = () => {
    if (page && page.isConnected) fn();
    else window.removeEventListener("aw:net-recovered", back);
  };
  window.addEventListener("aw:net-recovered", back);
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
