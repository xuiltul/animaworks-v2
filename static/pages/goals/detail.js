// ── Goals: detail rendering ─────────────────
import { escapeAttr, escapeHtml } from "../../modules/state.js";
import { t } from "/shared/i18n.js";
import {
  absoluteTime,
  allowedActions,
  evidenceItems,
  eventDetail,
  eventTypeLabel,
  formatCount,
  formatDuration,
  goalThreadId,
  isOverdue,
  messageBody,
  messageFrom,
  messageTime,
  sortedWaits,
  statusLabel,
  timeText,
  usageCache,
  usageLast7Days,
  waitWakeText,
} from "./logic.js";

function _statusClass(status) {
  return String(status || "unknown").replace(/[^a-zA-Z0-9_-]/g, "-");
}

function _conversationHref(goal) {
  const anima = encodeURIComponent(goal.anima || "");
  const thread = encodeURIComponent(goalThreadId(goal));
  const label = encodeURIComponent(goal.title || "");
  return `#/chat?anima=${anima}&thread=${thread}&label=${label}`;
}

function _editFormHtml(goal, draft) {
  const title = draft.title ?? goal.title ?? "";
  const objective = draft.objective ?? goal.objective ?? "";
  const doneWhen = draft.done_when ?? goal.done_when ?? "";
  return `<form class="goals-edit-form" data-goals-edit-form>
    <label class="goals-field">
      <span>${escapeHtml(t("goals.field_title"))}</span>
      <input name="title" type="text" value="${escapeAttr(title)}" required autocomplete="off">
    </label>
    <label class="goals-field">
      <span>${escapeHtml(t("goals.field_objective"))}</span>
      <textarea name="objective" rows="5" required>${escapeHtml(objective)}</textarea>
    </label>
    <label class="goals-field">
      <span>${escapeHtml(t("goals.field_done_when"))} <small class="goals-field-hint">${escapeHtml(t("goals.field_done_when_hint"))}</small></span>
      <textarea name="done_when" rows="3">${escapeHtml(doneWhen)}</textarea>
    </label>
    <div class="goals-edit-actions">
      <button type="button" class="goals-btn" data-goals-edit-cancel>${escapeHtml(t("goals.cancel"))}</button>
      <button type="submit" class="goals-btn goals-btn--primary" data-goals-edit-submit>${escapeHtml(t("goals.save"))}</button>
    </div>
  </form>`;
}

/** The server writes codes for its own reasons; people and animas write sentences. */
function _reasonText(reason) {
  const key = `goals.reason_${reason}`;
  const text = /^[a-z_]+$/.test(reason) ? t(key) : key;
  return text === key ? reason : text;
}

function _waitHtml(wait, now, goal) {
  const overdue = isOverdue(wait.due_at, now);
  const dueAbsolute = wait.due_at ? absoluteTime(wait.due_at) : "";
  const dueText = wait.due_at
    ? `<span class="goals-wait-due" title="${escapeAttr(dueAbsolute)}">${escapeHtml(t("goals.wait_due", { time: timeText(wait.due_at, now, t) }))}</span>`
    : "";
  const whoText = wait.who
    ? `<span class="goals-wait-who">${escapeHtml(t("goals.wait_who", { name: wait.who }))}</span>`
    : "";
  const wakeText = wait.wake?.type && wait.wake.type !== "none"
    ? `<span class="goals-wait-wake">${escapeHtml(t("goals.wait_wake", { text: waitWakeText(wait, t, now) }))}</span>`
    : "";
  const onDueText = wait.on_due
    ? `<span class="goals-wait-on-due">${escapeHtml(t("goals.wait_on_due", { text: wait.on_due }))}</span>`
    : "";
  const classes = ["goals-wait"];
  if (wait.for_human) classes.push("goals-wait--question");
  if (overdue) classes.push("goals-wait--overdue");
  return `<li class="${classes.join(" ")}">
    <div class="goals-wait-head">
      <span class="goals-wait-what">${escapeHtml(wait.what || "")}</span>
      ${wait.for_human ? `<span class="goals-badge goals-badge--question">${escapeHtml(t("goals.question_for_human"))}</span>` : ""}
      ${overdue ? `<span class="goals-badge goals-badge--overdue">${escapeHtml(t("goals.overdue"))}</span>` : ""}
    </div>
    <div class="goals-wait-meta">${whoText}${dueText}${wakeText}${onDueText}</div>
    ${wait.for_human ? `<a class="goals-btn goals-wait-answer" href="${escapeAttr(_conversationHref(goal))}">${escapeHtml(t("goals.answer"))}</a>` : ""}
  </li>`;
}

