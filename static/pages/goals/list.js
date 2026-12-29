// ── Goals: list rendering ───────────────────
import { escapeAttr, escapeHtml } from "../../modules/state.js";
import { t } from "/shared/i18n.js";
import {
  formatCount,
  groupGoals,
  groupLabel,
  statusLabel,
  timeText,
  usageToday,
  usageTokens,
  waitSummary,
} from "./logic.js";

function _statusClass(status) {
  return String(status || "unknown").replace(/[^a-zA-Z0-9_-]/g, "-");
}

function _goalHref(goal) {
  return `#/goals/${encodeURIComponent(goal.anima || "")}/${encodeURIComponent(goal.id || "")}`;
}

export function goalCardHtml(goal, now = Date.now()) {
  const title = goal.title || t("goals.untitled");
  const status = statusLabel(goal.status, t);
  const waits = waitSummary(goal);
  const nextWake = goal.next_wake_at
    ? timeText(goal.next_wake_at, now, t)
    : t("goals.no_next_wake");
  const questions = Number(goal.questions) > 0 ? Number(goal.questions) : 0;
  const today = usageToday(goal, now);
  const turns = today ? today.turns : 0;
  const tokens = usageTokens(today);
  const queued = goal.queued === true
    ? `<span class="goals-badge goals-badge--queued">${escapeHtml(t("goals.queued"))}</span>`
    : "";
  const href = escapeAttr(_goalHref(goal));
  const questionFact = questions > 0
    ? `<div class="goals-card-fact">
          <dt>${escapeHtml(t("goals.questions_label"))}</dt>
          <dd class="goals-card-questions">${escapeHtml(String(questions))}</dd>
        </div>`
    : "";

  return `<li class="goals-card" data-goal-id="${escapeAttr(goal.id || "")}" data-goal-anima="${escapeAttr(goal.anima || "")}">
    <a class="goals-card-link" href="${href}">
      <div class="goals-card-head">
        <h3 class="goals-card-title">${escapeHtml(title)}</h3>
        <span class="goals-status goals-status--${escapeAttr(_statusClass(goal.status))}">${escapeHtml(status)}</span>
        ${queued}
      </div>
      <div class="goals-card-owner">${escapeHtml(t("goals.owner_label", { name: goal.anima || "" }))}</div>
      <dl class="goals-card-facts">
        <div class="goals-card-fact">
          <dt>${escapeHtml(t(goal.status === "review" ? "goals.summary_title" : "goals.waits_for_label"))}</dt>
          <dd>${escapeHtml(waits || t("goals.wait_none"))}</dd>
        </div>
        <div class="goals-card-fact">
          <dt>${escapeHtml(t("goals.next_wake_label"))}</dt>
          <dd>${escapeHtml(nextWake)}</dd>
        </div>
        ${questionFact}
        <div class="goals-card-fact">
          <dt>${escapeHtml(t("goals.today_label"))}</dt>
          <dd>${escapeHtml(t("goals.today_stats", { turns: formatCount(turns), tokens: formatCount(tokens) }))}</dd>
        </div>
      </dl>
    </a>
  </li>`;
}

function _groupHtml(group, now) {
  const key = group.key;
  const open = key === "closed" ? "" : " open";
  const cards = group.goals.map((goal) => goalCardHtml(goal, now)).join("");
  return `<section class="goals-group" data-goals-group="${escapeAttr(key)}">
    <details class="goals-group-details"${open}>
      <summary class="goals-group-summary">
        <span class="goals-group-name">${escapeHtml(groupLabel(key, t))}</span>
        <span class="goals-group-count">${escapeHtml(String(group.goals.length))}</span>
      </summary>
      <ul class="goals-cards">${cards}</ul>
    </details>
  </section>`;
}

export function renderListHtml(data, now = Date.now()) {
  const goals = Array.isArray(data?.goals) ? data.goals : [];
  const owners = Array.isArray(data?.owners) ? data.owners : [];
  const groups = groupGoals(goals).filter((group) => group.goals.length);
  const header = `<div class="goals-header">
    <div class="goals-header-text">
      <h1 class="goals-title">${escapeHtml(t("goals.title"))}</h1>
      <p class="goals-subtitle">${escapeHtml(t("goals.subtitle"))}</p>
    </div>
    <button type="button" class="goals-btn goals-btn--primary" data-goals-new${owners.length ? "" : " disabled"}>${escapeHtml(t("goals.new"))}</button>
  </div>
  ${owners.length ? "" : `<p class="goals-note">${escapeHtml(t("goals.no_owners"))}</p>`}`;

  if (!goals.length) {
    return `${header}
    <div class="goals-empty-state">
      <h2 class="goals-empty-title">${escapeHtml(t("goals.empty_title"))}</h2>
      <p class="goals-empty-body">${escapeHtml(t("goals.empty_body"))}</p>
    </div>`;
  }

  return `${header}
  <div class="goals-list">${groups.map((group) => _groupHtml(group, now)).join("")}</div>`;
}

export function disabledHtml() {
  return `<div class="goals-empty-state goals-empty-state--disabled">
    <h1 class="goals-empty-title">${escapeHtml(t("goals.disabled_title"))}</h1>
    <p class="goals-empty-body">${escapeHtml(t("goals.disabled_body"))}</p>
  </div>`;
}

export function loadingHtml() {
  return `<div class="goals-loading">${escapeHtml(t("goals.loading"))}</div>`;
}

export function errorHtml(message) {
  return `<div class="goals-empty-state">
    <h1 class="goals-empty-title">${escapeHtml(t("goals.load_failed"))}</h1>
    <p class="goals-empty-body">${escapeHtml(message || "")}</p>
    <button type="button" class="goals-btn" data-goals-retry>${escapeHtml(t("goals.retry"))}</button>
  </div>`;
}

export function createDialogHtml(owners) {
  const options = (Array.isArray(owners) ? owners : []).map((name) =>
    `<option value="${escapeAttr(name)}">${escapeHtml(name)}</option>`).join("");
  return `<form class="goals-modal-form" data-goals-create-form>
    <div class="goals-modal-head">
      <h2 class="goals-modal-title">${escapeHtml(t("goals.create_title"))}</h2>
      <button type="button" class="goals-modal-close" data-goals-modal-close aria-label="${escapeAttr(t("common.aria_close"))}">&times;</button>
    </div>
    <div class="goals-modal-body">
      <label class="goals-field">
        <span>${escapeHtml(t("goals.field_owner"))}</span>
        <select name="anima" required>${options}</select>
      </label>
      <label class="goals-field">
        <span>${escapeHtml(t("goals.field_title"))}</span>
        <input name="title" type="text" required autocomplete="off">
      </label>
      <label class="goals-field">
        <span>${escapeHtml(t("goals.field_objective"))}</span>
        <textarea name="objective" rows="5" required></textarea>
      </label>
      <label class="goals-field">
        <span>${escapeHtml(t("goals.field_done_when"))} <small class="goals-field-hint">${escapeHtml(t("goals.field_done_when_hint"))}</small></span>
        <textarea name="done_when" rows="3"></textarea>
      </label>
      <p class="goals-modal-error" data-goals-modal-error role="alert" hidden></p>
    </div>
    <div class="goals-modal-foot">
      <button type="button" class="goals-btn" data-goals-modal-cancel>${escapeHtml(t("goals.cancel"))}</button>
      <button type="submit" class="goals-btn goals-btn--primary" data-goals-modal-submit>${escapeHtml(t("goals.create_submit"))}</button>
    </div>
  </form>`;
}
