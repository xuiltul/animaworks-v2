// ── Goals page assembly ──────────────────────
// List (#/goals) and detail (#/goals/<anima>/<id>) views, actions, live
// updates and the in-page create / confirm / send-back dialogs.
import { api } from "../../modules/api.js";
import { onLineBack } from "../../modules/net-status.js";
import { onEvent } from "../../modules/websocket.js";
import { t } from "/shared/i18n.js";
import {
  closeConfirmHtml,
  renderDetailHtml,
  sendBackHtml,
} from "./detail.js";
import {
  createDialogHtml,
  disabledHtml,
  errorHtml,
  loadingHtml,
  renderListHtml,
} from "./list.js";

const LIVE_DEBOUNCE_MS = 450;
const REFRESH_MS = 60_000;
const FEEDBACK_HIDE_MS = 5_000;

function parseTarget(subPath) {
  const parts = String(subPath || "").split("/").filter(Boolean);
  if (parts.length < 2) return null;
  return { anima: parts[0], id: parts[1] };
}

function normalizeDetail(response) {
  const goal = response?.goal || {};
  return {
    goal,
    events: Array.isArray(response?.events) ? response.events : [],
    messages: Array.isArray(response?.messages) ? response.messages : [],
  };
}

export function createGoalsPage(container, options = {}) {
  const abort = new AbortController();
  const signal = abort.signal;
  const target = parseTarget(options.subPath);
  let destroyed = false;
  let modal = null;
  let listData = null;
  let detail = null;
  let editDraft = null;
  let disabled = false;
  let error = null;
  let loadSeq = 0;
  let eventTimer = null;
  let feedbackTimer = null;
  let refreshTimer = null;
  const offEvent = onEvent("goal.updated", scheduleLiveRefresh);

  function dispatchChanged() {
    document.dispatchEvent(new CustomEvent("aw:goals-changed"));
  }

  function clearFeedback() {
    const el = container.querySelector("[data-goals-feedback]");
    if (!el) return;
    el.textContent = "";
    el.hidden = true;
    delete el.dataset.tone;
  }

  function showFeedback(message, tone = "") {
    const el = container.querySelector("[data-goals-feedback]");
    if (!el) return;
    el.textContent = message || "";
    el.hidden = !message;
    if (tone) el.dataset.tone = tone;
    else delete el.dataset.tone;
    if (feedbackTimer) clearTimeout(feedbackTimer);
    feedbackTimer = null;
    if (message && tone !== "error" && tone !== "warn") {
      feedbackTimer = setTimeout(() => {
        feedbackTimer = null;
        if (!destroyed) clearFeedback();
      }, FEEDBACK_HIDE_MS);
    }
  }

  function showModalError(message) {
    if (!modal) {
      showFeedback(message, "error");
      return;
    }
    const el = modal.querySelector("[data-goals-modal-error]");
    if (!el) {
      showFeedback(message, "error");
      return;
    }
    el.textContent = message || "";
    el.hidden = !message;
  }

  function closeModal() {
    if (!modal) return;
    modal.remove();
    modal = null;
  }

  function openModal(innerHtml) {
    closeModal();
    const root = container.querySelector("[data-goals-modal-root]");
    if (!root) return;
    const overlay = document.createElement("div");
    overlay.className = "goals-modal";
    const panel = document.createElement("div");
    panel.className = "goals-modal-panel";
    panel.setAttribute("role", "dialog");
    panel.setAttribute("aria-modal", "true");
    panel.innerHTML = innerHtml;
    overlay.appendChild(panel);
    overlay.addEventListener("click", (event) => {
      if (event.target === overlay) closeModal();
    });
    root.appendChild(overlay);
    modal = overlay;
  }

  function renderView() {
    const view = container.querySelector("[data-goals-view]");
    if (!view) return;
    if (disabled) {
      view.innerHTML = disabledHtml();
      return;
    }
    if (error) {
      view.innerHTML = errorHtml(error);
      return;
    }
    if (target) {
      view.innerHTML = detail ? renderDetailHtml(detail, { now: Date.now(), editDraft }) : loadingHtml();
      return;
    }
    view.innerHTML = listData ? renderListHtml(listData, Date.now()) : loadingHtml();
  }

  async function loadCurrent({ silent = false } = {}) {
    if (destroyed) return;
    const seq = ++loadSeq;
    if (!silent) {
      error = null;
      renderView();
    }
    try {
      if (target) {
        const response = await api(
          `/api/goals/${encodeURIComponent(target.anima)}/${encodeURIComponent(target.id)}`,
          { signal, logErrors: false },
        );
        if (destroyed || seq !== loadSeq) return;
        detail = normalizeDetail(response);
        disabled = false;
        error = null;
        renderView();
      } else {
        const response = await api("/api/goals", { signal, logErrors: false });
        if (destroyed || seq !== loadSeq) return;
        listData = response;
        disabled = response?.enabled === false;
        error = null;
        renderView();
      }
    } catch (err) {
      if (destroyed || seq !== loadSeq) return;
      const status = err?.status;
      if (!target && status === 404) {
        disabled = true;
        error = null;
        renderView();
        return;
      }
      if (silent && (target ? detail : listData)) return;
      error = target && status === 404 ? t("goals.not_found") : (err?.message || String(err));
      renderView();
    }
  }

  function scheduleLiveRefresh(eventData) {
    if (destroyed) return;
    if (target && eventData &&
      (String(eventData.anima || "") !== target.anima || String(eventData.id || "") !== target.id)) {
      return;
    }
    if (eventTimer) clearTimeout(eventTimer);
    eventTimer = setTimeout(() => {
      eventTimer = null;
      if (!destroyed) void loadCurrent({ silent: true });
    }, LIVE_DEBOUNCE_MS);
  }

  function openCreateModal() {
    const owners = Array.isArray(listData?.owners) ? listData.owners : [];
    if (!owners.length) return;
    openModal(createDialogHtml(owners));
  }

  async function handleCreateSubmit(form) {
    if (!form.reportValidity()) return;
    const fd = new FormData(form);
    const anima = String(fd.get("anima") || "").trim();
    const title = String(fd.get("title") || "");
    const objective = String(fd.get("objective") || "");
    const doneWhen = String(fd.get("done_when") || "");
    if (!anima || !title.trim() || !objective.trim()) {
      showModalError(t("goals.required_fields"));
      return;
    }
    const submit = form.querySelector("[data-goals-modal-submit]");
    if (submit) submit.disabled = true;
    try {
      const payload = { anima, title, objective };
      if (doneWhen.trim()) payload.done_when = doneWhen;
      const goal = await api("/api/goals", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
        signal,
      });
      if (destroyed) return;
      closeModal();
      dispatchChanged();
      if (goal?.id) {
        const owner = goal.anima || anima;
        window.location.hash = `#/goals/${encodeURIComponent(owner)}/${encodeURIComponent(goal.id)}`;
      } else {
        await loadCurrent({ silent: true });
      }
    } catch (err) {
      if (destroyed) return;
      showModalError(`${t("goals.create_failed")}: ${err?.message || ""}`);
      if (submit) submit.disabled = false;
    }
  }

  function startEdit() {
    const goal = detail?.goal;
    if (!goal) return;
    editDraft = {
      open: true,
      title: goal.title || "",
      objective: goal.objective || "",
      done_when: goal.done_when || "",
    };
    renderView();
  }

  async function handleEditSubmit(form) {
    if (!form.reportValidity()) return;
    const fd = new FormData(form);
    const title = String(fd.get("title") || "");
    const objective = String(fd.get("objective") || "");
    const doneWhen = String(fd.get("done_when") || "");
    if (!title.trim() || !objective.trim()) {
      showFeedback(t("goals.required_fields"), "error");
      return;
    }
    // Remember the typed text before the request so a 409 reload can keep it.
    editDraft = { open: true, title, objective, done_when: doneWhen };
    const goal = detail?.goal;
    if (!goal) return;
    const submit = form.querySelector("[data-goals-edit-submit]");
    if (submit) submit.disabled = true;
    try {
      const updated = await api(
        `/api/goals/${encodeURIComponent(goal.anima)}/${encodeURIComponent(goal.id)}`,
        {
          method: "PATCH",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            title,
            objective,
            done_when: doneWhen,
            revision: Number(goal.revision ?? 0),
          }),
          signal,
        },
      );
      if (destroyed) return;
      detail = { ...detail, goal: updated };
      editDraft = null;
      renderView();
      showFeedback(t("goals.edit_saved"), "ok");
      dispatchChanged();
    } catch (err) {
      if (destroyed) return;
      if (err?.status === 409) {
        await loadCurrent({ silent: true });
        if (destroyed) return;
        if (submit && submit.isConnected) submit.disabled = false;
        showFeedback(t("goals.edit_conflict"), "warn");
        return;
      }
      showFeedback(`${t("goals.edit_failed")}: ${err?.message || ""}`, "error");
      if (submit) submit.disabled = false;
    }
  }

  async function performAction(goal, action, note, opts = {}) {
    const { button = null, modal: modalEl = null } = opts;
    const payload = { action };
    const trimmed = String(note || "").trim();
    if (trimmed) payload.note = trimmed;
    if (button) button.disabled = true;
    try {
      const updated = await api(
        `/api/goals/${encodeURIComponent(goal.anima)}/${encodeURIComponent(goal.id)}/action`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(payload),
          signal,
        },
      );
      if (destroyed) return true;
      if (detail?.goal) detail = { ...detail, goal: updated };
      renderView();
      showFeedback(t("goals.action_done"), "ok");
      dispatchChanged();
      return true;
    } catch (err) {
      if (destroyed) return false;
      if (err?.status === 409) {
        await loadCurrent({ silent: true });
        if (destroyed) return false;
        if (button && button.isConnected) button.disabled = false;
        showFeedback(t("goals.action_conflict"), "warn");
        if (modalEl) closeModal();
      } else {
        const message = `${t("goals.action_failed")}: ${err?.message || ""}`;
        showFeedback(message, "error");
        showModalError(message);
        if (button) button.disabled = false;
      }
      return false;
    }
  }

  function handleActionClick(button) {
    const goal = detail?.goal;
    if (!goal) return;
    const action = button.dataset.goalsAction;
    if (action === "close") {
      openModal(closeConfirmHtml(goal));
      return;
    }
    if (action === "send_back") {
      openModal(sendBackHtml(goal));
      return;
    }
    void performAction(goal, action, "", { button });
  }

  async function handleConfirmClose(button) {
    const goal = detail?.goal;
    if (!goal) return;
    const ok = await performAction(goal, "close", "", { button, modal });
    if (ok) closeModal();
  }

  async function handleSendBackSubmit(form) {
    if (!form.reportValidity()) return;
    const goal = detail?.goal;
    if (!goal) return;
    const fd = new FormData(form);
    const note = String(fd.get("note") || "");
    const submit = form.querySelector("[data-goals-modal-submit]");
    const ok = await performAction(goal, "send_back", note, { button: submit, modal });
    if (ok) closeModal();
  }

  function bindEvents() {
    container.addEventListener("click", (event) => {
      const targetEl = event.target;
      if (!(targetEl instanceof Element)) return;
      if (targetEl.closest("[data-goals-modal-close], [data-goals-modal-cancel]")) {
        closeModal();
        return;
      }
      if (targetEl.closest("[data-goals-new]")) {
        openCreateModal();
        return;
      }
      if (targetEl.closest("[data-goals-retry]")) {
        void loadCurrent();
        return;
      }
      if (targetEl.closest("[data-goals-edit]")) {
        startEdit();
        return;
      }
      if (targetEl.closest("[data-goals-edit-cancel]")) {
        editDraft = null;
        renderView();
        return;
      }
      const actionBtn = targetEl.closest("[data-goals-action]");
      if (actionBtn) {
        event.preventDefault();
        handleActionClick(actionBtn);
        return;
      }
      const confirmBtn = targetEl.closest("[data-goals-confirm-close]");
      if (confirmBtn) {
        event.preventDefault();
        void handleConfirmClose(confirmBtn);
      }
    }, { signal });

    container.addEventListener("submit", (event) => {
      const form = event.target;
      if (!(form instanceof Element)) return;
      if (form.matches("[data-goals-create-form]")) {
        event.preventDefault();
        void handleCreateSubmit(form);
      } else if (form.matches("[data-goals-edit-form]")) {
        event.preventDefault();
        void handleEditSubmit(form);
      } else if (form.matches("[data-goals-send-back-form]")) {
        event.preventDefault();
        void handleSendBackSubmit(form);
      }
    }, { signal });

    container.addEventListener("input", (event) => {
      const input = event.target;
      if (!(input instanceof Element) || !editDraft?.open) return;
      if (!input.closest("[data-goals-edit-form]")) return;
      if (input.name === "title" || input.name === "objective" || input.name === "done_when") {
        editDraft[input.name] = input.value;
      }
    }, { signal });

    document.addEventListener("keydown", (event) => {
      if (event.key === "Escape" && modal) closeModal();
    }, { signal });

    document.addEventListener("visibilitychange", () => {
      if (!destroyed && document.visibilityState === "visible") {
        void loadCurrent({ silent: true });
      }
    }, { signal });
  }

  async function render() {
    container.innerHTML = `<div class="goals-page">
      <div class="goals-feedback" data-goals-feedback role="status" hidden></div>
      <div class="goals-view" data-goals-view></div>
      <div class="goals-modal-root" data-goals-modal-root></div>
    </div>`;
    bindEvents();
    onLineBack(container, () => void loadCurrent({ silent: true }));
    refreshTimer = setInterval(() => {
      if (!destroyed && document.visibilityState === "visible") {
        void loadCurrent({ silent: true });
      }
    }, REFRESH_MS);
    await loadCurrent();
  }

  function destroy() {
    destroyed = true;
    abort.abort();
    offEvent?.();
    if (eventTimer) clearTimeout(eventTimer);
    if (feedbackTimer) clearTimeout(feedbackTimer);
    if (refreshTimer) clearInterval(refreshTimer);
    eventTimer = null;
    feedbackTimer = null;
    refreshTimer = null;
    closeModal();
    container.innerHTML = "";
  }

  return { render, destroy };
}
