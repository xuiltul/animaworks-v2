// ── Live message settlement ──────────────────────
// Messages sent or received in this tab ("live") stay on screen until the server's
// history holds them. This module decides which ones it already holds.

const CLOCK_TOLERANCE_MS = 2 * 60 * 1000;
const PREFIX_LEN = 200;

function _ms(ts) {
  const value = Date.parse(ts || "");
  return Number.isNaN(value) ? 0 : value;
}

function _norm(text) {
  return String(text ?? "").replace(/\[voice-mode:[^\]]*\]/g, "").replace(/\s+/g, " ").trim();
}

/** Same text, allowing for the server storing long messages cut short. */
function _sameText(a, b) {
  const left = _norm(a);
  const right = _norm(b);
  if (left === right) return true;
  if (Math.min(left.length, right.length) < PREFIX_LEN) return false;
  return left.slice(0, PREFIX_LEN) === right.slice(0, PREFIX_LEN);
}

/** Server saves an interrupted reply with a localized note after its partial body. */
function _stripInterruptedNote(text) {
  let value = String(text ?? "");
  const note = /\s*(?:[（(]\s*(?:中断されました|中断しました|Interrupted|중단됨)\s*[）)]|中断されました|中断しました|Interrupted|중단됨)\s*$/i;
  while (note.test(value)) value = value.replace(note, "");
  return value;
}

function _sameReplyText(a, b) {
  return _sameText(_stripInterruptedNote(a), _stripInterruptedNote(b));
}

function _role(message) {
  return message.role === "human" ? "user" : message.role;
}

/** A pushed notification and the history entry it turned into. */
function _sameNotification(live, stored) {
  if (stored.type !== "human_notify") return false;
  const text = _norm(String(live.text || "").replace(/\*\*/g, ""));
  const full = _norm([stored.subject, stored.content].filter(Boolean).join(" ").replace(/\*\*/g, ""));
  if (!text || !full) return false;
  return _sameText(text, full) || _sameText(text, String(stored.content || "").replace(/\*\*/g, ""));
}

/**
 * Newest server timestamp in a history state. Taken when a message is sent, it
 * separates that message from an older one with the same words, and it does not
 * depend on this device's clock.
 */
export function newestHistoryTs(historyState) {
  const sessions = historyState?.sessions || [];
  for (let i = sessions.length - 1; i >= 0; i -= 1) {
    const messages = sessions[i].messages || [];
    const ts = messages[messages.length - 1]?.ts;
    if (ts) return ts;
  }
  return "";
}

/**
 * Live messages that history does not hold yet, in order.
 * @param {Array} live - session.messages
 * @param {Array} sessions - historyState.sessions
 * @returns {Array}
 */
export function unsettledMessages(live, sessions) {
  if (!live?.length) return [];
  const stored = (sessions || []).flatMap(session => session.messages || []);
  if (!stored.length) return live;

  const claimed = new Set();
  const settled = new Set();
  let sentAt = -1; // stored index of the user message the next reply belongs to
  let lastSettledUser = -1;
  let steeredTurn = false;

  live.forEach((message, index) => {
    if (message.proactive) {
      if (stored.some(item => _sameNotification(message, item) || (item.role === "assistant" && _sameText(message.text, item.content)))) {
        settled.add(index);
      }
      return;
    }
    if (message.role === "user") {
      sentAt = -1;
      steeredTurn = Boolean(message.steered && message.ts);
      const floor = message.afterTs ? _ms(message.afterTs) : _ms(message.timestamp) - CLOCK_TOLERANCE_MS;
      const after = item => (message.afterTs ? _ms(item.ts) > floor : _ms(item.ts) >= floor);
      const candidate = accept => stored.findIndex((item, i) => (
        !claimed.has(i) && _role(item) === "user" && after(item) && accept(item)));
      // A steered message carries its own server timestamp, so claim it before
      // same-text fallbacks can attach it to an earlier message.
      let at = message.steered && message.ts
        ? stored.findIndex((item, i) => !claimed.has(i) && _role(item) === "user" && item.ts === message.ts)
        : -1;
      if (at < 0) at = candidate(item => _sameText(message.text, item.content));
      // The server may add file paths to a message with attachments.
      if (at < 0 && (message.files?.length || message.images?.length)) {
        const words = _norm(message.text);
        at = candidate(item => !words || _norm(item.content).includes(words));
      }
      if (at >= 0) {
        claimed.add(at);
        settled.add(index);
        sentAt = at;
        lastSettledUser = index;
      }
      return;
    }
    if (message.role !== "assistant" || message.streaming) return;
    let at = stored.findIndex((item, i) => {
      if (claimed.has(i) || item.role !== "assistant" || item.type) return false;
      if (sentAt >= 0) return i > sentAt;
      if (message.afterTs && _ms(item.ts) <= _ms(message.afterTs)) return false;
      const floor = _ms(message.timestamp) - CLOCK_TOLERANCE_MS;
      return _ms(item.ts) >= floor && _sameReplyText(message.text, item.content);
    });
    // A steered bubble sits above the in-progress reply, while history may
    // store the single reply before the steer. Match by reply text so the
    // live reply still settles instead of duplicating at the bottom.
    if (at < 0 && sentAt >= 0 && steeredTurn) {
      at = stored.findIndex((item, i) => (
        !claimed.has(i) && item.role === "assistant" && !item.type
        && _sameReplyText(message.text, item.content)));
    }
    if (at >= 0) {
      claimed.add(at);
      settled.add(index);
    } else if (sentAt >= 0) {
      // Its question may be forgotten before it is stored: an earlier reply with the
      // same words is still not this one.
      message.afterTs = stored[sentAt].ts;
    }
    sentAt = -1;
  });

  // An interrupted or failed reply is never stored. Drop it once a later message
  // has settled, so it does not end up below newer conversation.
  return live.filter((message, index) => (
    message.streaming || (!settled.has(index) && !(message.role === "assistant" && index < lastSettledUser))));
}
