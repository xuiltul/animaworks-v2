// ── Goals sidebar item ───────────────────────
// Shows the goals navigation item when the feature is enabled and keeps a
// badge with the number of goals that need the human.
import { api } from "./api.js";
import { onEvent } from "./websocket.js";
import { badgeCount } from "../pages/goals/logic.js";

const REFRESH_MS = 60_000;
const EVENT_DEBOUNCE_MS = 700;
const BADGE_MAX = 99;

let _started = false;
let _loading = false;
let _pending = false;
let _eventTimer = null;

function _hide() {
  const item = document.getElementById("navGoalsItem");
  const badge = document.getElementById("navGoalsBadge");
  if (item) item.hidden = true;
  if (badge) {
    badge.hidden = true;
    badge.textContent = "";
  }
}

function _render(data) {
  const item = document.getElementById("navGoalsItem");
  const badge = document.getElementById("navGoalsBadge");
  if (!item || !badge) return;
  if (!data || data.enabled !== true) {
    _hide();
    return;
  }
  item.hidden = false;
  const count = badgeCount(data.goals);
  if (count > 0) {
    badge.hidden = false;
    badge.textContent = count > BADGE_MAX ? `${BADGE_MAX}+` : String(count);
  } else {
    badge.hidden = true;
    badge.textContent = "";
  }
}

export async function refreshGoalsNav() {
  if (_loading) {
    _pending = true;
    return;
  }
  _loading = true;
  try {
    const data = await api("/api/goals", { logErrors: false });
    _render(data);
  } catch (err) {
    if (err?.status === 404) _hide();
  } finally {
    _loading = false;
    if (_pending) {
      _pending = false;
      void refreshGoalsNav();
    }
  }
}

function _scheduleRefresh() {
  if (_eventTimer) clearTimeout(_eventTimer);
  _eventTimer = setTimeout(() => {
    _eventTimer = null;
    void refreshGoalsNav();
  }, EVENT_DEBOUNCE_MS);
}

export function initGoalsNav() {
  if (_started) return;
  _started = true;
  void refreshGoalsNav();
  onEvent("goal.updated", _scheduleRefresh);
  document.addEventListener("aw:goals-changed", _scheduleRefresh);
  setInterval(() => {
    if (document.visibilityState === "visible") void refreshGoalsNav();
  }, REFRESH_MS);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") void refreshGoalsNav();
  });
}
