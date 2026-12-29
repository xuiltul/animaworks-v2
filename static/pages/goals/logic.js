// ── Goals: pure logic ───────────────────────
// Grouping, action availability, badge count, time text, usage rows and
// event/message field selection. No DOM and no imports so it can be tested
// directly in Node.

export const GOAL_GROUPS = ["needs", "running", "waiting", "paused", "closed"];

const DEFAULT_TRANSLATE = (key, vars = {}) =>
  String(key).replace(/\{(\w+)\}/g, (_, name) => String(vars[name] ?? ""));

function _translate(translate) {
  return typeof translate === "function" ? translate : DEFAULT_TRANSLATE;
}

function _count(value) {
  const number = Number(value);
  return Number.isFinite(number) && number > 0 ? number : 0;
}

/** A goal needs the human when it is in review or has unanswered questions. */
export function needsHuman(goal) {
  if (!goal) return false;
  return goal.status === "review" || _count(goal.questions) > 0;
}

/** Sidebar badge: number of goals that need the human. */
export function badgeCount(goals) {
  if (!Array.isArray(goals)) return 0;
  return goals.reduce((total, goal) => total + (needsHuman(goal) ? 1 : 0), 0);
}

export function goalGroup(goal) {
  const status = String(goal?.status || "");
  if (status === "closed" && !needsHuman(goal)) return "closed";
  if (needsHuman(goal)) return "needs";
  if (status === "active") return "running";
  if (status === "waiting") return "waiting";
  if (status === "paused") return "paused";
  if (status === "closed") return "closed";
  return "running";
}

/** All five groups in display order; goal order is kept inside each group. */
export function groupGoals(goals) {
  const buckets = Object.fromEntries(GOAL_GROUPS.map((key) => [key, []]));
  for (const goal of Array.isArray(goals) ? goals : []) {
    const key = goalGroup(goal);
    if (buckets[key]) buckets[key].push(goal);
  }
  return GOAL_GROUPS.map((key) => ({ key, goals: buckets[key] }));
}

/** Actions a human may take in the goal's current status. */
export function allowedActions(goalOrStatus) {
  const status = typeof goalOrStatus === "string" ? goalOrStatus : goalOrStatus?.status;
  switch (status) {
    case "active":
    case "waiting":
      return ["pause", "close"];
    case "paused":
      return ["resume", "close"];
    case "review":
      return ["close", "send_back"];
    default:
      return [];
  }
}

export function statusLabel(status, translate) {
  const t = _translate(translate);
  const key = `goals.status_${status || ""}`;
  const label = t(key);
  return label === key ? String(status || "") : label;
}

export function groupLabel(group, translate) {
  const t = _translate(translate);
  return t(`goals.group_${group}`);
}

/** Questions to the human first, keeping the server order within each part. */
export function sortedWaits(waits) {
  const list = Array.isArray(waits) ? waits.filter(Boolean) : [];
  return list
    .map((wait, index) => ({ wait, index }))
    .sort((a, b) => Number(Boolean(b.wait.for_human)) - Number(Boolean(a.wait.for_human)) || a.index - b.index)
    .map((entry) => entry.wait);
}

/** What the list card shows as "waiting for". */
export function waitSummary(goal) {
  const waits = Array.isArray(goal?.waits) ? goal.waits : [];
  const seen = new Set();
  const parts = [];
  for (const wait of waits) {
    const what = String(wait?.what || "").trim();
    if (what && !seen.has(what)) {
      seen.add(what);
      parts.push(what);
    }
  }
  if (parts.length) return parts.join(" · ");
  return String(goal?.status_reason || goal?.last_summary || "").trim();
}

export function isOverdue(dueAt, now = Date.now()) {
  const ts = _parseTime(dueAt);
  return ts !== null && ts <= now;
}

// ── Time text ───────────────────────────────

function _parseTime(value) {
  if (typeof value === "number") return Number.isFinite(value) ? value : null;
  if (typeof value !== "string" || !value.trim()) return null;
  const ts = Date.parse(value);
  return Number.isFinite(ts) ? ts : null;
}

