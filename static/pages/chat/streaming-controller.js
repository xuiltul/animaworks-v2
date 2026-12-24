// ── Streaming / Send / Queue Controller ────────
import {
  saveDraft, clearDraft, chatInputMaxHeight,
  scheduleSaveChatUiState, threadEffort, CONSTANTS,
} from "./ctx.js";
import { TextAnimator, stripThinkTags } from "../../shared/chat/render-utils.js";
import { clearReplyTarget, getReplyTarget, needsNotificationApi, quoteReplyMessage } from "../../shared/chat/reply-target.js";
import {
  ensureThink, restoreThink, thinkOnText, thinkToolStart, thinkToolDetail, thinkToolEnd,
  thinkDone, thinkError, thinkStop, emitThinkActivity, syncThinkAvatar, bindThinkingHandlers,
} from "../../shared/chat/thinking-bubble.js";
import { provisionalTitle } from "../../shared/chat/thread-logic.js";
import { applyRowEmotion } from "../../shared/chat/emotion-face.js";

const SEND_BTN_ICONS = {
  send: `<svg class="chat-send-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false"><path d="M12 19V5M5 12l7-7 7 7" /></svg>`,
  stop: `<svg class="chat-send-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false"><rect x="5" y="5" width="14" height="14" rx="2.5" /></svg>`,
  interrupt: `<span class="chat-send-icon-group" aria-hidden="true"><svg class="chat-send-icon chat-send-icon-square" viewBox="0 0 24 24" focusable="false"><rect x="5" y="5" width="14" height="14" rx="2.5" /></svg><svg class="chat-send-icon" viewBox="0 0 24 24" focusable="false"><path d="M12 19V5M5 12l7-7 7 7" /></svg></span>`,
  stopping: `<svg class="chat-send-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false"><rect x="5" y="5" width="14" height="14" rx="2.5" /></svg>`,
  steer: `<svg class="chat-send-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false"><path d="M12 19V5M5 12l7-7 7 7" /></svg>`,
  queue_now: `<svg class="chat-send-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false"><path d="M12 19V5M5 12l7-7 7 7" /></svg>`,
  queue_send: `<svg class="chat-send-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false"><path d="M12 19V5M5 12l7-7 7 7" /></svg>`,
};