function _usageHtml(goal, now) {
  const rows = usageLast7Days(goal.usage, now);
  const head = `<thead><tr>
    <th>${escapeHtml(t("goals.usage_date"))}</th>
    <th>${escapeHtml(t("goals.usage_turns"))}</th>
    <th>${escapeHtml(t("goals.usage_input"))}</th>
    <th>${escapeHtml(t("goals.usage_output"))}</th>
    <th>${escapeHtml(t("goals.usage_cache"))}</th>
    <th>${escapeHtml(t("goals.usage_time"))}</th>
  </tr></thead>`;
  const body = rows.map((row) => `<tr>
    <td>${escapeHtml(row.date)}</td>
    <td>${escapeHtml(formatCount(row.turns))}</td>
    <td>${escapeHtml(formatCount(row.input_tokens))}</td>
    <td>${escapeHtml(formatCount(row.output_tokens))}</td>
    <td>${escapeHtml(formatCount(usageCache(row)))}</td>
    <td>${escapeHtml(formatDuration(row.duration_ms, t))}</td>
  </tr>`).join("");
  return `<div class="goals-table-wrap">
    <table class="goals-usage-table">${head}<tbody>${body}</tbody></table>
  </div>`;
}

function _messagesHtml(messages, now) {
  if (!messages.length) {
    return `<p class="goals-empty">${escapeHtml(t("goals.no_messages"))}</p>`;
  }
  const rows = messages.map((message) => {
    const from = messageFrom(message);
    const body = messageBody(message);
    const timestamp = messageTime(message);
    return `<li class="goals-message">
      <div class="goals-message-meta">
        ${from ? `<span class="goals-message-from">${escapeHtml(t("goals.message_from", { name: from }))}</span>` : ""}
        ${timestamp ? `<span class="goals-message-time" title="${escapeAttr(absoluteTime(timestamp))}">${escapeHtml(timeText(timestamp, now, t))}</span>` : ""}
        ${message?.for_human ? `<span class="goals-badge goals-badge--question">${escapeHtml(t("goals.question_for_human"))}</span>` : ""}
      </div>
      ${body ? `<p class="goals-message-text">${escapeHtml(body)}</p>` : ""}
    </li>`;
  }).join("");
  return `<ul class="goals-messages">${rows}</ul>`;
}

function _eventsHtml(events, now) {
  if (!events.length) {
    return `<p class="goals-empty">${escapeHtml(t("goals.no_events"))}</p>`;
  }
  const rows = events.map((event) => {
    const type = eventTypeLabel(event?.type, t);
    const timestamp = event?.ts;
    const actor = event?.actor;
    const detail = eventDetail(event);
    return `<li class="goals-event" data-goal-event-type="${escapeAttr(event?.type || "")}">
      <div class="goals-event-meta">
        <span class="goals-event-type">${escapeHtml(type)}</span>
        ${timestamp ? `<span class="goals-event-time" title="${escapeAttr(absoluteTime(timestamp))}">${escapeHtml(timeText(timestamp, now, t))}</span>` : ""}
        ${actor ? `<span class="goals-event-actor">${escapeHtml(t("goals.event_actor", { actor: String(actor) }))}</span>` : ""}
      </div>
      ${detail ? `<p class="goals-event-detail">${escapeHtml(detail)}</p>` : ""}
    </li>`;
  }).join("");
  return `<ul class="goals-events">${rows}</ul>`;
}

