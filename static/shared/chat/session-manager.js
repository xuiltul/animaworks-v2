// ── Chat Session Manager ──────────────────────
// Unified session manager for all chat consumers (Chat Page, Workspace, Legacy).
// Singleton EventTarget; manages anima:thread → ChatSession map.

import {
  keptHistoryState, createHistoryState, applyHistoryData, mergePolledHistory, hasHistoryContent, hasFeedConversation,
} from "./history-loader.js";
import { newestHistoryTs, unsettledMessages } from "./live-messages.js";
import { api } from "../../modules/api.js";

// Older feed pages fetched without asking while the loaded ones hold no
// conversation. A page can take seconds on a busy Anima's log, so both bounds matter.
const CONVERSATION_AUTOLOAD_MAX_PAGES = 3;
const CONVERSATION_AUTOLOAD_MAX_MS = 30000;

function _ms(value) {
  if (typeof value === "number") return value;
  const ms = Date.parse(value || "");
  return Number.isNaN(ms) ? 0 : ms;
}

// ── ChatSession ──────────────────────

class ChatSession {
  constructor(animaName, threadId) {
    this.animaName = animaName;
    this.threadId = threadId;
    this.messages = [];
    this.historyState = createHistoryState();
    this._streamSeq = 0;
    this._streamingMsg = null;
    this._abortController = null;
    this._pendingQueue = [];
    this._prefetchedHistory = null;
    /** Epoch ms when the current stream started; null when idle. */
    this._streamingSince = null;
    this._stopping = null;
    this._streamDone = null;
    this._streamDoneResolve = null;
    this._steerChain = Promise.resolve();
    this._actionChain = Promise.resolve();
  }

  get isStreaming() {
    return Boolean(this._streamingMsg?.streaming);
  }

  nextStreamId() {
    return `${this.animaName}:${this.threadId}:${Date.now()}:${++this._streamSeq}`;
  }
}

// ── ChatSessionManager ──────────────────────

let _instance = null;

/**
 * @typedef {object} ManagerConfig
 * @property {function} streamChat - (animaName, body, signal, callbacks) => Promise
 * @property {function} fetchActiveStream - (animaName, threadId?) => Promise<object|null>
 * @property {function} fetchStreamProgress - (animaName, responseId) => Promise<object|null>
 * @property {function} getUser - () => string
 * @property {function} fetchHistory - (animaName, limit, before, threadId) => Promise<object>
 * @property {function} [interrupt] - (animaName, threadId) => Promise<object>
 * @property {function} [steer] - (animaName, threadId, message, images) => Promise<object>
 * @property {function} [rewind] - (animaName, threadId, ts, text) => Promise<object>
 * @property {number} [stopTimeoutMs]
 * @property {number} [stopRetryMs]
 */

export class ChatSessionManager extends EventTarget {
  /** @type {Map<string, ChatSession>} */
  #sessions = new Map();
  /** @type {ManagerConfig|null} */
  #config = null;

  static getInstance() {
    if (!_instance) _instance = new ChatSessionManager();
    return _instance;
  }

  static resetInstance() {
    _instance = null;
  }

  /**
   * One-time configuration with shared dependencies.
   * @param {ManagerConfig} config
   */
  configure(config) {
    this.#config = config;
  }

  // ── Session Management ──────────────────────

