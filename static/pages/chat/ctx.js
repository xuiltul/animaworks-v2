// ── Chat Context Factory ──────────────────────
import { t } from "/shared/i18n.js";
import { api } from "../../modules/api.js";
import { state as appState, escapeHtml, renderMarkdown, renderSafeMarkdown, timeStr, smartTimestamp } from "../../modules/state.js";
import { streamChat, fetchActiveStream, fetchStreamProgress } from "../../shared/chat-stream.js";
import { createLogger } from "../../shared/logger.js";
import { createImageInput, initLightbox, renderChatFiles, renderChatImages } from "../../shared/image-input.js";
import { initFileViewer } from "../../shared/file-viewer.js";
import { initVoiceUI, updateVoiceUIAnima } from "../../modules/voice-ui.js";
import { getIcon, getDisplaySummary } from "../../shared/activity-types.js";
import {
  getDraftKey as _getDraftKey, saveDraft as _saveDraft, loadDraft as _loadDraft, clearDraft as _clearDraft,
} from "../../shared/chat/draft.js";
import {
  threadTimeValue, defaultThreadLabel as _defaultThreadLabel,
  mergeThreadsFromSessions as _mergeThreads,
  autoArchiveStaleThreads,
} from "../../shared/chat/thread-logic.js";
import { ChatSessionManager } from "../../shared/chat/session-manager.js";
import { recall, remember, rememberedAt } from "../../modules/local-store.js";

const logger = createLogger("chat-page");

export const CONSTANTS = Object.freeze({
  HISTORY_PAGE_SIZE: 50,
  TOOL_RESULT_TRUNCATE: 500,
  THREAD_VISIBLE_NON_DEFAULT: 5,
  CHAT_POLL_INTERVAL_MS: 5000,
  // Fail-safe: once a stream has been "in progress" this long, history polling
  // ignores the streaming guard so a stuck SSE read cannot freeze the chat view.
  STREAMING_GUARD_MAX_MS: 120000,
});

const feedKey = (anima, threadId) => `feed|${anima}|${threadId}`;

/** The newest page of a conversation as this device last saw it, or null. */
export const recallFeed = (anima, threadId) => recall(feedKey(anima, threadId));

export const feedKeptAt = (anima, threadId) => rememberedAt(feedKey(anima, threadId));

export function createChatContext() {
  const mgr = ChatSessionManager.getInstance();
  const fetchChatFeedHistory = async (animaName, limit, before, threadId) => {
    let url = `/api/animas/${encodeURIComponent(animaName)}/conversation/feed?min_user_items=10`;
    if (before) url += `&before=${encodeURIComponent(before)}`;
    url += `&thread_id=${encodeURIComponent(threadId)}`;
    if (threadId !== "default") url += `&strict_thread=1`;
    const data = await api(url);
    if (!before && Array.isArray(data?.items)) void remember(feedKey(animaName, threadId), data);
    return data;
  };
  const interrupt = (anima, thread) => api(
    `/api/animas/${encodeURIComponent(anima)}/interrupt?thread_id=${encodeURIComponent(thread)}`,
    { method: "POST" },
  );
  const steer = (anima, thread, message, images = []) => api(
    `/api/animas/${encodeURIComponent(anima)}/chat/steer`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ thread_id: thread, message, images }),
    },
  );
  const rewind = async (anima, thread, ts, text) => {
    const res = await api(`/api/animas/${encodeURIComponent(anima)}/chat/rewind`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ thread_id: thread, ts, text }),
      rawResponse: true,
      acceptedStatuses: [404, 409],
    });
    const data = await res.json().catch(() => ({}));
    if (res.ok) return { status: "ok", removed: data.removed ?? 0 };
    const code = data.code || (res.status === 404 ? "not_found" : res.status === 409 ? "busy" : "network");
    const err = new Error(data.error || code);
    err.code = code;
    err.status = res.status;
    throw err;
  };
  mgr.configure({
    streamChat, fetchActiveStream, fetchStreamProgress,
    getUser: () => document.getElementById("currentUserLabel")?.textContent || localStorage.getItem("animaworks_user") || "human",
    fetchHistory: fetchChatFeedHistory,
    interrupt, steer, rewind,
  });

  const state = {
    container: null,
    // Demo mode is detected once at dashboard start (modules/app.js).
    get demoMode() { return appState.demoMode === true; },
    animas: [],
    fetchChatFeedHistory,
    interrupt,
    steer,
    rewind,
    users: [],
    selectedAnima: null,
    animaDetail: null,
    animaDetailLoadedFor: null,
    animaSummary: null,
    animaTabs: [],
    intervals: [],
    boundListeners: [],
    chatObserver: null,
    selectedThreadId: "default",
    threads: {},
    activeThreadByAnima: {},
    animaLastAccess: {},
    imageInputManager: null,
    bustupUrl: null,
    replyTarget: null,
    chatUiStateSaveTimer: null,
    // Until the server's tab state has been read, saving ours would overwrite it.
    uiStateKnown: false,
    uiStateDirty: false,
    animaTabAvatarUrls: {},
    animaTabAvatarLoading: {},
    chatPollingInFlight: false,
    firstMeetingRequested: new Set(),
    firstMeetingResponses: new Map(),
    firstMeetingFailed: new Set(),
    paneIdx: 0,
    modelByThread: {},
    effortByThread: {},
    /** @type {ChatSessionManager} */
    manager: mgr,
  };

  const deps = {
    t, api, escapeHtml, renderMarkdown, renderSafeMarkdown, timeStr, smartTimestamp,
    streamChat, fetchActiveStream, fetchStreamProgress,
    logger,
    createImageInput, initLightbox, initFileViewer, renderChatFiles, renderChatImages,
    initVoiceUI, updateVoiceUIAnima,
    getIcon, getDisplaySummary,
  };

  function $(id) {
    return state.container?.querySelector(`[data-chat-id="${id}"]`) ?? null;
  }

  function $root(id) {
    return state.rootContainer?.querySelector(`[data-chat-id="${id}"]`) ?? null;
  }

  return { state, deps, controllers: {}, $, $root };
}