function _pad(value) {
  return String(value).padStart(2, "0");
}

/** Stable local date-time text used when relative time is too far away. */
export function absoluteTime(value) {
  const ts = _parseTime(value);
  if (ts === null) return "";
  const date = new Date(ts);
  return `${date.getFullYear()}-${_pad(date.getMonth() + 1)}-${_pad(date.getDate())} `
    + `${_pad(date.getHours())}:${_pad(date.getMinutes())}`;
}

const MINUTE_MS = 60_000;
const HOUR_MS = 60 * MINUTE_MS;
const DAY_MS = 24 * HOUR_MS;

export function timeText(value, now = Date.now(), translate) {
  const t = _translate(translate);
  const ts = _parseTime(value);
  if (ts === null) return t("goals.time_unknown");
  const diff = ts - now;
  const abs = Math.abs(diff);

  if (abs < MINUTE_MS) return diff >= 0 ? t("goals.time_soon") : t("goals.time_just_now");

  if (diff > 0) {
    if (diff < HOUR_MS) return t("goals.time_in_minutes", { count: Math.ceil(diff / MINUTE_MS) });
    if (diff < DAY_MS) return t("goals.time_in_hours", { count: Math.ceil(diff / HOUR_MS) });
    if (diff < 7 * DAY_MS) return t("goals.time_in_days", { count: Math.ceil(diff / DAY_MS) });
    return absoluteTime(ts);
  }

  if (abs < HOUR_MS) return t("goals.time_minutes_ago", { count: Math.floor(abs / MINUTE_MS) });
  if (abs < DAY_MS) return t("goals.time_hours_ago", { count: Math.floor(abs / HOUR_MS) });
  if (abs < 7 * DAY_MS) return t("goals.time_days_ago", { count: Math.floor(abs / DAY_MS) });
  return absoluteTime(ts);
}

export function waitWakeText(wait, translate, now = Date.now()) {
  const t = _translate(translate);
  const wake = wait?.wake;
  if (!wake || typeof wake !== "object") return t("goals.wake_none");
  switch (wake.type) {
    case "message": {
      const names = Array.isArray(wake.from) ? wake.from.filter(Boolean) : [];
      return names.length
        ? t("goals.wake_message_from", { names: names.join(", ") })
        : t("goals.wake_message_any");
    }
    case "task":
      return t("goals.wake_task", { id: wake.task_id || "" });
    case "time":
      return t("goals.wake_time", { time: timeText(wake.at, now, t) });
    case "file":
      return t("goals.wake_file", { path: wake.path || "" });
    case "none":
    default:
      return t("goals.wake_none");
  }
}

// ── Usage ───────────────────────────────────

function _usageNumber(usage, key) {
  return _count(usage?.[key]);
}

export function normalizeUsage(usage) {
  return {
    turns: _usageNumber(usage, "turns"),
    input_tokens: _usageNumber(usage, "input_tokens"),
    output_tokens: _usageNumber(usage, "output_tokens"),
    cache_read_tokens: _usageNumber(usage, "cache_read_tokens"),
    cache_write_tokens: _usageNumber(usage, "cache_write_tokens"),
    duration_ms: _usageNumber(usage, "duration_ms"),
  };
}

/** Local calendar date key `YYYY-MM-DD`. */
export function dateKey(date) {
  const value = date instanceof Date ? date : new Date(date);
  if (Number.isNaN(value.getTime())) return "";
  return `${value.getFullYear()}-${_pad(value.getMonth() + 1)}-${_pad(value.getDate())}`;
}

export function usageLast7Days(usage, now = Date.now()) {
  const base = new Date(now);
  const rows = [];
  for (let offset = 0; offset < 7; offset++) {
    const day = new Date(base.getFullYear(), base.getMonth(), base.getDate() - offset);
    const key = dateKey(day);
    const raw = usage && typeof usage === "object" ? usage[key] : null;
    rows.push({ date: key, ...normalizeUsage(raw) });
  }
  return rows;
}