  #key(anima, thread) {
    return `${anima}:${thread}`;
  }

  getSession(anima, thread = "default") {
    const key = this.#key(anima, thread);
    if (!this.#sessions.has(key)) {
      this.#sessions.set(key, new ChatSession(anima, thread));
    }
    return this.#sessions.get(key);
  }

  hasSession(anima, thread = "default") {
    return this.#sessions.has(this.#key(anima, thread));
  }

  destroySession(anima, thread = "default") {
    const key = this.#key(anima, thread);
    const session = this.#sessions.get(key);
    if (!session) return;
    if (session._abortController) session._abortController.abort();
    session._streamingMsg = null;
    session._pendingQueue.length = 0;
    this.#sessions.delete(key);
  }

  destroyAllForAnima(anima) {
    for (const key of [...this.#sessions.keys()]) {
      if (key.startsWith(`${anima}:`)) {
        this.destroySession(anima, key.split(":").slice(1).join(":"));
      }
    }
  }

  // ── Message Management ──────────────────────

  getMessages(anima, thread = "default") {
    return this.getSession(anima, thread).messages;
  }

  setMessages(anima, thread, messages) {
    this.getSession(anima, thread).messages = messages;
  }

  addMessage(anima, thread, msg) {
    const session = this.getSession(anima, thread);
    session.messages.push(msg);
    this.#dispatch("messages-changed", { anima, thread });
  }

  keepOnlyStreaming(anima, thread) {
    const session = this.getSession(anima, thread);
    session.messages = session.messages.filter(m => m.streaming);
  }

  // ── History Management ──────────────────────

  getHistoryState(anima, thread = "default") {
    return this.getSession(anima, thread).historyState;
  }

  setHistoryState(anima, thread, hs) {
    this.getSession(anima, thread).historyState = hs;
  }

  /** Show a page kept on this device until the server's arrives. */
  showKeptHistory(anima, thread, data) {
    const session = this.getSession(anima, thread);
    if (!Array.isArray(data?.items) || hasHistoryContent(session.historyState)) return false;
    const kept = keptHistoryState(data);
    if (!hasHistoryContent(kept)) return false;
    session.historyState = kept;
    return true;
  }

  async loadHistory(anima, thread = "default", limit = 50, fetchHistory = null) {
    const session = this.getSession(anima, thread);
    const previous = session.historyState;
    session._prefetchedHistory = null;
    // Reloading a conversation that is already on screen must not blank it.
    const reload = hasHistoryContent(previous);
    if (!reload) session.historyState = { ...createHistoryState(), loading: true };
    this.#dispatch("history-loading", { anima, thread });

    try {
      const data = await (fetchHistory || this.#config.fetchHistory)(anima, limit, null, thread);
      if (reload) {
        // Older pages the reader has already opened stay.
        const { merged } = mergePolledHistory(session.historyState, data);
        session.historyState = merged;
        session.historyState.loadFailed = false;
        this.pruneSettled(anima, thread);
        this.#dispatch("history-loaded", { anima, thread });
        return session.historyState;
      }
      session.historyState = createHistoryState();
      applyHistoryData(session.historyState, data);
      // Only a successful fetch can tell "no history" from "not fetched yet".
      session.historyState.loaded = true;
    } catch {
      // A failed fetch says nothing about the history: keep what was already
      // on screen, and otherwise report the failure instead of looking empty.
      if (!reload) session.historyState = { ...createHistoryState(), loadFailed: true };
      else session.historyState.loadFailed = true;
    }
    this.#dispatch("history-loaded", { anima, thread });
    return session.historyState;
  }

  async loadMoreHistory(anima, thread = "default", limit = 50, fetchHistory = null) {
    const session = this.getSession(anima, thread);
    const hs = session.historyState;
    if (!hs || !hs.hasMore || hs.loading || hs.stale) return;

    hs.loading = true;
    hs.olderFailed = false;
    this.#dispatch("history-loading", { anima, thread });

    try {
      const fetcher = fetchHistory || this.#config.fetchHistory;
      const prefetched = session._prefetchedHistory;
      const usePrefetched = prefetched?.before === hs.nextBefore && prefetched.fetchHistory === fetcher;
      if (prefetched && !usePrefetched) session._prefetchedHistory = null;
      const data = usePrefetched
        ? await prefetched.promise
        : await fetcher(anima, limit, hs.nextBefore, thread);
      if (usePrefetched) session._prefetchedHistory = null;
      applyHistoryData(hs, data, { prepend: true });
    } catch {
      session._prefetchedHistory = null;
      // hasMore stays true: the older pages still exist and can be retried.
      hs.olderFailed = true;
    }
    hs.loading = false;
    this.#dispatch("history-loaded", { anima, thread });
  }

  /**
   * Load older feed pages until a conversation message appears, within bounds.
   * A busy Anima's newest page can be nothing but background work.
   *
   * @param {string} anima
   * @param {string} [thread]
   * @param {object} [options]
   * @param {number} [options.limit]
   * @param {function} [options.fetchHistory]
   * @param {number} [options.maxPages]
   * @param {number} [options.maxMs]
   * @param {function} [options.shouldContinue] - Checked before each page
   * @param {function} [options.onProgress] - Called as each page starts and ends
   * @returns {Promise<number>} Pages loaded
   */
  async loadUntilConversation(anima, thread = "default", options = {}) {
    const {
      limit = 50, fetchHistory = null,
      maxPages = CONVERSATION_AUTOLOAD_MAX_PAGES, maxMs = CONVERSATION_AUTOLOAD_MAX_MS,
      shouldContinue = () => true, onProgress = null,
    } = options;
    const session = this.getSession(anima, thread);
    const deadline = Date.now() + maxMs;
    let pages = 0;
    while (pages < maxPages && Date.now() < deadline && shouldContinue()) {
      const hs = session.historyState;
      if (!hs.isFeed || !hs.hasMore || !hs.nextBefore || hs.loading || hs.stale || hs.olderFailed || hasFeedConversation(hs)) break;
      const loading = this.loadMoreHistory(anima, thread, limit, fetchHistory);
      onProgress?.();
      await loading;
      pages += 1;
      onProgress?.();
    }
    return pages;
  }

  prefetchMoreHistory(anima, thread = "default", limit = 50, fetchHistory = null) {
    const session = this.getSession(anima, thread);
    const hs = session.historyState;
    if (!hs?.hasMore || hs.loading || hs.stale || !hs.nextBefore) return null;
    const fetcher = fetchHistory || this.#config.fetchHistory;
    if (session._prefetchedHistory?.before === hs.nextBefore
        && session._prefetchedHistory.fetchHistory === fetcher) return session._prefetchedHistory.promise;

    const before = hs.nextBefore;
    const promise = fetcher(anima, limit, before, thread);
    session._prefetchedHistory = { before, fetchHistory: fetcher, promise };
    promise.catch(() => {
      if (session._prefetchedHistory?.before === before) session._prefetchedHistory = null;
    });
    return promise;
  }

  mergePolledHistory(anima, thread, pollData) {
    const session = this.getSession(anima, thread);
    const prev = session.historyState;
    const { changed, merged } = mergePolledHistory(prev, pollData);
    if (changed) {
      session.historyState = merged;
      this.pruneSettled(anima, thread);
    }
    return { changed };
  }

  /**
   * Forget live messages the history now holds, so a long conversation does not
   * keep every message twice.
   */
  pruneSettled(anima, thread = "default") {
    const session = this.getSession(anima, thread);
    // The reply being streamed is paired with the message before it.
    if (session.isStreaming) return;
    session.messages = unsettledMessages(session.messages, session.historyState.sessions);
  }

  // ── Pending Queue ──────────────────────

  getPendingQueue(anima, thread = "default") {
    return this.getSession(anima, thread)._pendingQueue;
  }

  enqueue(anima, thread, item) {
    this.getSession(anima, thread)._pendingQueue.push(item);
    this.#dispatch("queue-changed", { anima, thread });
  }

  dequeue(anima, thread) {
    const q = this.getSession(anima, thread)._pendingQueue;
    const item = q.shift();
    this.#dispatch("queue-changed", { anima, thread });
    return item;
  }

  removeFromQueue(anima, thread, index) {
    const q = this.getSession(anima, thread)._pendingQueue;
    if (index >= 0 && index < q.length) {
      const removed = q.splice(index, 1)[0];
      this.#dispatch("queue-changed", { anima, thread });
      return removed;
    }
    return undefined;
  }

  insertQueue(anima, thread, index, item) {
    const q = this.getSession(anima, thread)._pendingQueue;
    const at = Math.max(0, Math.min(index, q.length));
    q.splice(at, 0, item);
    this.#dispatch("queue-changed", { anima, thread });
    return item;
  }

  unshiftQueue(anima, thread, item) {
    return this.insertQueue(anima, thread, 0, item);
  }

  clearQueue(anima, thread) {
    this.getSession(anima, thread)._pendingQueue.length = 0;
    this.#dispatch("queue-changed", { anima, thread });
  }

  // ── Streaming ──────────────────────

  isStreamingForAnima(anima) {
    for (const [key, session] of this.#sessions) {
      if (key.startsWith(`${anima}:`) && session.isStreaming) return true;
    }
    return false;
  }

  isAnyStreaming() {
    return [...this.#sessions.values()].some((session) => session.isStreaming);
  }

  isStreamingFor(anima, thread = "default") {
    const key = this.#key(anima, thread);
    const session = this.#sessions.get(key);
    return session ? session.isStreaming : false;
  }

  /**
   * Epoch ms when the current stream for anima:thread started, or null when
   * not streaming. Used by pollers to bypass the streaming guard when a stream
   * has been "in progress" for suspiciously long (stuck SSE fail-safe).
   */
  getStreamingSince(anima, thread = "default") {
    const session = this.#sessions.get(this.#key(anima, thread));
    if (!session?.isStreaming) return null;
    return session._streamingSince ?? null;
  }

  getStreamingContext(anima) {
    for (const [key, session] of this.#sessions) {
      if (key.startsWith(`${anima}:`) && session.isStreaming) {
        return { thread: session.threadId, streamingMsg: session._streamingMsg };
      }
    }
    return null;
  }

  getAbortController(anima, thread = "default") {
    return this.getSession(anima, thread)._abortController;
  }

  #beginStream(session) {
    let resolveDone;
    const done = new Promise((resolve) => { resolveDone = resolve; });
    session._streamDone = done;
    session._streamDoneResolve = resolveDone;
    return () => {
      if (session._streamDoneResolve === resolveDone) session._streamDoneResolve = null;
      resolveDone();
    };
  }

  #waitForDoneOrDelay(done, ms) {
    if (ms <= 0) return Promise.resolve(false);
    if (!done) return new Promise((resolve) => { setTimeout(() => resolve(false), ms); });
    return new Promise((resolve) => {
      let settled = false;
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        resolve(false);
      }, ms);
      done.then(() => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(true);
      });
    });
  }

  #interrupt(anima, thread) {
    const fn = this.#config?.interrupt;
    if (typeof fn === "function") return fn(anima, thread);
    return api(
      `/api/animas/${encodeURIComponent(anima)}/interrupt?thread_id=${encodeURIComponent(thread)}`,
      { method: "POST" },
    );
  }

  #activeFor(active, thread) {
    if (!active) return false;
    if (active.status && active.status !== "streaming") return false;
    if (active.thread_id && active.thread_id !== thread) return false;
    return true;
  }

  /**
   * Stop only this thread: interrupt on the server, wait for SSE to finish,
   * retry while it is still alive, and abort/verify after the timeout.
   */
  stop(anima, thread = "default", options = {}) {
    const session = this.getSession(anima, thread);
    if (session._stopping) return session._stopping;
    if (!session.isStreaming) return Promise.resolve(true);

    const timeoutMs = options.timeoutMs ?? this.#config?.stopTimeoutMs ?? 8000;
    const retryMs = options.retryMs ?? this.#config?.stopRetryMs ?? 1000;
    let resolveStop;
    const promise = new Promise((resolve) => { resolveStop = resolve; });
    const stoppingMsg = session._streamingMsg;
    session._stopping = promise;
    this.#dispatch("stream-state-changed", { anima, thread, isStreaming: true, stopping: true });

    void (async () => {
      let stopped = false;
      try {
        const start = Date.now();
        const done = session._streamDone;
        let timedOut = false;
        while (session.isStreaming) {
          const remaining = timeoutMs - (Date.now() - start);
          if (remaining <= 0) { timedOut = true; break; }
          try {
            await this.#interrupt(anima, thread);
          } catch {
            // Network errors are retried until the deadline.
          }
          if (!session.isStreaming) { stopped = true; break; }
          const waitMs = Math.min(retryMs, timeoutMs - (Date.now() - start));
          if (waitMs <= 0) { timedOut = true; break; }
          await this.#waitForDoneOrDelay(done, waitMs);
          if (!session.isStreaming) { stopped = true; break; }
        }
        if (timedOut || session.isStreaming) {
          try { session._abortController?.abort(); } catch { /* already gone */ }
          // Let an abort rejection settle without adding a timer fake clocks must advance.
          await Promise.resolve();
          await Promise.resolve();
          let active = null;
          if (typeof this.#config?.fetchActiveStream === "function") {
            try { active = await this.#config.fetchActiveStream(anima, thread); } catch { active = null; }
          }
          const activeStreaming = this.#activeFor(active, thread);
          if (!activeStreaming) {
            if (session.isStreaming) {
              const msg = session._streamingMsg;
              if (msg) {
                msg.streaming = false;
                msg.interrupted = true;
                msg.activeTool = null;
              }
              session._streamingMsg = null;
              session._streamingSince = null;
              session._abortController = null;
              const resolveDone = session._streamDoneResolve;
              session._streamDoneResolve = null;
              resolveDone?.();
              this.#dispatch("stream-state-changed", { anima, thread, isStreaming: false });
              if (msg) this.#dispatch("messages-changed", { anima, thread, stopped: true });
            }
            stopped = true;
          } else {
            stopped = false;
          }
        } else {
          stopped = true;
        }
      } finally {
        if (stopped && stoppingMsg) {
          const wasInterrupted = Boolean(stoppingMsg.interrupted);
          stoppingMsg.streaming = false;
          stoppingMsg.activeTool = null;
          stoppingMsg.interrupted = true;
          if (!wasInterrupted) this.#dispatch("messages-changed", { anima, thread, stopped: true });
        }
        session._stopping = null;
        this.#dispatch("stream-state-changed", { anima, thread, isStreaming: session.isStreaming, stopping: false });
        resolveStop(stopped);
      }
    })();
    return promise;
  }

  isStoppingFor(anima, thread = "default") {
    return Boolean(this.#sessions.get(this.#key(anima, thread))?._stopping);
  }

  getStoppingPromise(anima, thread = "default") {
    return this.#sessions.get(this.#key(anima, thread))?._stopping || null;
  }

  async waitForStreamEnd(anima, thread = "default") {
    const session = this.getSession(anima, thread);
    const stopping = session._stopping;
    if (stopping) {
      const stopped = await stopping;
      if (!stopped && !session.isStreaming) return true;
    }
    if (!session.isStreaming) return true;
    const done = session._streamDone;
    if (done) await done;
    return !session.isStreaming;
  }

  async steer(anima, thread, message, images = [], options = {}) {
    const session = this.getSession(anima, thread);
    const run = async () => {
      const fn = this.#config?.steer;
      let res;
      if (typeof fn === "function") {
        res = await fn(anima, thread, message, images, options);
      } else {
        const body = { thread_id: thread, message };
        if (images.length > 0) body.images = images;
        res = await api(`/api/animas/${encodeURIComponent(anima)}/chat/steer`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(body),
        });
      }
      if (res?.status === "steered") {
        this.recordSteerMessage(anima, thread, {
          message,
          ts: res.ts,
          images: options.displayImages,
          files: options.displayFiles,
          sentImages: images,
        });
      }
      return res;
    };
    const task = session._steerChain.then(run, run);
    session._steerChain = task.then(() => undefined, () => undefined);
    return task;
  }

  recordSteerMessage(anima, thread, payload = {}) {
    const session = this.getSession(anima, thread);
    const { message = "", ts = "", images = [], files = [], sentImages = [] } = payload;
    if (ts) {
      const existing = session.messages.find((m) => m.ts === ts || (m.steered && m._steerTs === ts));
      if (existing) {
        // The stream may announce the message before the request that carried its images returns.
        if (images?.length && !existing.images?.length) {
          existing.images = images;
          existing._steerImages = sentImages;
          this.#dispatch("messages-changed", { anima, thread, steered: true });
        }
        return existing;
      }
    }
    const now = new Date().toISOString();
    const msg = {
      role: "user", text: message, images: images || [], files: files || [],
      timestamp: ts || now, steered: true, steerPending: true, source_key: "chat",
      _steerImages: sentImages,
    };
    if (ts) {
      msg.ts = ts;
      msg._steerTs = ts;
    }
    let insertAt = session.messages.length;
    if (session._streamingMsg) {
      const idx = session.messages.indexOf(session._streamingMsg);
      if (idx >= 0) insertAt = idx;
    } else {
      for (let i = session.messages.length - 1; i >= 0; i--) {
        if (session.messages[i]?.role === "assistant" && session.messages[i]?.streaming === false) {
          insertAt = i;
          break;
        }
      }
    }
    session.messages.splice(insertAt, 0, msg);
    this.#dispatch("messages-changed", { anima, thread, steered: true });
    return msg;
  }

  markSteerRead(anima, thread, ts = "") {
    const session = this.getSession(anima, thread);
    let changed = false;
    for (const msg of session.messages) {
      if (!msg.steered || !msg.steerPending) continue;
      if (ts && msg.ts !== ts && msg._steerTs !== ts) continue;
      delete msg.steerPending;
      msg.steerRead = true;
      changed = true;
      if (ts) break;
    }
    if (changed) this.#dispatch("messages-changed", { anima, thread, steered: true });
    return changed;
  }

  /** The reply ended before reading this message, so it waits in the queue to be sent again. */
  requeueLostSteer(anima, thread, { message = "", ts = "" } = {}) {
    const session = this.getSession(anima, thread);
    const msg = session.messages.find((m) => m.steered && (m.ts === ts || m._steerTs === ts));
    session._lostSteers = session._lostSteers || [];
    if (session._lostSteers.some((item) => item.ts === ts && item.text === message)) return;
    session._lostSteers.push({ ts, text: message });
    // It shows in the queue instead of the talk, so it never appears twice.
    if (msg) session.messages.splice(session.messages.indexOf(msg), 1);
    // Several lost messages arrive oldest first and keep that order ahead of the queue.
    const queue = this.getPendingQueue(anima, thread);
    const at = queue.filter((item) => item.lostSteer).length;
    this.insertQueue(anima, thread, at, {
      text: message, images: msg?._steerImages || [], displayImages: msg?.images || [],
      files: [], displayFiles: [], lostSteer: true,
    });
    this.#dispatch("messages-changed", { anima, thread, steered: true });
  }

  /** True for a stored message that never reached the Anima and went back to the queue. */
  isLostSteer(anima, thread, message) {
    const lost = this.getSession(anima, thread)._lostSteers;
    if (!lost?.length || !message || message.role === "assistant") return false;
    const text = String(message.content ?? message.text ?? "").trim();
    return lost.some((item) => item.text.trim() === text && Math.abs(_ms(message.ts) - _ms(item.ts)) < 2000);
  }

  async rewind(anima, thread, ts, text) {
    const fn = this.#config?.rewind;
    if (typeof fn === "function") return fn(anima, thread, ts, text);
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
  }

  async serializeAction(anima, thread = "default", task) {
    const session = this.getSession(anima, thread);
    const run = () => Promise.resolve().then(task);
    const p = session._actionChain.then(run, run);
    session._actionChain = p.then(() => undefined, () => undefined);
    return p;
  }

  /**
   * Remove the target message and everything after it from on-screen history
   * and live messages after a successful rewind.
   */
  removeFromConversation(anima, thread = "default", ts, liveMessage = null) {
    const session = this.getSession(anima, thread);
    const targetMs = _ms(ts);
    const hs = session.historyState;
    if (hs) {
      if (hs.isFeed && Array.isArray(hs.feedItems)) {
        const kept = hs.feedItems.filter((item) => {
          if (!item) return false;
          if (item.kind === "message" && item.message) {
            const itemTs = item.message.ts || "";
            return !itemTs || _ms(itemTs) < targetMs;
          }
          const start = _ms(item.from_ts || item.ts || item.timestamp || "");
          const end = _ms(item.to_ts || item.ts || item.timestamp || start);
          return !end || end < targetMs;
        });
        hs.feedItems = kept;
        hs.sessions = kept
          .filter((item) => item?.kind === "message" && item.message)
          .map((item) => ({
            session_start: item.message.ts || "",
            session_end: item.message.ts || "",
            trigger: "chat",
            messages: [item.message],
          }));
      } else if (Array.isArray(hs.sessions)) {
        hs.sessions = hs.sessions
          .map((s) => ({
            ...s,
            messages: (s.messages || []).filter((m) => {
              const itemTs = m.ts || m.timestamp || "";
              return !itemTs || _ms(itemTs) < targetMs;
            }),
          }))
          .filter((s) => (s.messages?.length || 0) > 0);
      }
    }

    const msgs = session.messages;
    let idx = -1;
    if (liveMessage) idx = msgs.indexOf(liveMessage);
    if (idx < 0 && ts) {
      idx = msgs.findIndex((m) => m.role === "user" && (m.ts === ts || m._steerTs === ts));
    }
    if (idx >= 0) {
      msgs.splice(idx);
    } else if (targetMs) {
      session.messages = msgs.filter((m) => {
        if (m.role === "user" && ts && (m.ts === ts || m._steerTs === ts)) return false;
        const itemTs = m.ts || m.timestamp || "";
        return !itemTs || _ms(itemTs) < targetMs;
      });
    }
    this.pruneSettled(anima, thread);
    this.#dispatch("messages-changed", { anima, thread, rewind: true });
  }

  /**
   * Send a chat message via SSE streaming.
   * Manages session state; UI updates are injected via callbacks.
   *
   * @param {string} anima
   * @param {string} thread
   * @param {string} text
   * @param {object} options
   * @param {Array}  [options.images] - Base64 images for API
   * @param {Array}  [options.displayImages] - Display images for chat bubble
   * @param {object} [options.callbacks] - SSE event callbacks (onTextDelta, onDone, etc.)
   * @param {function} [options.onFinally]
   * @returns {Promise<{ streamingMsg, success, queued, error }>}
   */
  async sendChat(anima, thread, text, options = {}) {
    const { images = [], displayImages = [], files = [], displayFiles = [], callbacks = {}, onFinally, model, effort } = options;

    const session = this.getSession(anima, thread);
    if (session.isStreaming) {
      this.enqueue(anima, thread, { text, images, displayImages, files, displayFiles });
      return { streamingMsg: null, success: false, queued: true };
    }
    const streamId = session.nextStreamId();
    const sendTs = new Date().toISOString();
    const user = this.#config.getUser();

    const userMessage = {
      role: "user", text, images: displayImages, files: displayFiles, timestamp: sendTs, afterTs: newestHistoryTs(session.historyState),
    };
    session.messages.push(userMessage);

    const streamingMsg = {
      role: "assistant", text: "", streaming: true, activeTool: null,
      timestamp: sendTs, thinkingText: "", thinking: false, streamId,
      to_person: user,
      source_key: "chat",
    };
    session.messages.push(streamingMsg);
    session._streamingMsg = streamingMsg;
    session._streamingSince = Date.now();
    session._abortController = new AbortController();

    const finishStreamDone = this.#beginStream(session);
    // Deliver streamingMsg synchronously before async streaming starts
    // so callbacks can reference it without TDZ errors.
    callbacks.onStreamCreated?.(streamingMsg);

    this.#dispatch("messages-changed", { anima, thread, streamingMsg });
    this.#dispatch("stream-state-changed", { anima, thread, isStreaming: true });

    try {
      const bodyObj = { message: text || "", from_person: user, thread_id: thread };
      if (images.length > 0) bodyObj.images = images;
      if (files.length > 0) bodyObj.files = files;
      if (model) bodyObj.model = model;
      if (effort) bodyObj.effort = effort;

      const streamCallbacks = {
        ...callbacks,
        onStreamStart: (data) => {
          if (Array.isArray(data?.files) && data.files.length > 0) {
            userMessage.files = data.files;
            callbacks.onFilesReady?.(data.files);
          }
          callbacks.onStreamStart?.(data);
        },
        onSteered: (payload) => {
          this.recordSteerMessage(anima, thread, { message: payload.message, ts: payload.ts });
          callbacks.onSteered?.(payload);
        },
        onSteerRead: (payload) => {
          this.markSteerRead(anima, thread, payload.ts);
          callbacks.onSteerRead?.(payload);
        },
        onSteerLost: (payload) => {
          this.requeueLostSteer(anima, thread, payload);
          callbacks.onSteerLost?.(payload);
        },
      };

      await this.#config.streamChat(
        anima, JSON.stringify(bodyObj), session._abortController.signal, streamCallbacks,
      );
      return { streamingMsg, success: true };
    } catch (err) {
      if (err.name === "AbortError") {
        callbacks.onAbort?.();
      } else {
        callbacks.onError?.({ message: err.message });
      }
      return { streamingMsg, success: false, error: err };
    } finally {
      const isCurrent = session._streamingMsg === streamingMsg;
      if (isCurrent) {
        session._streamingMsg = null;
        session._streamingSince = null;
        session._abortController = null;
        this.#dispatch("stream-state-changed", { anima, thread, isStreaming: false });
      }
      try {
        if (isCurrent || !session._streamingMsg) onFinally?.();
      } finally {
        finishStreamDone();
      }
    }
  }

  /**
   * Resume an active stream (page reload recovery).
   *
   * @param {string} anima
   * @param {string} thread
   * @param {object} options
   * @param {object} [options.callbacks] - SSE event callbacks
   * @param {function} [options.onProgress] - Called with recovered progress before resume
   * @param {function} [options.onFinally]
   * @returns {Promise<{ streamingMsg, success }>}
   */
  async resumeStream(anima, thread, options = {}) {
    const { callbacks = {}, onProgress, onFinally } = options;
    const session = this.getSession(anima, thread);
    if (session.isStreaming) return { streamingMsg: null, success: false };

    let streamingMsg = null;
    let finishStreamDone = null;
    try {
      const active = await this.#config.fetchActiveStream(anima, thread);
      if (!active || active.status !== "streaming") return { streamingMsg: null, success: false };

      const progress = await this.#config.fetchStreamProgress(anima, active.response_id);
      if (!progress) return { streamingMsg: null, success: false };

      onProgress?.({ progress, responseId: active.response_id });

      const streamId = session.nextStreamId();
      streamingMsg = {
        role: "assistant", text: progress.full_text || "", streaming: true,
        activeTool: progress.active_tool || null,
        toolHistory: progress.tool_history || [],
        timestamp: new Date().toISOString(),
        thinkingText: "", thinking: false, streamId,
        to_person: this.#config.getUser(),
        source_key: "chat",
      };
      session.messages.push(streamingMsg);
      session._streamingMsg = streamingMsg;
      session._streamingSince = Date.now();
      session._abortController = new AbortController();
      finishStreamDone = this.#beginStream(session);

      // Deliver streamingMsg synchronously before async streaming starts
      callbacks.onStreamCreated?.(streamingMsg);

      this.#dispatch("messages-changed", { anima, thread, streamingMsg });
      this.#dispatch("stream-state-changed", { anima, thread, isStreaming: true });

      const user = this.#config.getUser();
      const resumeBody = JSON.stringify({
        message: "", from_person: user,
        resume: active.response_id,
        last_event_id: progress.last_event_id || "",
      });
      const resumeCallbacks = {
        ...callbacks,
        onSteered: (payload) => {
          this.recordSteerMessage(anima, thread, { message: payload.message, ts: payload.ts });
          callbacks.onSteered?.(payload);
        },
        onSteerRead: (payload) => {
          this.markSteerRead(anima, thread, payload.ts);
          callbacks.onSteerRead?.(payload);
        },
        onSteerLost: (payload) => {
          this.requeueLostSteer(anima, thread, payload);
          callbacks.onSteerLost?.(payload);
        },
      };

      await this.#config.streamChat(
        anima, resumeBody, session._abortController.signal, resumeCallbacks,
      );
      return { streamingMsg, success: true };
    } catch (err) {
      if (err.name !== "AbortError") {
        callbacks.onError?.({ message: err.message });
      }
      return { streamingMsg: null, success: false, error: err };
    } finally {
      if (!streamingMsg) {
        onFinally?.();
      } else {
        const isCurrent = session._streamingMsg === streamingMsg;
        if (isCurrent) {
          session._streamingMsg = null;
          session._streamingSince = null;
          session._abortController = null;
          this.#dispatch("stream-state-changed", { anima, thread, isStreaming: false });
        }
        try {
          if (isCurrent || !session._streamingMsg) onFinally?.();
        } finally {
          finishStreamDone?.();
        }
      }
    }
  }

  /**
   * Stop streaming for a specific anima (client abort + server interrupt).
   */
  stopStreaming(anima) {
    for (const [key, session] of this.#sessions) {
      if (key.startsWith(`${anima}:`) && session._abortController) {
        session._abortController.abort();
      }
    }
    api(`/api/animas/${encodeURIComponent(anima)}/interrupt`, { method: "POST" }).catch(() => {});
  }

  /**
   * Abort streaming (client-side only, no server interrupt).
   */
  abortStreaming(anima) {
    for (const [key, session] of this.#sessions) {
      if (key.startsWith(`${anima}:`) && session._abortController) {
        session._abortController.abort();
      }
    }
  }

  // ── Event Dispatch ──────────────────────

  #dispatch(type, detail) {
    this.dispatchEvent(new CustomEvent(type, { detail }));
  }
}

export { mergePolledHistory, createHistoryState, applyHistoryData };