export function chatInputMaxHeight() {
  return window.matchMedia("(max-width: 768px)").matches ? 140 : 260;
}

// ── Draft Persistence (delegates to shared/chat/draft.js) ──
export function getDraftKey(animaName, threadId) {
  const user = localStorage.getItem("animaworks_user") || "guest";
  return _getDraftKey("dashboard-chat", user, animaName, threadId);
}

export function saveDraft(animaName, text, threadId) {
  if (!animaName) return;
  _saveDraft(getDraftKey(animaName, threadId), text || "");
}

export function loadDraft(animaName, threadId) {
  if (!animaName) return "";
  return _loadDraft(getDraftKey(animaName, threadId));
}

export function clearDraft(animaName, threadId) {
  if (!animaName) return;
  _clearDraft(getDraftKey(animaName, threadId));
}

// ── Tab / Thread Helpers ──
function getTabEntry(ctx, animaName) {
  return ctx.state.animaTabs.find(tab => tab.name === animaName) || null;
}

export function isTabOpen(ctx, animaName) {
  return Boolean(getTabEntry(ctx, animaName));
}

export function setThreadUnread(ctx, animaName, threadId, unread) {
  const list = ctx.state.threads[animaName];
  if (!Array.isArray(list)) return;
  const item = list.find(th => th.id === threadId);
  if (item) item.unread = Boolean(unread);
}

export { threadTimeValue };

export function defaultThreadLabel(threadId, lastTs = "") {
  return _defaultThreadLabel(threadId, lastTs, smartTimestamp);
}

export function refreshAnimaUnread(ctx, animaName) {
  const tab = getTabEntry(ctx, animaName);
  if (!tab) return;
  const list = ctx.state.threads[animaName] || [];
  tab.unreadStar = list.some(th => th.unread);
}

export function clearUnreadForActiveThread(ctx, animaName, threadId) {
  setThreadUnread(ctx, animaName, threadId, false);
  refreshAnimaUnread(ctx, animaName);
}

function isBusinessTheme() {
  return document.body.classList.contains("mode-realistic");
}

export function mergeThreadsFromSessions(ctx, animaName, sessionsData) {
  if (!animaName || !sessionsData) return;
  const existing = ctx.state.threads[animaName] || [{ id: "default", label: ctx.deps.t("thread.default_label"), unread: false }];
  const merged = _mergeThreads(existing, sessionsData, { timeStr: smartTimestamp });
  const activeThreadId = ctx.state.selectedAnima === animaName
    ? ctx.state.selectedThreadId
    : (ctx.state.activeThreadByAnima[animaName] || "default");
  const { list, changed } = autoArchiveStaleThreads(merged, {
    activeThreadId,
    openThreadIds: ctx.state.paneHost?.getOpenThreadIds?.(animaName),
  });
  ctx.state.threads[animaName] = list;
  if (changed) scheduleSaveChatUiState(ctx);
}

