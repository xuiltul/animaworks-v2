// Per-pane reply target state and the ordinary-chat quote prefix.
export function getReplyTarget(state) {
  return state?.replyTarget || null;
}

export function setReplyTarget(state, target) {
  if (!state) return null;
  state.replyTarget = target && typeof target === "object" ? { ...target } : null;
  return state.replyTarget;
}

export function clearReplyTarget(state) {
  if (!state) return null;
  const target = state.replyTarget || null;
  state.replyTarget = null;
  return target;
}

/** Approval-style notifications (with a callback) are answered through the notification API. */
export function needsNotificationApi(target) {
  return target?.type === "notification" && Boolean(target.callbackId);
}

export function quoteReplyMessage(text, target) {
  if (!target || needsNotificationApi(target)) return String(text || "");
  const quoted = String(target.text || "").replace(/\s+/g, " ").trim().slice(0, 80);
  const name = String(target.name || "").replace(/[:\n]/g, " ").trim().slice(0, 30);
  if (!quoted) return String(text || "");
  return `> ${name ? `${name}: ` : ""}${quoted}\n\n${String(text || "")}`;
}

/** Normalised name and one-line quote for the composer's reply chip. */
export function replyChipContent(target, fallbackName = "", maxQuote = 80) {
  const name = String(target?.name || fallbackName || "")
    .replace(/[:\n]/g, " ")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, 30);
  const quote = String(target?.text || "")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, maxQuote);
  return { name, quote };
}

/** Inner markup of the sticky-note reply chip (name, quote, cancel button). */
export function renderReplyChipMarkup(t, escapeHtml, target = null, fallbackName = "") {
  const { name, quote } = replyChipContent(target, fallbackName);
  const cancelLabel = escapeHtml(t("chat.line.cancel_reply"));
  return `<svg class="chat-line-reply-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false">`
    + `<path d="M9 14 4 9l5-5"/><path d="M4 9h10.5a5.5 5.5 0 0 1 0 11H11"/></svg>`
    + `<span class="chat-line-reply-name" data-chat-id="chatReplyName">${escapeHtml(name)}</span>`
    + `<span class="chat-line-reply-quote" data-chat-id="chatReplyText">${escapeHtml(quote)}</span>`
    + `<button type="button" class="chat-line-reply-cancel" data-chat-id="chatReplyCancel"` +
      ` aria-label="${cancelLabel}" title="${cancelLabel}">×</button>`;
}

/**
 * Which chip action a textarea keydown should perform: "escape", "backspace"
 * or "" when the event belongs to the text/IME.
 */
export function replyRemovalKey(event, inputValue, hasChip) {
  if (!hasChip || !event) return "";
  if (event.isComposing || event.keyCode === 229) return "";
  if (event.key === "Escape") return "escape";
  if (event.key === "Backspace" && !String(inputValue || "")) return "backspace";
  return "";
}