export function createStreamingController(ctx) {
  const $ = ctx.$;
  const { state, deps } = ctx;
  const { t, api, escapeHtml, logger, fetchActiveStream, fetchStreamProgress } = deps;
  const mgr = state.manager;

  // The manager outlives this pane, so the pane has to take its listener with it.
  const onStreamStateChanged = () => {
    updateSendButton();
    ctx.controllers.anima?.renderAnimaTabs();
  };
  mgr.addEventListener("stream-state-changed", onStreamStateChanged);
  state.boundListeners.push({ el: mgr, event: "stream-state-changed", handler: onStreamStateChanged });
  // A message that arrives by itself (a notification, a reply from elsewhere) shows at once.
  const onMessagesChanged = ({ detail }) => {
    if (detail.streamingMsg || detail.anima !== state.selectedAnima || detail.thread !== state.selectedThreadId) return;
    const { renderer } = ctx.controllers;
    renderer?.renderChat(!renderer.isUserDetached());
  };
  mgr.addEventListener("messages-changed", onMessagesChanged);
  state.boundListeners.push({ el: mgr, event: "messages-changed", handler: onMessagesChanged });

  function isAnimaStreaming(name) { return mgr.isStreamingForAnima(name); }

  // ── Thinking bubble wiring ──────────────────────────────
  bindThinkingHandlers($("chatPageMessages"), { onStop: () => stopStreaming() });

  function _streamBubble(msg) {
    if (!msg?.streamId) return null;
    return $("chatPageMessages")?.querySelector(
      `.chat-bubble.assistant.streaming[data-stream-id="${CSS.escape(String(msg.streamId))}"]`,
    ) || null;
  }

  function _applyDoneEmotion(msg, animaName, emotion) {
    if (!msg?.think || !emotion) return;
    const avatar = $("chatPageMessages")?.querySelector(
      `.think-face[data-think-id="${CSS.escape(msg.think.id)}"]`,
    );
    const row = avatar?.closest(".chat-msg-row");
    if (row) applyRowEmotion(row, animaName, emotion);
  }

  const stoppedQueueKeys = new Set();
  const submitPending = new Map();
  const queueAutoTimers = new Map();
  const keyOf = (name, tid) => `${name}:${tid || "default"}`;
  const _isSelected = (name, tid) => state.selectedAnima === name && (state.selectedThreadId || "default") === (tid || "default");

  function cancelQueueAutoSend(name, tid) {
    const key = keyOf(name, tid);
    const timer = queueAutoTimers.get(key);
    if (timer !== undefined) {
      clearTimeout(timer);
      queueAutoTimers.delete(key);
    }
  }

  function clearStoppedQueue(name = state.selectedAnima, tid = state.selectedThreadId || "default") {
    if (!name) return;
    stoppedQueueKeys.delete(keyOf(name, tid));
  }

  function _resizeInput(input) {
    if (!input?.style) return;
    input.style.height = "auto";
    const max = typeof chatInputMaxHeight === "function" ? chatInputMaxHeight() : 260;
    input.style.height = Math.min(input.scrollHeight || 0, max) + "px";
  }

  function _draftSnapshot() {
    const input = $("chatPageInput");
    const manager = state.imageInputManager;
    return {
      text: input?.value?.trim() || "",
      images: [...(manager?.getPendingImages?.() || [])],
      displayImages: [...(manager?.getDisplayImages?.() || [])],
      files: [...(manager?.getPendingFiles?.() || [])],
      displayFiles: [...(manager?.getDisplayFiles?.() || [])],
    };
  }

  function _hasAttachments(snapshot) {
    return Boolean((snapshot.images?.length || 0) + (snapshot.files?.length || 0));
  }

  function _queueItemFromSnapshot(snapshot) {
    return {
      text: snapshot.text || "",
      images: snapshot.images || [],
      displayImages: snapshot.displayImages || [],
      files: snapshot.files || [],
      displayFiles: snapshot.displayFiles || [],
    };
  }

  function _payloadFromQueueItem(item) {
    return {
      text: item.text || "",
      restoreText: item.text || "",
      images: item.images || [],
      displayImages: item.displayImages || [],
      files: item.files || [],
      displayFiles: item.displayFiles || [],
      fromQueue: true,
    };
  }

  function _payloadFromSnapshot(snapshot, name, tid, text) {
    return {
      text: text ?? snapshot.text,
      restoreText: snapshot.text,
      images: snapshot.images || [],
      displayImages: snapshot.displayImages || [],
      files: snapshot.files || [],
      displayFiles: snapshot.displayFiles || [],
      targetAnima: name,
      targetThread: tid,
      fromQueue: false,
    };
  }

  function _applyInputPayload(snapshot, name, tid) {
    const input = $("chatPageInput");
    if (input) {
      input.value = snapshot.text || "";
      _resizeInput(input);
    }
    saveDraft(name, snapshot.text || "", tid);
    const manager = state.imageInputManager;
    manager?.clearImages?.();
    if (snapshot.images?.length || snapshot.displayImages?.length) {
      manager?.restoreImages?.(snapshot.images || [], snapshot.displayImages || []);
    }
    if (snapshot.files?.length || snapshot.displayFiles?.length) {
      manager?.restoreFiles?.(snapshot.files || [], snapshot.displayFiles || []);
    }
  }

  function _restorePayloadAfterFailure(name, tid, payload) {
    const input = $("chatPageInput");
    const current = _draftSnapshot();
    const fromQueue = payload.fromQueue === true;
    if (!fromQueue && input && !current.text && !_hasAttachments(current)) {
      _applyInputPayload({
        text: payload.restoreText ?? payload.text ?? "",
        images: payload.images || [],
        displayImages: payload.displayImages || [],
        files: payload.files || [],
        displayFiles: payload.displayFiles || [],
      }, name, tid);
      input.focus?.();
    } else {
      mgr.unshiftQueue(name, tid, {
        text: payload.text || "",
        images: payload.images || [],
        displayImages: payload.displayImages || [],
        files: payload.files || [],
        displayFiles: payload.displayFiles || [],
      });
    }
    showPendingIndicator();
    updateSendButton();
  }

  function _deliverNormal(name, tid, payload) {
    clearStoppedQueue(name, tid);
    cancelQueueAutoSend(name, tid);
    showPendingIndicator();
    updateSendButton();
    // sendChat starts the manager stream synchronously before its first await.
    return sendChat(payload.text || "", {
      images: payload.images || [],
      displayImages: payload.displayImages || [],
      files: payload.files || [],
      displayFiles: payload.displayFiles || [],
      targetAnima: name,
      targetThread: tid,
    });
  }

  async function _stopForUnsupportedSend(name, tid) {
    cancelQueueAutoSend(name, tid);
    const stopped = await mgr.stop(name, tid);
    if (!stopped) return false;
    await mgr.waitForStreamEnd(name, tid);
    return true;
  }

  async function _routePayload(name, tid, payload) {
    if (mgr.isStoppingFor?.(name, tid)) {
      const stopping = mgr.getStoppingPromise?.(name, tid);
      if (stopping) await stopping;
      else await mgr.waitForStreamEnd(name, tid);
    }
    clearStoppedQueue(name, tid);
    cancelQueueAutoSend(name, tid);
    let streaming = mgr.isStreamingFor?.(name, tid) || false;
    if (!streaming) {
      _deliverNormal(name, tid, payload);
      return { status: "sent" };
    }

    // Steer only accepts images; files go through stop-and-resend.
    if (payload.files?.length) {
      const stopped = await _stopForUnsupportedSend(name, tid);
      if (!stopped) {
        mgr.unshiftQueue(name, tid, _queueItemFromSnapshot(payload));
        showPendingIndicator();
        updateSendButton();
        return { status: "waiting" };
      }
      _deliverNormal(name, tid, payload);
      return { status: "sent" };
    }

    try {
      const res = await mgr.steer(name, tid, payload.text || "", payload.images || [], {
        displayImages: payload.displayImages || [],
        displayFiles: payload.displayFiles || [],
      });
      if (res?.status === "steered") {
        showPendingIndicator();
        updateSendButton();
        return { status: "steered", res };
      }
      if (res?.status === "idle") {
        await mgr.waitForStreamEnd(name, tid);
        if (!mgr.isStreamingFor?.(name, tid) && !mgr.isStoppingFor?.(name, tid)) {
          _deliverNormal(name, tid, payload);
          return { status: "sent" };
        }
        mgr.unshiftQueue(name, tid, _queueItemFromSnapshot(payload));
        showPendingIndicator();
        updateSendButton();
        return { status: "queued" };
      }
      // "unsupported" (and any unknown answer) requires a verified stop first.
      const stopped = await _stopForUnsupportedSend(name, tid);
      if (!stopped) {
        mgr.unshiftQueue(name, tid, _queueItemFromSnapshot(payload));
        showPendingIndicator();
        updateSendButton();
        return { status: "waiting" };
      }
      _deliverNormal(name, tid, payload);
      return { status: "sent" };
    } catch (error) {
      logger.warn("Steer failed; restoring message", { anima: name, error: error?.message });
      _restorePayloadAfterFailure(name, tid, payload);
      return { status: "failed", error };
    }
  }

  function handleSteerItem(payloadOrItem, name = state.selectedAnima, tid = state.selectedThreadId || "default") {
    if (!name) return Promise.resolve({ status: "failed" });
    const payload = payloadOrItem?.text !== undefined && payloadOrItem?.status === undefined
      ? _payloadFromQueueItem(payloadOrItem)
      : payloadOrItem;
    return _routePayload(name, tid, payload);
  }

  function _withSubmitAction(name, tid, task) {
    const key = keyOf(name, tid);
    submitPending.set(key, (submitPending.get(key) || 0) + 1);
    const run = async () => {
      try {
        return await task();
      } finally {
        const remaining = (submitPending.get(key) || 0) - 1;
        if (remaining > 0) submitPending.set(key, remaining);
        else submitPending.delete(key);
      }
    };
    if (typeof mgr.serializeAction === "function") return mgr.serializeAction(name, tid, run);
    return Promise.resolve().then(run);
  }

  function setSendButtonIcon(sendBtn, mode) {
    sendBtn.innerHTML = SEND_BTN_ICONS[mode] || SEND_BTN_ICONS.send;
    const labelKey = mode === "stop" ? "chat.stop_stream"
      : mode === "stopping" ? "chat.stopping_stream"
      : mode === "steer" ? "chat.steer_send"
      : mode === "queue_now" ? "chat.queue_send_now"
      : mode === "queue_send" ? "chat.queue_send"
      : "chat.send";
    const label = t(labelKey);
    sendBtn.setAttribute("aria-label", label);
    if (mode === "send") {
      sendBtn.title = `${label} (Ctrl / ⌘ + Enter)`;
    } else {
      sendBtn.title = label;
    }
  }

  // ── Context Ring Indicator ──────────────────────────────
  const RING_CIRCUMFERENCE = 97.4; // 2 * PI * 15.5
  const _contextStateByAnima = {};

  function _setRingLabel(ring, pct) {
    const label = ring.querySelector(".context-ring-label");
    if (label) label.textContent = `${t("chat.presence.memory_label")} ${pct}%`;
  }

  function _applyRing(ring, ratio, inputTokens, contextWindow) {
    const fg = ring.querySelector(".context-ring-fg");
    if (!fg) return;
    const offset = RING_CIRCUMFERENCE * (1 - Math.min(ratio, 1));
    fg.style.strokeDashoffset = offset;

    let colorClass = "ctx-green";
    if (ratio >= 0.85) colorClass = "ctx-red";
    else if (ratio >= 0.70) colorClass = "ctx-yellow";
    ring.className = `context-ring-wrap ${colorClass}`;

    const pct = Math.round(ratio * 100);
    const inK = inputTokens >= 1000 ? `${(inputTokens / 1000).toFixed(0)}k` : String(inputTokens);
    const winK = contextWindow >= 1000 ? `${(contextWindow / 1000).toFixed(0)}k` : String(contextWindow);
    const usage = contextWindow ? `${pct}% (${inK} / ${winK})` : `${pct}%`;
    ring.title = `${t("chat.context_ring_title")}: ${usage}`;
    _setRingLabel(ring, pct);
  }

  function updateContextRing(data, animaName) {
    const ratio = data.contextUsageRatio || 0;
    const inputTokens = data.inputTokens || 0;
    const contextWindow = data.contextWindow || 0;

    const target = animaName || state.selectedAnima;
    if (target) _contextStateByAnima[target] = { ratio, inputTokens, contextWindow };

    if (!target || target === state.selectedAnima) {
      const ring = $("chatContextRing");
      if (ring) _applyRing(ring, ratio, inputTokens, contextWindow);
    }
  }

  function restoreContextRing(animaName) {
    const ring = $("chatContextRing");
    if (!ring) return;
    const saved = animaName ? _contextStateByAnima[animaName] : null;
    if (saved) {
      _applyRing(ring, saved.ratio, saved.inputTokens, saved.contextWindow);
    } else {
      const fg = ring.querySelector(".context-ring-fg");
      if (fg) fg.style.strokeDashoffset = RING_CIRCUMFERENCE;
      ring.className = "context-ring-wrap";
      ring.title = t("chat.context_ring_title");
      _setRingLabel(ring, 0);
    }
  }

  function updateSendButton() {
    const sendBtn = $("chatPageSendBtn");
    const inputEl = $("chatPageInput");
    const inputVal = inputEl?.value?.trim() || "";
    const hasInput = inputVal.length > 0;
    const attachmentManager = state.imageInputManager;
    const hasAttachments = Boolean(
      (attachmentManager?.getImageCount?.() || 0) + (attachmentManager?.getFileCount?.() || 0)
      || _draftSnapshotHasAttachments(attachmentManager),
    );
    const filesProcessing = attachmentManager?.isProcessingFiles?.() || false;
    const name = state.selectedAnima;
    const tid = state.selectedThreadId || "default";
    const isStreaming = Boolean(name) && (mgr.isStreamingFor?.(name, tid) || false);
    const isStopping = Boolean(name) && (mgr.isStoppingFor?.(name, tid) || false);
    const isActive = isStreaming || isStopping;
    const pendingQueue = name ? (mgr.getPendingQueue(name, tid) || []) : [];

    const laterBtn = $("chatQueueLaterBtn");
    if (laterBtn) {
      const showLater = isStreaming && !isStopping;
      laterBtn.hidden = !showLater;
      laterBtn.textContent = t("chat.queue_later");
      laterBtn.setAttribute("aria-label", t("chat.queue_later"));
      laterBtn.setAttribute("title", t("chat.queue_later"));
      laterBtn.disabled = filesProcessing || !name || (!hasInput && !hasAttachments);
    }

    if (!sendBtn) return;
    sendBtn.classList.remove("stop", "interrupt", "stopping", "steer", "queue-now", "queue-send");

    if (isStopping) {
      setSendButtonIcon(sendBtn, "stopping");
      sendBtn.classList.add("stop", "stopping");
      sendBtn.disabled = false;
      return;
    }

    if (!isActive) {
      if (hasInput || hasAttachments) {
        setSendButtonIcon(sendBtn, "send");
        sendBtn.disabled = filesProcessing || !name;
      } else if (pendingQueue.length > 0) {
        setSendButtonIcon(sendBtn, "queue_send");
        sendBtn.classList.add("queue-send");
        sendBtn.disabled = filesProcessing || !name;
      } else {
        setSendButtonIcon(sendBtn, "send");
        sendBtn.disabled = true;
      }
      return;
    }

    if (hasInput || hasAttachments) {
      setSendButtonIcon(sendBtn, "steer");
      sendBtn.classList.add("steer");
      sendBtn.disabled = filesProcessing;
    } else {
      setSendButtonIcon(sendBtn, "stop");
      sendBtn.classList.add("stop");
      sendBtn.disabled = false;
    }
  }

  function _draftSnapshotHasAttachments(manager) {
    return Boolean(
      (manager?.getImageCount?.() || 0)
      || (manager?.getFileCount?.() || 0)
      || (manager?.getPendingImages?.()?.length || 0)
      || (manager?.getPendingFiles?.()?.length || 0),
    );
  }

  function showPendingIndicator() {
    const bar = $("chatPagePending");
    const list = $("chatPagePendingList");
    const label = $("chatPagePendingLabel");
    const notice = $("chatPageStoppedNotice");
    const noticeText = $("chatPageStoppedText");
    const name = state.selectedAnima;
    const tid = state.selectedThreadId || "default";
    const pendingQueue = name ? (mgr.getPendingQueue(name, tid) || []) : [];
    const key = keyOf(name, tid);
    if (pendingQueue.length === 0) {
      stoppedQueueKeys.delete(key);
      if (bar) bar.style.display = "none";
      if (notice) {
        notice.hidden = true;
        notice.style.display = "none";
      }
      return;
    }
    if (!bar || !list) return;

    const isActive = Boolean(name) && (mgr.isStreamingFor?.(name, tid) || mgr.isStoppingFor?.(name, tid));
    const waitingStopped = stoppedQueueKeys.has(key) && !isActive;
    if (notice) {
      notice.hidden = !waitingStopped;
      notice.style.display = waitingStopped ? "" : "none";
      if (noticeText && waitingStopped) noticeText.textContent = t("chat.queue_stopped_message");
    }

    if (label) label.textContent = t("chat.queue_count", { count: pendingQueue.length });
    list.innerHTML = pendingQueue.map((p, i) => {
      const rawText = p.text || "";
      const txt = escapeHtml(rawText.length > 60 ? rawText.slice(0, 60) + "\u2026" : rawText);
      const imgCount = p.images?.length || 0;
      const fileCount = p.files?.length || 0;
      const fallbackBits = [];
      if (imgCount) fallbackBits.push(t("chat.attach.images_only"));
      if (fileCount) fallbackBits.push(t("chat.attach.files_only"));
      const fallback = escapeHtml(fallbackBits.join(" / "));
      const metaBits = [];
      if (imgCount) metaBits.push(t("chat.attach.image_count", { count: imgCount }));
      if (fileCount) metaBits.push(t("chat.attach.file_count", { count: fileCount }));
      const meta = metaBits.length
        ? ` <span class="pending-queue-item-meta">(${escapeHtml(metaBits.join(" / "))})</span>`
        : "";
      return `<div class="pending-queue-item" data-idx="${i}">`
        + `<span class="pending-queue-item-num">${i + 1}.</span>`
        + `<span class="pending-queue-item-text">${txt || fallback}${meta}</span>`
        + `<span class="pending-queue-item-actions">`
        + `<button class="pending-queue-item-send" data-action="send-now" data-idx="${i}" type="button" title="${escapeHtml(t("chat.queue_send_now"))}" aria-label="${escapeHtml(t("chat.queue_item_send"))}">${escapeHtml(t("chat.queue_send_now"))}</button>`
        + `<button class="pending-queue-item-edit" data-action="edit" data-idx="${i}" type="button" title="${escapeHtml(t("chat.queue_edit"))}" aria-label="${escapeHtml(t("chat.queue_item_edit"))}">${escapeHtml(t("chat.queue_edit"))}</button>`
        + `<button class="pending-queue-item-del" data-action="remove" data-idx="${i}" type="button" title="${escapeHtml(t("chat.queue_remove"))}" aria-label="${escapeHtml(t("chat.queue_item_remove"))}">${escapeHtml(t("chat.queue_remove"))}</button>`
        + `</span></div>`;
    }).join("");
    bar.style.display = "";

    list.onclick = e => {
      const actionBtn = e.target.closest("button[data-action]");
      if (actionBtn) {
        e.stopPropagation();
        const idx = parseInt(actionBtn.dataset.idx, 10);
        const action = actionBtn.dataset.action;
        if (action === "remove") {
          mgr.removeFromQueue(name, tid, idx);
          showPendingIndicator();
          updateSendButton();
        } else if (action === "send-now") {
          void sendQueueItemNow(idx);
        } else if (action === "edit") {
          editQueueItem(idx);
        }
        return;
      }
      const item = e.target.closest(".pending-queue-item");
      if (item) editQueueItem(parseInt(item.dataset.idx, 10));
    };
  }

  function hidePendingIndicator() {
    const bar = $("chatPagePending");
    if (bar) bar.style.display = "none";
    const notice = $("chatPageStoppedNotice");
    if (notice) {
      notice.hidden = true;
      notice.style.display = "none";
    }
  }

  function addToQueue() {
    const input = $("chatPageInput");
    if (!input) return null;
    if (state.imageInputManager?.isProcessingFiles?.()) return null;
    const name = state.selectedAnima;
    const tid = state.selectedThreadId || "default";
    if (!name) return null;
    const snapshot = _draftSnapshot();
    const message = snapshot.text;
    const hasImages = snapshot.images.length > 0 || (state.imageInputManager?.getImageCount?.() || 0) > 0;
    const hasFiles = snapshot.files.length > 0 || (state.imageInputManager?.getFileCount?.() || 0) > 0;
    if (!message && !hasImages && !hasFiles) return null;

    const replyTarget = getReplyTarget(state);
    const targetIsCurrent = (!replyTarget?.animaName || replyTarget.animaName === name)
      && (!replyTarget?.threadId || replyTarget.threadId === tid);
    if (replyTarget && !targetIsCurrent) {
      clearReplyTarget(state);
      ctx.controllers.events?.clearReplyTarget();
    }
    const activeReplyTarget = targetIsCurrent ? replyTarget : null;
    const quoted = activeReplyTarget && message ? quoteReplyMessage(message, activeReplyTarget) : message;
    if (activeReplyTarget && (quoted || hasImages || hasFiles)) {
      clearReplyTarget(state);
      ctx.controllers.events?.clearReplyTarget();
    }
    const item = mgr.enqueue(name, tid, {
      text: quoted,
      images: snapshot.images,
      displayImages: snapshot.displayImages,
      files: snapshot.files,
      displayFiles: snapshot.displayFiles,
    });
    input.value = "";
    input.style.height = "auto";
    saveDraft(name, "", tid);
    state.imageInputManager?.clearImages?.();
    showPendingIndicator();
    updateSendButton();
    return item || true;
  }

  function editQueueItem(idx) {
    const name = state.selectedAnima;
    const tid = state.selectedThreadId || "default";
    if (!name) return null;
    const removed = mgr.removeFromQueue(name, tid, idx);
    if (!removed) return null;
    const input = $("chatPageInput");
    const current = _draftSnapshot();
    const currentHasContent = Boolean(current.text || _hasAttachments(current));
    if (input) {
      input.value = removed.text || "";
      _resizeInput(input);
    }
    saveDraft(name, removed.text || "", tid);
    const manager = state.imageInputManager;
    manager?.clearImages?.();
    if (removed.images?.length || removed.displayImages?.length) {
      manager?.restoreImages?.(removed.images || [], removed.displayImages || []);
    }
    if (removed.files?.length || removed.displayFiles?.length) {
      manager?.restoreFiles?.(removed.files || [], removed.displayFiles || []);
    }
    if (currentHasContent) {
      const queue = mgr.getPendingQueue(name, tid) || [];
      const at = Math.max(0, Math.min(idx, queue.length));
      mgr.insertQueue(name, tid, at, _queueItemFromSnapshot(current));
    }
    input?.focus?.();
    showPendingIndicator();
    updateSendButton();
    return removed;
  }

  function sendQueueItemNow(idx = 0) {
    const name = state.selectedAnima;
    const tid = state.selectedThreadId || "default";
    if (!name) return Promise.resolve({ status: "failed" });
    const queue = mgr.getPendingQueue(name, tid) || [];
    if (idx < 0 || idx >= queue.length) return Promise.resolve({ status: "empty" });
    const item = queue[idx];
    mgr.removeFromQueue(name, tid, idx);
    showPendingIndicator();
    updateSendButton();
    const payload = _payloadFromQueueItem(item);
    return _withSubmitAction(name, tid, async () => {
      const result = await _routePayload(name, tid, payload);
      if (state.selectedAnima === name && (state.selectedThreadId || "default") === tid) {
        showPendingIndicator();
        updateSendButton();
      }
      return result;
    });
  }

  function sendStoppedQueue() {
    const name = state.selectedAnima;
    const tid = state.selectedThreadId || "default";
    if (!name) return Promise.resolve(false);
    clearStoppedQueue(name, tid);
    cancelQueueAutoSend(name, tid);
    const queue = mgr.getPendingQueue(name, tid) || [];
    if (queue.length === 0) {
      showPendingIndicator();
      updateSendButton();
      return Promise.resolve(false);
    }
    const next = mgr.dequeue(name, tid);
    showPendingIndicator();
    updateSendButton();
    const payload = _payloadFromQueueItem(next);
    payload.fromQueue = false;
    return _routePayload(name, tid, payload);
  }

  function scheduleQueueAutoSend(name, tid) {
    if (!name) return;
    const key = keyOf(name, tid);
    cancelQueueAutoSend(name, tid);
    const queue = mgr.getPendingQueue(name, tid) || [];
    if (queue.length === 0) return;
    const timer = setTimeout(() => {
      queueAutoTimers.delete(key);
      if (mgr.isStoppingFor?.(name, tid) || stoppedQueueKeys.has(key)) return;
      if (mgr.isStreamingFor?.(name, tid)) return;
      const q = mgr.getPendingQueue(name, tid) || [];
      if (q.length === 0) {
        if (state.selectedAnima === name && (state.selectedThreadId || "default") === tid) showPendingIndicator();
        return;
      }
      const next = mgr.dequeue(name, tid);
      if (state.selectedAnima === name && (state.selectedThreadId || "default") === tid) {
        showPendingIndicator();
        updateSendButton();
      }
      const payload = _payloadFromQueueItem(next);
      payload.fromQueue = false;
      void _routePayload(name, tid, payload);
    }, 150);
    queueAutoTimers.set(key, timer);
  }

  function stopStreaming(options = {}) {
    const name = state.selectedAnima;
    const tid = state.selectedThreadId || "default";
    if (!name) return Promise.resolve(false);
    const streamingNow = mgr.isStreamingFor?.(name, tid) || false;
    const stoppingNow = mgr.isStoppingFor?.(name, tid) || false;
    if (!streamingNow && !stoppingNow) return Promise.resolve(true);

    const key = keyOf(name, tid);
    const input = $("chatPageInput");
    const session = mgr.getSession?.(name, tid);
    const messages = mgr.getMessages?.(name, tid) || [];
    const streamingMsg = session?._streamingMsg
      || [...messages].reverse().find((m) => m?.role === "assistant" && m.streaming);
    const hadBody = Boolean((streamingMsg?.text || "").trim()) || Boolean((streamingMsg?._displayText || "").trim());
    let sentText = "";
    if (streamingMsg) {
      const idx = messages.indexOf(streamingMsg);
      for (let i = idx >= 0 ? idx - 1 : messages.length - 1; i >= 0; i--) {
        if (messages[i]?.role === "user") { sentText = messages[i].text || ""; break; }
      }
    } else {
      for (let i = messages.length - 1; i >= 0; i--) {
        if (messages[i]?.role === "user") { sentText = messages[i].text || ""; break; }
      }
    }

    stoppedQueueKeys.add(key);
    cancelQueueAutoSend(name, tid);
    updateSendButton();
    const stopPromise = mgr.stop(name, tid);
    return Promise.resolve(stopPromise).then(stopped => {
      if (state.selectedAnima === name && (state.selectedThreadId || "default") === tid) {
        showPendingIndicator();
        updateSendButton();
        const inputEl = $("chatPageInput");
        const bodyAfter = Boolean((streamingMsg?.text || "").trim());
        if (options.restoreIfEmpty && !hadBody && !bodyAfter && inputEl && inputEl.value === "" && sentText) {
          inputEl.value = sentText;
          _resizeInput(inputEl);
          saveDraft(name, sentText, tid);
        }
        if (options.focusInput !== false) inputEl?.focus?.();
      }
      return stopped;
    });
  }

  function interruptAndSendPending() {
    return sendQueueItemNow(0);
  }

  function submitChat(options = {}) {
    const fromButton = options?.fromButton === true;
    const input = $("chatPageInput");
    if (!input) return Promise.resolve();
    const replyTarget = getReplyTarget(state);
    const name = state.selectedAnima;
    const tid = state.selectedThreadId || "default";
    const targetIsCurrent = (!replyTarget?.animaName || replyTarget.animaName === name)
      && (!replyTarget?.threadId || replyTarget.threadId === tid);
    if (replyTarget && !targetIsCurrent) {
      clearReplyTarget(state);
      ctx.controllers.events?.clearReplyTarget();
    }
    const activeReplyTarget = targetIsCurrent ? replyTarget : null;
    const snapshot = _draftSnapshot();
    const rawMsg = snapshot.text;
    // Ordinary notifications are answered in the chat itself, so the Anima replies in the conversation.
    if (needsNotificationApi(activeReplyTarget) && rawMsg) {
      sendNotificationReply(rawMsg, activeReplyTarget);
      return Promise.resolve();
    }
    if (state.imageInputManager?.isProcessingFiles?.()) return Promise.resolve();
    const msg = activeReplyTarget && rawMsg ? quoteReplyMessage(rawMsg, activeReplyTarget) : rawMsg;
    const hasImages = snapshot.images.length > 0 || (state.imageInputManager?.getImageCount?.() || 0) > 0;
    const hasFiles = snapshot.files.length > 0 || (state.imageInputManager?.getFileCount?.() || 0) > 0;
    const hasContent = Boolean(msg || hasImages || hasFiles);
    if (!name) return Promise.resolve();

    if (activeReplyTarget && hasContent) {
      clearReplyTarget(state);
      ctx.controllers.events?.clearReplyTarget();
    }

    const key = keyOf(name, tid);
    const streamingNow = mgr.isStreamingFor?.(name, tid) || mgr.isStoppingFor?.(name, tid) || false;
    const pendingCount = submitPending.get(key) || 0;

    if (!hasContent) {
      if (streamingNow) {
        // Keyboard Enter in an empty box while streaming must not stop.
        if (!fromButton) return Promise.resolve();
        if (pendingCount > 0 || mgr.isStoppingFor?.(name, tid)) return Promise.resolve();
        return stopStreaming({ restoreIfEmpty: true, focusInput: true });
      }
      if (pendingCount > 0) return Promise.resolve();
      const queue = mgr.getPendingQueue(name, tid) || [];
      if (queue.length === 0) return Promise.resolve();
      return sendQueueItemNow(0);
    }

    input.value = "";
    input.style.height = "auto";
    saveDraft(name, "", tid);
    state.imageInputManager?.clearImages?.();
    const payload = _payloadFromSnapshot(
      { ...snapshot, text: rawMsg },
      name, tid, msg,
    );
    payload.restoreText = rawMsg;
    updateSendButton();
    return _withSubmitAction(name, tid, async () => {
      const result = await _routePayload(name, tid, payload);
      if (state.selectedAnima === name && (state.selectedThreadId || "default") === tid) {
        showPendingIndicator();
        updateSendButton();
      }
      return result;
    });
  }

  function _settleDoneReply(options) {
    const {
      streamingMsg, name, tid, isVisible, render, emitThink,
      summary, emotion, images, files: doneFiles, thinkingSummary,
      contextUsageRatio, inputTokens, contextWindow, contextThreshold,
      interrupted = false, recordActivity = false, flashPane = false,
    } = options;
    if (!streamingMsg) return;
    streamingMsg.activeTool = null;
    const text = summary || streamingMsg.text || "";
    const { thinking: strippedThinking, response: cleanResponse } = stripThinkTags(text);
    const reply = thinkDone(streamingMsg, cleanResponse, { aligned: !!summary, emotion });
    streamingMsg.text = interrupted ? reply : (reply || t("chat.empty_response"));
    streamingMsg.interrupted = Boolean(interrupted);
    streamingMsg.emotion = emotion || null;
    if (strippedThinking && !streamingMsg.thinkingText) {
      streamingMsg.thinkingText = strippedThinking;
    }
    delete streamingMsg._displayText;
    delete streamingMsg._displayThinkingText;
    streamingMsg.images = images || [];
    streamingMsg.files = doneFiles || [];
    if (!streamingMsg.thinkingText && thinkingSummary) {
      streamingMsg.thinkingText = thinkingSummary;
    }
    streamingMsg.streaming = false;
    streamingMsg.heartbeatRelay = false;
    streamingMsg.heartbeatText = "";
    streamingMsg.afterHeartbeatRelay = false;
    if (contextUsageRatio || contextWindow) {
      updateContextRing({ contextUsageRatio, inputTokens, contextWindow, threshold: contextThreshold }, name);
    }
    if (isVisible) render();
    _applyDoneEmotion(streamingMsg, name, emotion);
    emitThink({ emotion });
    if (recordActivity) {
      ctx.controllers.activity?.addLocalActivity?.("chat", name, `${t("chat.response_prefix")} ${streamingMsg.text.slice(0, 100)}`);
    }
    ctx.controllers.renderer?.markResponseComplete?.(name, tid);
    if (flashPane) {
      const paneEl = ctx.state.container?.closest?.(".chat-pane");
      if (paneEl && !paneEl.classList.contains("focused")) {
        paneEl.classList.remove("stream-done-flash");
        void paneEl.offsetWidth;
        paneEl.classList.add("stream-done-flash");
        paneEl.addEventListener?.("animationend", () => paneEl.classList.remove("stream-done-flash"), { once: true });
      }
    }
  }

  function _finalizeStreamEnd(options) {
    const {
      streamingMsg, name, tid, isVisible, render, emitThink,
      isResume = false, nameThread = false,
    } = options;
    if (streamingMsg?.streaming) {
      streamingMsg.streaming = false;
      streamingMsg.activeTool = null;
      if (thinkStop(streamingMsg)) emitThink();
      delete streamingMsg._displayText;
      delete streamingMsg._displayThinkingText;
      if (!streamingMsg.text) {
        if (streamingMsg.interrupted) {
          streamingMsg.text = "";
        } else if (!isResume && streamingMsg.afterHeartbeatRelay) {
          streamingMsg.text = t("chat.receive_failed");
        } else {
          streamingMsg.text = t("chat.empty_response");
        }
      }
      streamingMsg.afterHeartbeatRelay = false;
      if (isVisible) render();
    }

    const selectedSame = state.selectedAnima === name && (state.selectedThreadId || "default") === tid;
    const inputEl = $("chatPageInput");
    if (inputEl && selectedSame) {
      inputEl.placeholder = t("chat.message_to", { name });
      saveDraft(name, inputEl.value || "", tid);
      const paneEl = ctx.state.container?.closest?.(".chat-pane");
      // Someone typing elsewhere (editing a message, renaming a thread) keeps the cursor.
      const active = typeof document !== "undefined" ? document.activeElement : null;
      const typingElsewhere = active && active !== inputEl && /^(TEXTAREA|INPUT|SELECT)$/.test(active.tagName || "");
      if (!typingElsewhere && (!paneEl || paneEl.classList.contains("focused"))) {
        inputEl.focus?.();
      }
    }
    updateSendButton();
    ctx.controllers.anima?.renderAnimaTabs?.();
    ctx.controllers.thread?.renderThreadTabs?.();
    if (nameThread) void ctx.controllers.thread?.nameThread?.(name, tid);
    if (selectedSame) showPendingIndicator();
    const key = keyOf(name, tid);
    if (!mgr.isStoppingFor?.(name, tid) && !stoppedQueueKeys.has(key)) {
      scheduleQueueAutoSend(name, tid);
    }
  }

  async function sendNotificationReply(text, target) {
    const name = target.animaName || state.selectedAnima;
    const notificationId = target.notificationId || "";
    const tid = state.selectedThreadId || "default";
    if (!name || !notificationId) return;
    const input = $("chatPageInput");
    try {
      await api(`/api/animas/${encodeURIComponent(name)}/notifications/reply`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ notification_id: notificationId, text }),
      });
      clearReplyTarget(state);
      ctx.controllers.events?.clearReplyTarget();
      if (input) {
        input.value = "";
        input.style.height = "auto";
      }
      saveDraft(name, "", tid);
      state.imageInputManager?.clearImages();
      await mgr.loadHistory(name, tid, CONSTANTS.HISTORY_PAGE_SIZE, state.fetchChatFeedHistory);
      if (_isSelected(name, tid)) {
        ctx.controllers.renderer?.renderChat?.(!ctx.controllers.renderer.isUserDetached?.());
      }
      updateSendButton();
    } catch (error) {
      logger.warn("Notification reply failed", { anima: name, error: error?.message });
      ctx.controllers.events?.showReplyError?.(t("chat.line.reply_failed"));
    }
  }

  async function sendChat(message, overrideImages = null) {
    const name = overrideImages?.targetAnima || state.selectedAnima;
    const images = overrideImages?.images || state.imageInputManager?.getPendingImages() || [];
    const displayImages = overrideImages?.displayImages || state.imageInputManager?.getDisplayImages() || [];
    const files = overrideImages?.files || state.imageInputManager?.getPendingFiles() || [];
    const displayFiles = overrideImages?.displayFiles || state.imageInputManager?.getDisplayFiles() || [];
    const tid = overrideImages?.targetThread || state.selectedThreadId || "default";
    if (!name || (!message.trim() && images.length === 0 && files.length === 0)) return;
    if (mgr.isStreamingFor(name, tid)) {
      logger.warn("Blocked: this thread is already streaming", { anima: name, thread: tid });
      return;
    }
    clearStoppedQueue(name, tid);
    cancelQueueAutoSend(name, tid);

    const currentAnima = (state.animas || []).find(p => p.name === name);
    const restoreUnsentInput = () => {
      const input = $("chatPageInput");
      if (input && !input.value && message) input.value = message;
    };
    if (currentAnima?.needs_repair || currentAnima?.bootstrap_state?.state === "needs_repair") {
      // The repair panel (with its recovery buttons) is the answer here;
      // keep the user's text so it can be sent once the Anima is back.
      restoreUnsentInput();
      ctx.controllers.renderer.renderChat();
      return;
    }
    if (currentAnima?.status === "bootstrapping" || currentAnima?.bootstrapping) {
      restoreUnsentInput();
      const msgs = $("chatPageMessages");
      if (msgs) {
        const el = document.createElement("div");
        el.className = "chat-bubble assistant";
        el.textContent = t("chat.bootstrapping");
        msgs.appendChild(el);
        msgs.scrollTop = msgs.scrollHeight;
      }
      return;
    }
    const threadList = state.threads[name] || [];
    const threadEntry = threadList.find(th => th.id === tid);
    const firstTitle = threadEntry?.label === t("thread.new") ? provisionalTitle(message) : "";
    if (firstTitle) {
      threadEntry.label = firstTitle;
      ctx.controllers.thread.renderThreadTabs();
      scheduleSaveChatUiState(ctx);
    }

    const input = $("chatPageInput");
    updateSendButton();
    ctx.controllers.anima.renderAnimaTabs();
    ctx.controllers.thread.renderThreadTabs();
    if (input) input.placeholder = t("chat.message_to", { name });
    if (!overrideImages) state.imageInputManager?.clearImages();

    // User actively sent a message → re-attach scroll to bottom
    ctx.controllers.renderer.reattach();

    ctx.controllers.activity.addLocalActivity("chat", name, `${t("chat.user_prefix")} ${message}`);

    const isVisible = () => _isSelected(name, tid);

    const finalizeStreamError = (streamingMsg, errorMsg, recoveredText = "") => {
      if (_textAnimator) _textAnimator.flush();
      if (_thinkingAnimator) { _thinkingAnimator.flush(); _thinkingAnimator = null; }
      const recovered = recoveredText || "";
      if (recovered && recovered.length > (streamingMsg.text || "").length) {
        streamingMsg.text = recovered;
      }
      const errLine = `${t("chat.error_prefix")} ${errorMsg}`;
      if (!streamingMsg.text) {
        streamingMsg.text = errLine;
      } else if (!streamingMsg.text.includes(errorMsg)) {
        streamingMsg.text += `\n${errLine}`;
      }
      delete streamingMsg._displayText;
      delete streamingMsg._displayThinkingText;
      streamingMsg.streaming = false;
      streamingMsg.activeTool = null;
      if (isVisible()) ctx.controllers.renderer.renderChat();
    };

    const renderBubble = (streamingMsg, zone = "all") => { if (isVisible()) ctx.controllers.renderer.renderStreamingBubble(streamingMsg, zone); };
    const renderFull = () => { if (isVisible()) ctx.controllers.renderer.renderChat(!ctx.controllers.renderer.isUserDetached()); };

    const _toolDetailTimers = new Map();
    const _throttledToolDetail = (toolId) => {
      if (_toolDetailTimers.has(toolId)) return;
      renderBubble(streamingMsg, "tools");
      _toolDetailTimers.set(toolId, setTimeout(() => { _toolDetailTimers.delete(toolId); renderBubble(streamingMsg, "tools"); }, 200));
    };

    logger.debug(`_sendChat: starting stream for ${name} msg_len=${message.length}`);

    // ── RAF-based text rendering throttle ──
    // Coalesce rapid text_delta / thinking_delta into one render per frame
    // to avoid calling renderMarkdown(fullText) on every delta (O(n²) cost).
    let _rafPending = false;
    let _rafZone = "all";
    const _scheduleRender = (msg, zone = "text") => {
      if (!_rafPending) _rafZone = zone;
      else if (_rafZone !== zone) _rafZone = "all";
      if (_rafPending) return;
      _rafPending = true;
      const run = () => {
        _rafPending = false;
        const z = _rafZone;
        _rafZone = "all";
        renderBubble(msg, z);
      };
      if (typeof requestAnimationFrame === "function") requestAnimationFrame(run);
      else queueMicrotask(run);
    };

    // Use let + onStreamCreated to avoid TDZ: the const destructuring from
    // await would not be initialized when SSE callbacks fire during streaming.
    let streamingMsg = null;
    let _textAnimator = null;
    let _thinkingAnimator = null;
    const emitThink = (extra = {}) => emitThinkActivity({ anima: name, threadId: tid, msg: streamingMsg, ...extra });
    const syncAvatar = () => { if (isVisible()) syncThinkAvatar(_streamBubble(streamingMsg), streamingMsg); };

    const { success, error } = await mgr.sendChat(name, tid, message, {
      model: state.modelByThread[`${name}|${tid}`] || undefined,
      effort: threadEffort(state, name, tid) || undefined,
      images,
      displayImages,
      files,
      displayFiles,
      callbacks: {
        onFilesReady: () => renderFull(),
        onStreamCreated: msg => {
          streamingMsg = msg;
          ensureThink(msg);
          _textAnimator = new TextAnimator({
            onUpdate: (displayText) => {
              if (!streamingMsg) return;
              streamingMsg._displayText = displayText;
              _scheduleRender(streamingMsg, "text");
            },
          });
          _textAnimator.start();
          renderFull();
          updateSendButton();
          emitThink();
        },
        onTextDelta: text => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.afterHeartbeatRelay = false;
          streamingMsg.text += text;
          if (_textAnimator) _textAnimator.push(text);
          if (thinkOnText(streamingMsg)) {
            renderBubble(streamingMsg, "tools");
            syncAvatar();
            emitThink();
          }
        },
        onToolStart: (toolName, detail) => {
          if (!streamingMsg?.streaming) return;
          const { moved } = thinkToolStart(streamingMsg, toolName, detail?.tool_id);
          if (moved && _textAnimator) _textAnimator.start();
          streamingMsg.activeTool = toolName;
          if (!streamingMsg.toolHistory) streamingMsg.toolHistory = [];
          streamingMsg.toolHistory.push({
            tool_name: toolName,
            tool_id: detail?.tool_id || "",
            started_at: Date.now(),
          });
          renderBubble(streamingMsg, moved ? "all" : "tools");
          syncAvatar();
          emitThink();
        },
        onToolDetail: (_toolName, detailText, info) => {
          if (!streamingMsg?.streaming) return;
          thinkToolDetail(streamingMsg, info?.tool_id, detailText);
          if (streamingMsg.toolHistory && info?.tool_id) {
            for (let i = streamingMsg.toolHistory.length - 1; i >= 0; i--) {
              const entry = streamingMsg.toolHistory[i];
              if (entry.tool_id === info.tool_id && !entry.completed) {
                entry.detail = detailText;
                break;
              }
            }
          }
          _throttledToolDetail(info?.tool_id || "_");
        },
        onToolEnd: (detail) => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.activeTool = null;
          thinkToolEnd(streamingMsg, detail);
          if (streamingMsg.toolHistory && detail?.tool_id) {
            for (let i = streamingMsg.toolHistory.length - 1; i >= 0; i--) {
              const entry = streamingMsg.toolHistory[i];
              if (entry.tool_id === detail.tool_id && !entry.completed) {
                entry.completed = true;
                entry.duration_ms = Date.now() - entry.started_at;
                entry.result_summary = detail.result_summary || "";
                entry.input_summary = detail.input_summary || "";
                entry.is_error = !!detail.is_error;
                break;
              }
            }
          }
          renderBubble(streamingMsg, "tools");
          emitThink();
        },
        onChainStart: () => {},
        onSlotWait: ({ waiting }) => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.waiting = waiting;
          renderBubble(streamingMsg, "tools");
          emitThink();
        },
        onCompressionStart: () => { if (!streamingMsg?.streaming) return; streamingMsg.compressing = true; renderBubble(streamingMsg, "all"); emitThink(); },
        onCompressionEnd: () => { if (!streamingMsg?.streaming) return; streamingMsg.compressing = false; renderBubble(streamingMsg, "all"); emitThink(); },
        onHeartbeatRelayStart: ({ message: msg }) => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.heartbeatRelay = true; streamingMsg.heartbeatText = "";
          renderBubble(streamingMsg, "text");
          ctx.controllers.activity.addLocalActivity("system", name, `${t("chat.heartbeat_relay")}: ${msg}`);
        },
        onHeartbeatRelay: ({ text }) => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.heartbeatText = (streamingMsg.heartbeatText || "") + text;
          _scheduleRender(streamingMsg, "text");
        },
        onHeartbeatRelayDone: () => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.heartbeatRelay = false; streamingMsg.heartbeatText = ""; streamingMsg.afterHeartbeatRelay = true;
          renderBubble(streamingMsg, "text");
        },
        onThinkingStart: () => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.thinkingText = ""; streamingMsg.thinking = true;
          _thinkingAnimator = new TextAnimator({
            onUpdate: (displayText) => {
              if (!streamingMsg) return;
              streamingMsg._displayThinkingText = displayText;
              _scheduleRender(streamingMsg, "thinking");
            },
          });
          _thinkingAnimator.start();
          renderBubble(streamingMsg, "thinking");
        },
        onThinkingDelta: text => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.thinkingText = (streamingMsg.thinkingText || "") + text;
          if (_thinkingAnimator) _thinkingAnimator.push(text);
        },
        onThinkingEnd: () => {
          if (!streamingMsg?.streaming) return;
          if (_thinkingAnimator) { _thinkingAnimator.flush(); _thinkingAnimator = null; }
          delete streamingMsg._displayThinkingText;
          streamingMsg.thinking = false;
          renderBubble(streamingMsg, "thinking");
        },
        onContextUpdate: (ctxData) => { updateContextRing(ctxData, name); },
        onError: ({ message: errorMsg }) => {
          logger.debug(`onError: ${errorMsg}`);
          thinkError(streamingMsg);
          emitThink();
          if (!streamingMsg?.text) {
            void (async () => {
              let recoveredText = "";
              try {
                const active = await fetchActiveStream(name, tid);
                if (active?.response_id) {
                  const progress = await fetchStreamProgress(name, active.response_id);
                  recoveredText = progress?.full_text || "";
                }
              } catch (progressErr) {
                logger.debug("Failed to load stream progress on error", { anima: name, error: progressErr?.message || String(progressErr) });
              }
              if (streamingMsg) finalizeStreamError(streamingMsg, errorMsg, recoveredText);
            })();
            return;
          }
          finalizeStreamError(streamingMsg, errorMsg);
        },
        onDone: (payload) => {
          const { summary, emotion, images: doneImages, files: doneFiles, thinkingSummary, contextUsageRatio, inputTokens, contextWindow, contextThreshold, interrupted } = payload || {};
          if (_textAnimator) _textAnimator.flush();
          if (_thinkingAnimator) { _thinkingAnimator.flush(); _thinkingAnimator = null; }
          _settleDoneReply({
            streamingMsg, name, tid, isVisible: isVisible(), render: renderFull, emitThink,
            summary, emotion, images: doneImages, files: doneFiles, thinkingSummary,
            contextUsageRatio, inputTokens, contextWindow, contextThreshold,
            interrupted: Boolean(interrupted), recordActivity: true, flashPane: true,
          });
        },
        onAbort: () => {
          if (_textAnimator) _textAnimator.flush();
          if (_thinkingAnimator) { _thinkingAnimator.flush(); _thinkingAnimator = null; }
          if (!streamingMsg) return;
          delete streamingMsg._displayText;
          delete streamingMsg._displayThinkingText;
          streamingMsg.streaming = false;
          streamingMsg.activeTool = null;
          streamingMsg.interrupted = true;
          streamingMsg.afterHeartbeatRelay = false;
          if (thinkStop(streamingMsg)) emitThink();
          if (isVisible()) ctx.controllers.renderer?.renderChat?.();
          ctx.controllers.renderer?.markResponseComplete?.(name, tid);
        },
      },
      onFinally: () => {
        if (_textAnimator) { _textAnimator.stop(); _textAnimator = null; }
        if (_thinkingAnimator) { _thinkingAnimator.stop(); _thinkingAnimator = null; }
        for (const timer of _toolDetailTimers.values()) clearTimeout(timer);
        _toolDetailTimers.clear();
        _finalizeStreamEnd({
          streamingMsg, name, tid, isVisible: isVisible(), render: renderFull,
          emitThink, isResume: false, nameThread: true,
        });
      },
    });

    ctx.controllers.renderer.renderChat(!ctx.controllers.renderer.isUserDetached());

    if (!success && error && error.name !== "AbortError") {
      logger.error("Chat stream error", { anima: name, error: error.message, name: error.name });
    }
  }

  async function resumeActiveStream(animaName) {
    const tid = state.selectedThreadId || "default";
    if (mgr.isStreamingFor(animaName, tid)) return;
    cancelQueueAutoSend(animaName, tid);

    ctx.controllers.renderer.renderChat();

    const smartScroll = () => !ctx.controllers.renderer.isUserDetached();
    const renderBubbleR = (msg, zone = "all") => {
      if (_isSelected(animaName, tid)) ctx.controllers.renderer.renderStreamingBubble(msg, zone);
    };

    let _rafPendingR = false;
    let _rafZoneR = "all";
    const _scheduleRenderR = (msg, zone = "text") => {
      if (!_rafPendingR) _rafZoneR = zone;
      else if (_rafZoneR !== zone) _rafZoneR = "all";
      if (_rafPendingR) return;
      _rafPendingR = true;
      const run = () => {
        _rafPendingR = false;
        const z = _rafZoneR;
        _rafZoneR = "all";
        renderBubbleR(msg, z);
      };
      if (typeof requestAnimationFrame === "function") requestAnimationFrame(run);
      else queueMicrotask(run);
    };

    let streamingMsg = null;
    let _resumeAnimator = null;
    let _resumeThinkingAnimator = null;
    let resumeBase = "";
    const isVisibleR = () => _isSelected(animaName, tid);
    const emitThink = (extra = {}) => emitThinkActivity({ anima: animaName, threadId: tid, msg: streamingMsg, ...extra });
    const syncAvatar = () => { if (isVisibleR()) syncThinkAvatar(_streamBubble(streamingMsg), streamingMsg); };

    await mgr.resumeStream(animaName, tid, {
      callbacks: {
        onStreamCreated: msg => {
          streamingMsg = msg;
          restoreThink(msg);
          resumeBase = msg.text || "";
          _resumeAnimator = new TextAnimator({
            onUpdate: (displayText) => {
              if (!streamingMsg) return;
              streamingMsg._displayText = resumeBase + displayText;
              _scheduleRenderR(streamingMsg, "text");
            },
          });
          _resumeAnimator.start();
          ctx.controllers.renderer.renderChat(smartScroll());
          updateSendButton();
          emitThink();
        },
        onSlotWait: ({ waiting }) => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.waiting = waiting;
          renderBubbleR(streamingMsg, "tools");
          emitThink();
        },
        onTextDelta: text => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.text += text;
          if (_resumeAnimator) _resumeAnimator.push(text);
          if (thinkOnText(streamingMsg)) {
            renderBubbleR(streamingMsg, "tools");
            syncAvatar();
            emitThink();
          }
        },
        onToolStart: (toolName, detail) => {
          if (!streamingMsg?.streaming) return;
          const { moved } = thinkToolStart(streamingMsg, toolName, detail?.tool_id);
          if (moved) {
            resumeBase = "";
            if (_resumeAnimator) _resumeAnimator.start();
          }
          streamingMsg.activeTool = toolName;
          renderBubbleR(streamingMsg, moved ? "all" : "tools");
          syncAvatar();
          emitThink();
        },
        onToolDetail: (toolName, detailText, info) => {
          if (!streamingMsg?.streaming) return;
          thinkToolDetail(streamingMsg, info?.tool_id, detailText);
          renderBubbleR(streamingMsg, "tools");
        },
        onToolEnd: (detail) => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.activeTool = null;
          thinkToolEnd(streamingMsg, detail);
          renderBubbleR(streamingMsg, "tools");
          emitThink();
        },
        onThinkingStart: () => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.thinkingText = ""; streamingMsg.thinking = true;
          _resumeThinkingAnimator = new TextAnimator({
            onUpdate: (displayText) => {
              if (!streamingMsg) return;
              streamingMsg._displayThinkingText = displayText;
              _scheduleRenderR(streamingMsg, "thinking");
            },
          });
          _resumeThinkingAnimator.start();
          renderBubbleR(streamingMsg, "thinking");
        },
        onThinkingDelta: text => {
          if (!streamingMsg?.streaming) return;
          streamingMsg.thinkingText = (streamingMsg.thinkingText || "") + text;
          if (_resumeThinkingAnimator) _resumeThinkingAnimator.push(text);
        },
        onThinkingEnd: () => {
          if (!streamingMsg?.streaming) return;
          if (_resumeThinkingAnimator) { _resumeThinkingAnimator.flush(); _resumeThinkingAnimator = null; }
          delete streamingMsg._displayThinkingText;
          streamingMsg.thinking = false;
          renderBubbleR(streamingMsg, "thinking");
        },
        onError: ({ message: errorMsg }) => {
          if (_resumeAnimator) _resumeAnimator.flush();
          if (_resumeThinkingAnimator) { _resumeThinkingAnimator.flush(); _resumeThinkingAnimator = null; }
          thinkError(streamingMsg);
          emitThink();
          if (streamingMsg) { streamingMsg.text += `\n${t("chat.error_prefix")} ${errorMsg}`; delete streamingMsg._displayText; delete streamingMsg._displayThinkingText; streamingMsg.streaming = false; if (_isSelected(animaName, tid)) ctx.controllers.renderer.renderChat(smartScroll()); }
        },
        onContextUpdate: (ctxData) => { updateContextRing(ctxData, animaName); },
        onDone: (payload) => {
          const { summary, emotion, images: doneImages, files: doneFiles, thinkingSummary, contextUsageRatio, inputTokens, contextWindow, contextThreshold, interrupted } = payload || {};
          if (_resumeAnimator) _resumeAnimator.flush();
          if (_resumeThinkingAnimator) { _resumeThinkingAnimator.flush(); _resumeThinkingAnimator = null; }
          _settleDoneReply({
            streamingMsg, name: animaName, tid, isVisible: isVisibleR(),
            render: () => ctx.controllers.renderer.renderChat(smartScroll()), emitThink,
            summary, emotion, images: doneImages, files: doneFiles, thinkingSummary,
            contextUsageRatio, inputTokens, contextWindow, contextThreshold,
            interrupted: Boolean(interrupted), recordActivity: false, flashPane: false,
          });
        },
      },
      onFinally: () => {
        if (_resumeAnimator) { _resumeAnimator.stop(); _resumeAnimator = null; }
        if (_resumeThinkingAnimator) { _resumeThinkingAnimator.stop(); _resumeThinkingAnimator = null; }
        _finalizeStreamEnd({
          streamingMsg, name: animaName, tid, isVisible: isVisibleR(),
          render: () => ctx.controllers.renderer.renderChat(smartScroll()),
          emitThink, isResume: true, nameThread: false,
        });
      },
    });

    if (streamingMsg) {
      updateSendButton();
      ctx.controllers.anima.renderAnimaTabs();
      ctx.controllers.thread.renderThreadTabs();
      ctx.controllers.renderer.renderChat();
    }
  }

  return {
    submitChat, sendChat, resumeActiveStream,
    stopStreaming, addToQueue,
    showPendingIndicator, hidePendingIndicator,
    updateSendButton, updateContextRing, restoreContextRing,
    clearStoppedQueue, sendStoppedQueue, sendQueueItemNow, editQueueItem,
    scheduleQueueAutoSend, handleSteerItem,
  };
}