// ── Chat UI State Persistence ──
function serializeChatUiState(ctx) {
  const { animaTabs, threads, activeThreadByAnima, selectedAnima, animaLastAccess } = ctx.state;
  const threadState = {};
  for (const tab of animaTabs) {
    const name = tab.name;
    const list = threads[name] || [{ id: "default", label: ctx.deps.t("thread.default_label"), unread: false }];
    threadState[name] = {
      active_thread_id: activeThreadByAnima[name] || "default",
      threads: list.map(th => {
        const o = { id: th.id, label: th.label, unread: Boolean(th.unread) };
        if (th.archived) o.archived = true;
        const m = ctx.state.modelByThread[`${name}|${th.id}`];
        if (m) o.model = m;
        const effort = ctx.state.effortByThread[`${name}|${th.id}`];
        if (effort) o.effort = effort;
        return o;
      }),
    };
  }
  return {
    version: 1,
    active_anima: selectedAnima,
    anima_tabs: animaTabs.map(tab => ({ name: tab.name, unread_star: Boolean(tab.unreadStar) })),
    anima_last_access: { ...animaLastAccess },
    thread_state: threadState,
  };
}

async function saveChatUiStateNow(ctx) {
  try {
    await ctx.deps.api("/api/chat/ui-state", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ state: serializeChatUiState(ctx) }),
    });
  } catch (err) {
    ctx.deps.logger.debug("Failed to persist chat ui state", err);
  }
}

export function scheduleSaveChatUiState(ctx) {
  if (ctx.state.embedded) return;
  if (!ctx.state.uiStateKnown) { ctx.state.uiStateDirty = true; return; }
  if (ctx.state.chatUiStateSaveTimer) clearTimeout(ctx.state.chatUiStateSaveTimer);
  ctx.state.chatUiStateSaveTimer = setTimeout(() => {
    ctx.state.chatUiStateSaveTimer = null;
    saveChatUiStateNow(ctx);
  }, 300);
}

export async function fetchChatUiState(ctx) {
  const data = await ctx.deps.api("/api/chat/ui-state");
  return data?.state || null;
}

/** The server's tab state is in place: saves may go out again. */
export function markUiStateKnown(ctx) {
  ctx.state.uiStateKnown = true;
  if (!ctx.state.uiStateDirty) return;
  ctx.state.uiStateDirty = false;
  scheduleSaveChatUiState(ctx);
}

// ── Per-Thread Model Selection ──
export function modelKey(anima, threadId) {
  return `${anima}|${threadId}`;
}

/**
 * Align the model popover and its button with what is stored for the current
 * anima/thread. Call after anima/thread switching; never resets the selection.
 */
export function syncModelSelect(ctx) {
  const select = ctx.$("chatPageModel");
  if (!select) return;
  const { selectedAnima, selectedThreadId, modelByThread, animas } = ctx.state;
  const own = animas?.find((a) => a.name === selectedAnima)?.model;
  select.options[0].textContent = own ? `${t("chat.model_default")} (${own})` : t("chat.model_default");
  const picked = selectedAnima ? modelByThread[modelKey(selectedAnima, selectedThreadId)] || "" : "";
  select.value = picked;
  syncEffortSelect(ctx);

  const effort = ctx.$("chatPageEffort");
  const btn = ctx.$("chatModelBtn");
  btn.classList.toggle("is-set", Boolean(picked || effort.value));
  btn.title = `${t("chat.model_label")}: ${picked || select.options[0].textContent}\n`
    + `${t("chat.effort_selector")}: ${effort.selectedOptions[0]?.textContent || ""}`;
}

export const EFFORTS = ["low", "medium", "high", "xhigh", "max"];

/** Only the Claude and Codex engines take an effort. An unknown model counts as able. */
export function supportsEffort(model) {
  if (!model) return true;
  if (/haiku/i.test(model)) return false;
  return /^(s:|c:|claude-|codex\/)/.test(model);
}

/** The effort to send with the next message, or "" for the anima's own setting. */
export function threadEffort(state, anima, threadId) {
  const key = modelKey(anima, threadId);
  const model = state.modelByThread[key] || state.animas?.find((a) => a.name === anima)?.model;
  return supportsEffort(model) ? state.effortByThread[key] || "" : "";
}

/** Show the stored effort; gray the select out where the model has no such setting. */
function syncEffortSelect(ctx) {
  const select = ctx.$("chatPageEffort");
  if (!select) return;
  const { selectedAnima, selectedThreadId, modelByThread, animas } = ctx.state;
  const model = modelByThread[modelKey(selectedAnima, selectedThreadId)]
    || animas?.find((a) => a.name === selectedAnima)?.model;
  select.value = selectedAnima ? threadEffort(ctx.state, selectedAnima, selectedThreadId) : "";
  select.disabled = !supportsEffort(model);
  select.title = t(select.disabled ? "chat.effort_unsupported" : "chat.effort_selector");
}