export function usageToday(goal, now = Date.now()) {
  if (goal?.usage_today && typeof goal.usage_today === "object") {
    return normalizeUsage(goal.usage_today);
  }
  const key = dateKey(new Date(now));
  const raw = goal?.usage && typeof goal.usage === "object" ? goal.usage[key] : null;
  return raw && typeof raw === "object" ? normalizeUsage(raw) : null;
}

export function usageTokens(usage) {
  if (!usage) return 0;
  return _count(usage.input_tokens) + _count(usage.output_tokens);
}

export function usageCache(usage) {
  if (!usage) return 0;
  return _count(usage.cache_read_tokens) + _count(usage.cache_write_tokens);
}

export function formatCount(value) {
  const number = Number(value);
  if (!Number.isFinite(number)) return "0";
  return Math.max(0, Math.round(number)).toLocaleString("en-US");
}

export function formatDuration(ms, translate) {
  const t = _translate(translate);
  const value = Math.max(0, Number(ms) || 0);
  if (value < MINUTE_MS) {
    const seconds = value / 1000;
    return t("goals.duration_seconds", { value: seconds >= 10 ? String(Math.round(seconds)) : seconds.toFixed(1).replace(/\.0$/, "") });
  }
  if (value < HOUR_MS) return t("goals.duration_minutes", { value: String(Math.round(value / MINUTE_MS)) });
  return t("goals.duration_hours", { value: (value / HOUR_MS).toFixed(1).replace(/\.0$/, "") });
}

// ── Evidence, messages and events ───────────

export function evidenceItems(evidence) {
  if (!Array.isArray(evidence)) return [];
  return evidence.map((item) => {
    const text = typeof item === "string" ? item : String(item ?? "");
    const trimmed = text.trim();
    const url = /^https?:\/\//i.test(trimmed) ? trimmed : "";
    return { text, trimmed, url };
  }).filter((item) => item.trimmed);
}

export function goalThreadId(goal) {
  if (!goal) return "";
  if (goal.id) return `goal-${goal.id}`;
  return goal.thread_id ? String(goal.thread_id) : "";
}

export function messageFrom(message) {
  if (!message || typeof message !== "object") return "";
  return _firstText(message.from, message.sender, message.author, message.actor, message.by);
}

export function messageBody(message) {
  if (!message || typeof message !== "object") return "";
  return _firstText(message.text, message.content, message.body, message.message, message.summary);
}

export function messageTime(message) {
  if (!message || typeof message !== "object") return "";
  return _firstText(message.ts, message.created_at, message.timestamp, message.at);
}

export function eventDetail(event) {
  const data = event?.data;
  if (typeof data === "string") return data;
  if (!data || typeof data !== "object") return "";
  const parts = [];
  const seen = new Set();
  const add = (value) => {
    if (value === null || value === undefined || value === "") return;
    let text = "";
    if (Array.isArray(value)) text = value.filter((item) => item !== null && item !== undefined).join(", ");
    else if (typeof value === "object") return;
    else text = String(value);
    text = text.trim();
    if (!text || seen.has(text)) return;
    seen.add(text);
    parts.push(text);
  };
  for (const key of ["reason", "why", "note", "summary", "message", "text", "detail", "error", "what"]) {
    add(data[key]);
  }
  add(data.from);
  add(data.task_id);
  add(data.path);
  add(data.at);
  add(data.status);
  return parts.join(" · ");
}

export function eventTypeLabel(type, translate) {
  const t = _translate(translate);
  const key = `goals.event_${type || ""}`;
  const label = t(key);
  return label === key ? String(type || "") : label;
}

function _firstText(...values) {
  for (const value of values) {
    if (typeof value === "string" && value.trim()) return value;
    if (typeof value === "number" && Number.isFinite(value)) return String(value);
  }
  return "";
}