export function renderDetailHtml(detail, options = {}) {
  const goal = detail?.goal || {};
  const events = Array.isArray(detail?.events) ? detail.events : [];
  const messages = Array.isArray(detail?.messages) ? detail.messages : [];
  const now = options.now ?? Date.now();
  const draft = options.editDraft;
  const editing = Boolean(draft?.open);
  const title = goal.title || t("goals.untitled");
  const status = statusLabel(goal.status, t);
  const actions = allowedActions(goal).map((action) =>
    `<button type="button" class="goals-btn goals-btn--action goals-btn--${escapeAttr(action)}" data-goals-action="${escapeAttr(action)}">${escapeHtml(t(`goals.action_${action}`))}</button>`).join("");
  const queued = goal.queued === true
    ? `<span class="goals-badge goals-badge--queued">${escapeHtml(t("goals.queued"))}</span>`
    : "";
  const waits = sortedWaits(goal.waits);
  const evidence = evidenceItems(goal.evidence);
  const objectiveSection = editing
    ? _editFormHtml(goal, draft)
    : `<div class="goals-section-head">
        <h2 class="goals-section-title">${escapeHtml(t("goals.objective_section"))}</h2>
        <button type="button" class="goals-btn" data-goals-edit>${escapeHtml(t("goals.edit"))}</button>
      </div>
      <p class="goals-text">${escapeHtml(goal.objective || t("goals.no_objective"))}</p>
      <h3 class="goals-subhead">${escapeHtml(t("goals.done_when_section"))}</h3>
      <p class="goals-text">${escapeHtml(goal.done_when || t("goals.no_done_when"))}</p>`;

  return `<div class="goals-detail" data-goals-detail-anima="${escapeAttr(goal.anima || "")}" data-goals-detail-id="${escapeAttr(goal.id || "")}">
    <div class="goals-detail-nav">
      <a class="goals-back-link" href="#/goals">${escapeHtml(t("goals.back"))}</a>
      <a class="goals-chat-link" href="${escapeAttr(_conversationHref(goal))}">${escapeHtml(t("goals.open_conversation"))}</a>
    </div>
    <header class="goals-detail-header">
      <div class="goals-detail-title-row">
        <h1 class="goals-detail-title">${escapeHtml(title)}</h1>
        <span class="goals-status goals-status--${escapeAttr(_statusClass(goal.status))}">${escapeHtml(status)}</span>
        ${queued}
      </div>
      <div class="goals-detail-meta">
        <span>${escapeHtml(t("goals.owner_label", { name: goal.anima || "" }))}</span>
        ${goal.status_reason ? `<span class="goals-status-reason">${escapeHtml(t("goals.reason_label"))}: ${escapeHtml(_reasonText(goal.status_reason))}</span>` : ""}
      </div>
      ${actions ? `<div class="goals-detail-actions">${actions}</div>` : ""}
    </header>

    <section class="goals-section goals-section--objective">
      ${objectiveSection}
    </section>

    <section class="goals-section goals-section--waits">
      <div class="goals-section-head">
        <h2 class="goals-section-title">${escapeHtml(t("goals.waits_title"))}</h2>
      </div>
      ${waits.length
        ? `<ul class="goals-waits">${waits.map((wait) => _waitHtml(wait, now, goal)).join("")}</ul>`
        : `<p class="goals-empty">${escapeHtml(t("goals.no_waits"))}</p>`}
    </section>

    <section class="goals-section goals-section--result">
      <div class="goals-section-head">
        <h2 class="goals-section-title">${escapeHtml(t("goals.summary_title"))}</h2>
      </div>
      <p class="goals-text goals-summary">${escapeHtml(goal.last_summary || t("goals.no_summary"))}</p>
      <h3 class="goals-subhead">${escapeHtml(t("goals.evidence_title"))}</h3>
      ${evidence.length
        ? `<ul class="goals-evidence">${evidence.map((item) => `<li>${item.url
          ? `<a href="${escapeAttr(item.url)}" target="_blank" rel="noopener noreferrer">${escapeHtml(item.text)}</a>`
          : escapeHtml(item.text)}</li>`).join("")}</ul>`
        : `<p class="goals-empty">${escapeHtml(t("goals.no_evidence"))}</p>`}
    </section>

    <section class="goals-section goals-section--usage">
      <div class="goals-section-head">
        <h2 class="goals-section-title">${escapeHtml(t("goals.usage_title"))}</h2>
      </div>
      ${_usageHtml(goal, now)}
    </section>

    <section class="goals-section goals-section--messages">
      <div class="goals-section-head">
        <h2 class="goals-section-title">${escapeHtml(t("goals.messages_title"))}</h2>
      </div>
      ${_messagesHtml(messages, now)}
    </section>

    <section class="goals-section goals-section--events">
      <div class="goals-section-head">
        <h2 class="goals-section-title">${escapeHtml(t("goals.events_title"))}</h2>
      </div>
      ${_eventsHtml(events, now)}
    </section>
  </div>`;
}

export function closeConfirmHtml(goal) {
  const title = goal?.title || t("goals.untitled");
  return `<div class="goals-modal-head">
      <h2 class="goals-modal-title" id="goalsCloseTitle">${escapeHtml(t("goals.confirm_close_title"))}</h2>
      <button type="button" class="goals-modal-close" data-goals-modal-close aria-label="${escapeAttr(t("common.aria_close"))}">&times;</button>
    </div>
    <div class="goals-modal-body">
      <p class="goals-modal-text">${escapeHtml(t("goals.confirm_close_body", { title }))}</p>
      <p class="goals-modal-error" data-goals-modal-error role="alert" hidden></p>
    </div>
    <div class="goals-modal-foot">
      <button type="button" class="goals-btn" data-goals-modal-cancel>${escapeHtml(t("goals.cancel"))}</button>
      <button type="button" class="goals-btn goals-btn--danger" data-goals-confirm-close>${escapeHtml(t("goals.confirm_close_yes"))}</button>
    </div>`;
}

export function sendBackHtml(goal) {
  const title = goal?.title || t("goals.untitled");
  return `<form class="goals-modal-form" data-goals-send-back-form>
    <div class="goals-modal-head">
      <h2 class="goals-modal-title">${escapeHtml(t("goals.send_back_title"))}</h2>
      <button type="button" class="goals-modal-close" data-goals-modal-close aria-label="${escapeAttr(t("common.aria_close"))}">&times;</button>
    </div>
    <div class="goals-modal-body">
      <p class="goals-modal-text">${escapeHtml(t("goals.send_back_hint", { title }))}</p>
      <label class="goals-field">
        <span>${escapeHtml(t("goals.action_note"))}</span>
        <textarea name="note" rows="3"></textarea>
      </label>
      <p class="goals-modal-error" data-goals-modal-error role="alert" hidden></p>
    </div>
    <div class="goals-modal-foot">
      <button type="button" class="goals-btn" data-goals-modal-cancel>${escapeHtml(t("goals.cancel"))}</button>
      <button type="submit" class="goals-btn goals-btn--primary" data-goals-modal-submit>${escapeHtml(t("goals.action_send_back"))}</button>
    </div>
  </form>`;
}
