// Chat flow: stop, steer, queue, editing and live/history settlement
// Run with: node --test tests/frontend/*.test.mjs
import { describe, it, afterEach } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const root = new URL("../../static/", import.meta.url);
const shared = new URL("../../static/shared/", import.meta.url);
const messages = JSON.parse(readFileSync(new URL("i18n/ja.json", root), "utf8"));
globalThis.__t = (key, vars = {}) => (messages[key] ?? key)
  .replace(/\{(\w+)\}/g, (_, name) => vars[name] ?? "");

/** Load a module with its own imports replaced by `header`. */
function load(path, header = "") {
  const source = readFileSync(new URL(path, shared), "utf8").replace(/^import\b[\s\S]*?;$/gm, "");
  return import(`data:text/javascript;base64,${Buffer.from(`${header}\n${source}`).toString("base64")}`);
}

// ── Minimal fake DOM for the frontend controllers ──────────────────────

class FakeClassList {
  constructor() { this.set = new Set(); }
  add(...names) { names.forEach((name) => this.set.add(name)); }
  remove(...names) { names.forEach((name) => this.set.delete(name)); }
  contains(name) { return this.set.has(name); }
  toggle(name, force) {
    const next = force === undefined ? !this.set.has(name) : Boolean(force);
    if (next) this.set.add(name); else this.set.delete(name);
    return next;
  }
  toString() { return [...this.set].join(" "); }
}

function camel(name) {
  return name.replace(/^data-/, "").replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
}

function decodeText(text) {
  return text.replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"')
    .replace(/&#39;/g, "'").replace(/&amp;/g, "&");
}

const VOID_TAGS = new Set(["img", "br", "input", "hr", "meta", "link"]);

function parseHtmlInto(rootEl, html) {
  const stack = [rootEl];
  const token = /<!--[\s\S]*?-->|<(\/?)([A-Za-z0-9]+)([^>]*?)(\/?)>|([^<]+)/g;
  let match;
  while ((match = token.exec(html))) {
    if (match[5] !== undefined) {
      const text = decodeText(match[5]);
      const current = stack[stack.length - 1];
      if (!current) continue;
      if (current.tagName === "textarea") current.value = (current.value || "") + text;
      else if (text.trim() || current.textContent) current.textContent += text;
      continue;
    }
    const closing = match[1] === "/";
    const tag = match[2].toLowerCase();
    if (closing) {
      if (stack.length > 1 && stack[stack.length - 1].tagName === tag) stack.pop();
      continue;
    }
    const el = rootEl.ownerDocument.createElement(tag);
    const attrRe = /([A-Za-z0-9_:-]+)(?:="([^"]*)")?/g;
    let attr;
    while ((attr = attrRe.exec(match[3]))) {
      el.setAttribute(attr[1], attr[2] === undefined ? "" : decodeText(attr[2]));
    }
    const parent = stack[stack.length - 1];
    parent.appendChild(el);
    if (!match[4] && !VOID_TAGS.has(tag)) stack.push(el);
  }
  return rootEl;
}

class FakeElement {
  constructor(tag, doc) {
    this.tagName = String(tag).toLowerCase();
    this.ownerDocument = doc;
    this.attributes = {};
    this.dataset = {};
    this.classList = new FakeClassList();
    this.style = {};
    this.children = [];
    this.childNodes = this.children;
    this.parentNode = null;
    this.listeners = new Map();
    this.hidden = false;
    this.disabled = false;
    this.value = undefined;
    this.textContent = "";
    this.title = "";
    this.scrollHeight = 0;
    this.selectionStart = 0;
    this.selectionEnd = 0;
    this._innerHTML = "";
  }
  get isConnected() {
    return Boolean(this.parentNode) || this === globalThis.document?.body;
  }
  get innerHTML() { return this._innerHTML; }
  set innerHTML(html) {
    this._innerHTML = String(html);
    this.children.length = 0;
    parseHtmlInto(this, this._innerHTML);
  }
  setAttribute(name, value) {
    const key = String(name);
    const val = String(value);
    this.attributes[key] = val;
    if (key.startsWith("data-")) this.dataset[camel(key)] = val;
    if (key === "class") {
      this.classList = new FakeClassList();
      val.split(/\s+/).filter(Boolean).forEach((name) => this.classList.add(name));
    }
    if (key === "hidden") this.hidden = true;
    if (key === "id") this.ownerDocument?._byId?.set(val, this);
  }
  getAttribute(name) {
    return Object.prototype.hasOwnProperty.call(this.attributes, name) ? this.attributes[name] : null;
  }
  removeAttribute(name) {
    delete this.attributes[name];
    if (name === "hidden") this.hidden = false;
  }
  appendChild(child) {
    if (child.parentNode) child.parentNode.removeChild(child);
    child.parentNode = this;
    this.children.push(child);
    return child;
  }
  removeChild(child) {
    const idx = this.children.indexOf(child);
    if (idx >= 0) this.children.splice(idx, 1);
    if (child.parentNode === this) child.parentNode = null;
    return child;
  }
  append(...nodes) {
    for (const node of nodes) {
      if (node?.childNodes && node.tagName === "TEMPLATE-CONTENT") {
        for (const child of [...node.childNodes]) this.appendChild(child);
      } else if (node) this.appendChild(node);
    }
  }
  insertBefore(child, ref) {
    if (child.parentNode) child.parentNode.removeChild(child);
    const idx = ref ? this.children.indexOf(ref) : -1;
    if (idx < 0) this.children.push(child); else this.children.splice(idx, 0, child);
    child.parentNode = this;
    return child;
  }
  remove() { this.parentNode?.removeChild(this); }
  contains(node) {
    let cur = node;
    while (cur) { if (cur === this) return true; cur = cur.parentNode; }
    return false;
  }
  closest(selector) {
    let cur = this;
    while (cur) { if (cur.matches?.(selector)) return cur; cur = cur.parentNode; }
    return null;
  }
  matches(selector) {
    return String(selector).split(",").some((part) => this._matchesCompound(part.trim()));
  }
  _matchesCompound(compound) {
    if (!compound) return false;
    let rest = compound;
    const tag = /^([A-Za-z0-9_-]+)/.exec(rest);
    if (tag) {
      if (this.tagName !== tag[1].toLowerCase()) return false;
      rest = rest.slice(tag[0].length);
    }
    const re = /\.([A-Za-z0-9_-]+)|\[([A-Za-z0-9_:-]+)(?:="([^"]*)")?\]/g;
    let match;
    while ((match = re.exec(rest))) {
      if (match[1]) {
        if (!this.classList.contains(match[1])) return false;
      } else {
        const name = match[2];
        const want = match[3];
        if (!Object.prototype.hasOwnProperty.call(this.attributes, name)) return false;
        if (want !== undefined && this.attributes[name] !== want) return false;
      }
    }
    return true;
  }
  querySelectorAll(selector) {
    const out = [];
    const visit = (el) => {
      for (const child of el.children) {
        if (child.matches(selector)) out.push(child);
        visit(child);
      }
    };
    visit(this);
    return out;
  }
  querySelector(selector) {
    return this.querySelectorAll(selector)[0] || null;
  }
  insertAdjacentHTML(_pos, html) {
    parseHtmlInto(this, String(html));
    this._innerHTML += String(html);
  }
  addEventListener(event, handler) {
    if (!this.listeners.has(event)) this.listeners.set(event, []);
    this.listeners.get(event).push(handler);
  }
  removeEventListener(event, handler) {
    const list = this.listeners.get(event) || [];
    const idx = list.indexOf(handler);
    if (idx >= 0) list.splice(idx, 1);
  }
  dispatch(event) {
    const key = event.type || event.key || "";
    for (const handler of [...(this.listeners.get(key) || [])]) {
      if (handler) handler.call(this, event);
    }
  }
  focus() {
    if (globalThis.document) globalThis.document.activeElement = this;
    for (const handler of this.listeners.get("focus") || []) handler.call(this, {});
  }
  blur() {
    if (globalThis.document && globalThis.document.activeElement === this) globalThis.document.activeElement = null;
    for (const handler of this.listeners.get("blur") || []) handler.call(this, {});
  }
  setSelectionRange(start, end) {
    this.selectionStart = start;
    this.selectionEnd = end;
  }
}

class FakeDocument {
  constructor() {
    this._byId = new Map();
    this.listeners = new Map();
    this.body = new FakeElement("body", this);
    this.activeElement = null;
  }
  createElement(tag) {
    if (String(tag).toLowerCase() === "template") {
      const el = new FakeElement("template", this);
      el.content = new FakeElement("TEMPLATE-CONTENT", this);
      el.innerHTML = "";
      Object.defineProperty(el, "innerHTML", {
        get: () => el._innerHTML,
        set: (html) => {
          el._innerHTML = String(html);
          el.content.children.length = 0;
          parseHtmlInto(el.content, el._innerHTML);
        },
      });
      return el;
    }
    return new FakeElement(tag, this);
  }
  getElementById(id) { return this._byId.get(id) || this.body.querySelector(`[id="${id}"]`); }
  querySelector(selector) { return this.body.querySelector(selector); }
  querySelectorAll(selector) { return this.body.querySelectorAll(selector); }
  addEventListener(event, handler) {
    if (!this.listeners.has(event)) this.listeners.set(event, []);
    this.listeners.get(event).push(handler);
  }
  removeEventListener(event, handler) {
    const list = this.listeners.get(event) || [];
    const idx = list.indexOf(handler);
    if (idx >= 0) list.splice(idx, 1);
  }
  dispatch(event) {
    for (const handler of [...(this.listeners.get(event.type || event.key || "") || [])]) handler.call(this, event);
  }
}

function fakeEnv() {
  const doc = new FakeDocument();
  globalThis.document = doc;
  globalThis.window = { getSelection: () => ({ isCollapsed: true, toString: () => "" }) };
  const store = new Map();
  globalThis.localStorage = {
    getItem: (key) => (store.has(key) ? store.get(key) : null),
    setItem: (key, value) => store.set(key, String(value)),
    removeItem: (key) => store.delete(key),
    clear: () => store.clear(),
  };
  return doc;
}

function makeEl(tag, attrs = {}, text = "") {
  const el = globalThis.document.createElement(tag);
  for (const [name, value] of Object.entries(attrs)) el.setAttribute(name, value);
  if (text) el.textContent = text;
  return el;
}

// ── Loaded modules ─────────────────────────────────────────────────────

const { newestHistoryTs, unsettledMessages } = await load("chat/live-messages.js");
const historyLoader = await load("chat/history-loader.js");
globalThis.__history = historyLoader;
globalThis.__live = { newestHistoryTs, unsettledMessages };

const { ChatSessionManager } = await load("chat/session-manager.js", `
  const { createHistoryState, applyHistoryData, mergePolledHistory, hasHistoryContent, hasFeedConversation } = globalThis.__history;
  const { newestHistoryTs, unsettledMessages } = globalThis.__live;
  const api = async () => { throw new Error("api is stubbed in tests"); };
  const basePath = "";`);

const editModule = await load("../pages/chat/edit-controller.js");

const streamingModule = await load("../pages/chat/streaming-controller.js", `
  const { saveDraft, clearDraft, chatInputMaxHeight, scheduleSaveChatUiState, threadEffort, CONSTANTS } = {
    saveDraft: () => {}, clearDraft: () => {}, chatInputMaxHeight: () => 260,
    scheduleSaveChatUiState: () => {}, threadEffort: () => "", CONSTANTS: { HISTORY_PAGE_SIZE: 50, TOOL_RESULT_TRUNCATE: 500 },
  };
  class TextAnimator {
    constructor(opts) { this.opts = opts; this.text = ""; }
    start() { this.text = ""; }
    push(chunk) { this.text += chunk; this.opts?.onUpdate?.(this.text); }
    flush() { if (this.text) this.opts?.onUpdate?.(this.text); }
    stop() {}
  }
  const stripThinkTags = (text) => ({ thinking: "", response: text || "" });
  const clearReplyTarget = (state) => { state.replyTarget = null; };
  const getReplyTarget = (state) => state.replyTarget || null;
  const needsNotificationApi = () => false;
  const quoteReplyMessage = (text) => text;
  const ensureThink = () => false;
  const restoreThink = () => {};
  const thinkOnText = () => false;
  const thinkToolStart = () => ({ moved: false });
  const thinkToolDetail = () => {};
  const thinkToolEnd = () => {};
  const thinkDone = (_msg, text) => text;
  const thinkError = () => {};
  const thinkStop = () => false;
  const emitThinkActivity = () => {};
  const syncThinkAvatar = () => {};
  const bindThinkingHandlers = () => {};
  const provisionalTitle = (text) => String(text || "").slice(0, 24);
  const applyRowEmotion = () => {};`);

const renderUtils = await load("chat/render-utils.js", `
  const t = globalThis.__t;
  const _escapeAttr = (value) => String(value);
  const api = async () => ({});
  const bustUrl = () => "";
  const setWorkOpen = () => {};
  const isWorkOpen = () => false;
  const createLongPressController = () => ({ destroy() {} });
  const faceUrl = () => "";
`);

const eventsModule = await load("../pages/chat/events-controller.js", `
  const saveDraft = () => {};
  const chatInputMaxHeight = () => 200;
  const clearReplyTarget = (state) => { state.replyTarget = null; };
  const setReplyTarget = (state, target) => { state.replyTarget = target; return target; };
  const getReplyTarget = (state) => state.replyTarget;
  const replyChipContent = (target) => ({ name: target?.name || "", quote: target?.text || "" });
  const replyRemovalKey = () => null;
`);

const createStreaming = streamingModule.createStreamingController;

function flush(rounds = 6) {
  let p = Promise.resolve();
  for (let i = 0; i < rounds; i += 1) p = p.then(() => undefined);
  return p;
}

function freshManager(config = {}) {
  ChatSessionManager.resetInstance();
  const manager = ChatSessionManager.getInstance();
  const ignoreAbort = config.streamIgnoreAbort === true;
  const env = {
    manager,
    active: [],
    ignoreAbort,
    interrupts: [],
    steers: [],
    rewinds: [],
    fetchActiveCalls: [],
    interruptImpl: async () => ({ status: "idle" }),
    steerImpl: async () => ({ status: "idle" }),
    rewindImpl: async () => ({ status: "ok", removed: 0 }),
    streamIgnoreAbort: ignoreAbort,
  };
  manager.configure({
    getUser: () => "human",
    fetchHistory: async () => ({ items: [], has_more: false }),
    fetchActiveStream: async (anima, thread) => {
      env.fetchActiveCalls.push({ anima, thread });
      return null;
    },
    fetchStreamProgress: async () => null,
    interrupt: async (anima, thread) => {
      env.interrupts.push({ anima, thread });
      return env.interruptImpl(anima, thread);
    },
    steer: async (anima, thread, message, images, options) => {
      env.steers.push({ anima, thread, message, images, options });
      return env.steerImpl(anima, thread, message, images, options);
    },
    rewind: async (anima, thread, ts, text) => {
      env.rewinds.push({ anima, thread, ts, text });
      return env.rewindImpl(anima, thread, ts, text);
    },
    streamChat: (anima, body, signal, callbacks) => new Promise((resolve, reject) => {
      const entry = {
        anima, body: JSON.parse(body), signal, callbacks, resolve, reject,
        aborted: false,
      };
      env.active.push(entry);
      if (ignoreAbort) return;
      signal?.addEventListener?.("abort", () => {
        entry.aborted = true;
        const err = new Error("aborted");
        err.name = "AbortError";
        reject(err);
      });
    }),
    stopTimeoutMs: 200,
    stopRetryMs: 10,
    ...config,
  });
  return env;
}

function finishEntry(entry, summary = "", interrupted = false) {
  entry.callbacks.onDone?.({ summary, interrupted });
  entry.resolve();
}

function findEntry(env, anima, thread = "default") {
  return [...env.active].reverse().find((entry) => entry.anima === anima && entry.body.thread_id === thread);
}

function stopMessageOf(manager, anima, thread = "default") {
  return manager.getSession(anima, thread)._streamingMsg;
}

// ── Tests: live messages and history settlement ────────────────────────

describe("live messages and director flow", () => {
  const at = (minute) => `2026-12-23T10:${String(minute).padStart(2, "0")}:00+09:00`;
  const history = (...items) => [{
    messages: items.map(([role, content, minute]) => ({ role, content, ts: at(minute) })),
  }];

  it("strips a server interrupted note so live and history do not duplicate", () => {
    const live = [
      { role: "user", text: "途中で止めて", timestamp: at(1), afterTs: at(1) },
      { role: "assistant", text: "ここまで", timestamp: at(1), interrupted: true },
    ];
    const sessions = history(
      ["human", "途中で止めて", 2],
      ["assistant", "ここまで\n(中断されました)", 2],
    );
    assert.deepEqual(unsettledMessages(live, sessions), []);
  });

  it("settles a steered reply stored before its steer message using the steer ts", () => {
    const live = [
      { role: "user", text: "最初", timestamp: at(1), afterTs: at(1) },
      { role: "user", text: "割り込み", timestamp: at(4), ts: at(4), steered: true },
      { role: "assistant", text: "返事", timestamp: at(2) },
    ];
    const sessions = history(
      ["human", "最初", 2],
      ["assistant", "返事", 3],
      ["human", "割り込み", 4],
    );
    assert.deepEqual(unsettledMessages(live, sessions), []);
  });
});

// ── Tests: stop (thread only, retry, timeout) ───────────────────────────

describe("stop flow", () => {
  afterEach(() => ChatSessionManager.resetInstance());

  it("stops only the requested thread and waits for it to finish", async () => {
    const env = freshManager();
    const pDefault = env.manager.sendChat("sora", "default", "A");
    const pOther = env.manager.sendChat("sora", "other", "B");
    const pHina = env.manager.sendChat("hina", "default", "C");
    await flush();
    const msg = stopMessageOf(env.manager, "sora", "default");
    msg.text = "途中";

    let finished = false;
    const stopPromise = env.manager.stop("sora", "default", { timeoutMs: 500, retryMs: 20 })
      .then((value) => { finished = true; return value; });
    assert.equal(env.manager.isStoppingFor("sora", "default"), true);
    assert.equal(env.manager.isStoppingFor("sora", "other"), false);
    assert.equal(finished, false);
    assert.equal(env.interrupts[0].thread, "default");

    env.interruptImpl = async (anima, thread) => {
      const entry = findEntry(env, anima, thread);
      finishEntry(entry, "途中", true);
      return { status: "interrupted" };
    };
    await flush();
    const stopped = await stopPromise;
    assert.equal(stopped, true);
    assert.equal(finished, true);
    assert.equal(msg.streaming, false);
    assert.equal(msg.interrupted, true);
    assert.equal(msg.text, "途中");
    assert.equal(env.manager.isStreamingFor("sora", "default"), false);
    assert.equal(env.manager.isStreamingFor("sora", "other"), true);
    assert.equal(env.manager.isStreamingFor("hina", "default"), true);
    env.manager.destroySession("sora", "other");
    env.manager.destroySession("hina", "default");
    await Promise.allSettled([pDefault, pOther, pHina]);
  });

  it("waits for each interrupt before retrying, then stops after SSE ends", async () => {
    let concurrent = 0;
    let maxConcurrent = 0;
    let calls = 0;
    const env = freshManager({
      interrupt: async (anima, thread) => {
        env.interrupts.push({ anima, thread });
        concurrent += 1;
        maxConcurrent = Math.max(maxConcurrent, concurrent);
        await new Promise((resolve) => setTimeout(resolve, 8));
        concurrent -= 1;
        calls += 1;
        if (calls >= 2) {
          const entry = findEntry(env, anima, thread);
          finishEntry(entry, "途中", true);
          return { status: "interrupted" };
        }
        return { status: "idle" };
      },
    });
    const p = env.manager.sendChat("sora", "default", "A");
    await flush();
    const stopped = await env.manager.stop("sora", "default", { timeoutMs: 500, retryMs: 12 });
    assert.equal(stopped, true);
    assert.equal(env.interrupts.length, 2);
    assert.equal(maxConcurrent, 1);
    await Promise.allSettled([p]);
  });

  it("retries an idle interrupt and finishes after the stream ends", async () => {
    const env = freshManager({
      interrupt: async (anima, thread) => {
        env.interrupts.push({ anima, thread });
        if (env.interrupts.length === 1) return { status: "idle" };
        const entry = findEntry(env, anima, thread);
        finishEntry(entry, "残り", true);
        return { status: "interrupted" };
      },
    });
    const p = env.manager.sendChat("sora", "default", "A");
    await flush();
    const before = Date.now();
    const stopped = await env.manager.stop("sora", "default", { timeoutMs: 500, retryMs: 20 });
    assert.equal(stopped, true);
    assert.equal(env.interrupts.length, 2);
    assert.ok(Date.now() - before >= 15);
    await Promise.allSettled([p]);
  });

  it("aborts and verifies via fetchActiveStream after the stop timeout", async () => {
    const env = freshManager({
      interrupt: async () => ({ status: "idle" }),
      fetchActiveStream: async (anima, thread) => {
        env.fetchActiveCalls.push({ anima, thread });
        return null;
      },
    });
    const p = env.manager.sendChat("sora", "default", "A");
    await flush();
    const entry = findEntry(env, "sora", "default");
    const stopped = await env.manager.stop("sora", "default", { timeoutMs: 25, retryMs: 10 });
    assert.equal(stopped, true);
    assert.equal(entry.aborted, true);
    assert.equal(env.fetchActiveCalls.length, 1);
    assert.equal(env.manager.isStreamingFor("sora", "default"), false);
    assert.equal(stopMessageOf(env.manager, "sora", "default"), null);
    await Promise.allSettled([p]);
  });

  it("reports false when the stream is still active after timeout", async () => {
    const env = freshManager({
      streamIgnoreAbort: true,
      fetchActiveStream: async (anima, thread) => {
        env.fetchActiveCalls.push({ anima, thread });
        return { status: "streaming", thread_id: thread };
      },
      interrupt: async () => ({ status: "idle" }),
    });
    const p = env.manager.sendChat("sora", "default", "A");
    await flush();
    const stopped = await env.manager.stop("sora", "default", { timeoutMs: 20, retryMs: 5 });
    assert.equal(stopped, false);
    assert.equal(env.fetchActiveCalls.length, 1);
    assert.equal(env.manager.isStreamingFor("sora", "default"), true);
    env.manager.destroySession("sora", "default");
    findEntry(env, "sora", "default").resolve();
    await Promise.allSettled([p]);
  });
});

// ── Tests: steer serialization, statuses, rewind ───────────────────────

describe("steer and rewind flow", () => {
  afterEach(() => ChatSessionManager.resetInstance());

  it("serializes consecutive steers in order and inserts each bubble before the reply", async () => {
    const env = freshManager();
    const p = env.manager.sendChat("sora", "default", "最初");
    await flush();
    let releaseFirst;
    env.steerImpl = async (anima, thread, message, images, options) => {
      if (message === "一つ目") {
        return new Promise((resolve) => { releaseFirst = resolve; });
      }
      return { status: "steered", ts: "2026-12-23T10:06:00+09:00" };
    };
    const first = env.manager.steer("sora", "default", "一つ目", ["base64"], {
      displayImages: ["display"], displayFiles: ["file.txt"],
    });
    const second = env.manager.steer("sora", "default", "二つ目", [], {});
    await flush();
    assert.deepEqual(env.steers.map((call) => call.message), ["一つ目"]);
    releaseFirst({ status: "steered", ts: "2026-12-23T10:05:00+09:00" });
    const [r1, r2] = await Promise.all([first, second]);
    assert.equal(r1.status, "steered");
    assert.equal(r2.status, "steered");
    assert.deepEqual(env.steers.map((call) => call.message), ["一つ目", "二つ目"]);
    const session = env.manager.getSession("sora", "default");
    const own = session.messages.filter((m) => m.role === "user");
    assert.deepEqual(own.map((m) => m.text), ["最初", "一つ目", "二つ目"]);
    assert.deepEqual(own[1].images, ["display"]);
    assert.deepEqual(own[1].files, ["file.txt"]);
    assert.equal(own[1].ts, "2026-12-23T10:05:00+09:00");
    assert.equal(own[1].steerPending, true);
    assert.equal(own[2].steerPending, true);
    const assistantIdx = session.messages.findIndex((m) => m.role === "assistant");
    assert.equal(assistantIdx, 3);
    assert.equal(env.manager.markSteerRead("sora", "default", own[1].ts), true);
    assert.equal(own[1].steerPending, undefined);
    assert.equal(own[2].steerPending, true);
    finishEntry(findEntry(env, "sora", "default"), "完了", false);
    await Promise.allSettled([p]);
  });

  it("puts messages lost by a stop back at the head of the queue in order", async () => {
    const env = freshManager();
    const p = env.manager.sendChat("sora", "default", "最初");
    await flush();
    env.manager.enqueue("sora", "default", { text: "後で" });
    let minute = 0;
    env.steerImpl = async () => ({ status: "steered", ts: `2026-12-23T10:0${minute++}:00+09:00` });
    await env.manager.steer("sora", "default", "一つ目", ["raw"], { displayImages: ["shown"] });
    await env.manager.steer("sora", "default", "二つ目", [], {});
    const { callbacks } = findEntry(env, "sora", "default");
    callbacks.onSteerLost({ message: "一つ目", ts: "2026-12-23T10:00:00+09:00" });
    callbacks.onSteerLost({ message: "二つ目", ts: "2026-12-23T10:01:00+09:00" });
    callbacks.onSteerLost({ message: "二つ目", ts: "2026-12-23T10:01:00+09:00" });
    const queue = env.manager.getPendingQueue("sora", "default");
    assert.deepEqual(queue.map((item) => item.text), ["一つ目", "二つ目", "後で"]);
    assert.deepEqual(queue[0].images, ["raw"]);
    assert.equal(env.manager.getMessages("sora", "default").filter((m) => m.steered).length, 0);
    const stored = { role: "user", content: "一つ目", ts: "2026-12-23T10:00:00.4+09:00" };
    assert.equal(env.manager.isLostSteer("sora", "default", stored), true);
    assert.equal(env.manager.isLostSteer("sora", "default", { ...stored, ts: "2026-12-23T10:09:00+09:00" }), false);
    finishEntry(findEntry(env, "sora", "default"), "完了", false);
    await Promise.allSettled([p]);
  });

  it("passes unsupported and idle results without recording a bubble", async () => {
    const env = freshManager();
    const p = env.manager.sendChat("sora", "default", "最初");
    await flush();
    env.steerImpl = async (_anima, _thread, message) => (
      message === "bad" ? { status: "unsupported" } : { status: "idle" }
    );
    const bad = await env.manager.steer("sora", "default", "bad", [], {});
    const idle = await env.manager.steer("sora", "default", "late", [], {});
    assert.equal(bad.status, "unsupported");
    assert.equal(idle.status, "idle");
    const messages = env.manager.getMessages("sora", "default");
    assert.equal(messages.filter((m) => m.role === "user").length, 1);
    assert.equal(messages.some((m) => m.steered), false);
    finishEntry(findEntry(env, "sora", "default"), "完了", false);
    await Promise.allSettled([p]);
  });

  it("removeFromConversation drops the target and everything after it from history and live", () => {
    const env = freshManager();
    const manager = env.manager;
    const session = manager.getSession("sora", "default");
    session.historyState = {
      isFeed: true,
      feedItems: [
        { kind: "message", message: { role: "human", content: "A", ts: "2026-12-23T10:00:00+09:00" } },
        { kind: "message", message: { role: "assistant", content: "B", ts: "2026-12-23T10:01:00+09:00" } },
        { kind: "message", message: { role: "human", content: "C", ts: "2026-12-23T10:02:00+09:00" } },
      ],
      sessions: [],
    };
    session.messages = [
      { role: "user", text: "A", ts: "2026-12-23T10:00:00+09:00" },
      { role: "assistant", text: "B", ts: "2026-12-23T10:01:00+09:00" },
      { role: "user", text: "C", ts: "2026-12-23T10:02:00+09:00" },
    ];
    manager.removeFromConversation("sora", "default", "2026-12-23T10:01:00+09:00");
    assert.deepEqual(session.historyState.feedItems.map((item) => item.message.content), ["A"]);
    assert.deepEqual(session.messages.map((m) => m.text), []);
  });
});

// ── Tests: inline editing and rewind ───────────────────────────────────

function makeEditRig(options = {}) {
  const doc = fakeEnv();
  const container = makeEl("div", { class: "chat-messages" });
  doc.body.appendChild(container);
  const rewinds = [];
  const removed = [];
  const sends = [];
  const renders = [];
  const stops = [];
  let streaming = Boolean(options.streaming);
  const historyState = options.historyState || { isFeed: true, feedItems: [], sessions: [] };
  let rewindImpl = options.rewindImpl || (async () => ({ status: "ok", removed: 1 }));
  const manager = {
    isStreamingFor: () => streaming,
    isStoppingFor: () => false,
    isStreamingForAnima: () => streaming,
    getMessages: () => options.liveMessages || [],
    getHistoryState: () => historyState,
    loadHistory: async (name, tid, limit, fetcher) => {
      const data = await fetcher(name, limit, null, tid);
      return {
        isFeed: true, loadFailed: false,
        feedItems: (data.items || []).filter((item) => item?.kind === "message"),
        sessions: data.sessions || [],
      };
    },
    rewind: async (anima, tid, ts, text) => {
      rewinds.push({ anima, tid, ts, text });
      return rewindImpl(anima, tid, ts, text);
    },
    stop: async (anima, tid) => {
      stops.push({ anima, tid, via: "manager" });
      streaming = false;
      return true;
    },
    removeFromConversation: (...args) => { removed.push(args); },
  };
  const state = {
    modelByThread: {},
    selectedAnima: "sora", selectedThreadId: "default", container, users: [],
    manager,
    fetchChatFeedHistory: options.fetchChatFeedHistory || null,
    ...(options.state || {}),
  };
  const ctx = {
    state,
    deps: { t: globalThis.__t },
    controllers: {
      streaming: {
        stopStreaming: async (opts) => {
          stops.push({ anima: "sora", tid: "default", via: "streaming", opts });
          if (options.streamingStops !== false) streaming = false;
          return options.stopResult ?? true;
        },
        sendChat: (text, opts) => {
          sends.push({ text, opts });
          return Promise.resolve();
        },
      },
      renderer: { renderChat: (...args) => renders.push(args) },
    },
  };
  const edit = editModule.createEditController(ctx);
  const addRow = (spec = {}) => {
    const row = makeEl("div", { class: "chat-line" });
    const bubble = makeEl("div", {
      class: `chat-line-bubble chat-bubble ${spec.role === "assistant" ? "assistant" : "user"}`,
    });
    if (spec.raw !== undefined) bubble.setAttribute("data-raw-text", spec.raw);
    if (spec.ts !== undefined) bubble.setAttribute("data-message-ts", spec.ts);
    if (spec.editable !== false) bubble.setAttribute("data-editable", "1");
    if (spec.live) bubble.setAttribute("data-live", "1");
    if (spec.attachments) bubble.setAttribute("data-has-attachments", "1");
    if (spec.content) bubble.appendChild(makeEl("div", { class: "chat-line-content" }, spec.content));
    row.appendChild(bubble);
    container.appendChild(row);
    return { row, bubble };
  };
  return {
    doc, container, edit, manager, state, rewinds, removed, sends, renders, stops, addRow,
    setRewindImpl: (fn) => { rewindImpl = fn; },
    setStreaming: (next) => { streaming = next; },
  };
}

describe("edit and rewind flow", () => {
  afterEach(() => ChatSessionManager.resetInstance());

  it("opens own messages by click and pencil, ignores selection, links and long press", async () => {
    const rig = makeEditRig();
    const assistant = rig.addRow({ role: "assistant", raw: "返事", ts: "t1", editable: false });
    const own = rig.addRow({ raw: "最初の発言", ts: "t2" });
    const link = makeEl("a", { href: "#" }, "link");
    own.bubble.appendChild(link);
    const bubbleClick = (target) => rig.container.dispatch({ type: "click", target });

    bubbleClick(own.bubble);
    assert.equal(rig.edit.isOpen(), true);
    assert.equal(rig.edit.getEditing().row, own.row);
    assert.equal(own.row.classList.contains("editing"), true);
    rig.edit.cancelEdit();
    assert.equal(rig.edit.isOpen(), false);

    globalThis.window.getSelection = () => ({ isCollapsed: false, toString: () => "選択" });
    bubbleClick(own.bubble);
    assert.equal(rig.edit.isOpen(), false);
    globalThis.window.getSelection = () => ({ isCollapsed: true, toString: () => "" });
    bubbleClick(link);
    assert.equal(rig.edit.isOpen(), false);
    bubbleClick(assistant.bubble);
    assert.equal(rig.edit.isOpen(), false);

    rig.container.dispatch({ type: "pointerdown", button: 0, target: own.bubble });
    await new Promise((resolve) => setTimeout(resolve, 430));
    bubbleClick(own.bubble);
    assert.equal(rig.edit.isOpen(), false);
    bubbleClick(own.bubble);
    assert.equal(rig.edit.isOpen(), true);
    rig.edit.cancelEdit();

    const pencil = makeEl("button", { class: "chat-line-action", "data-action": "edit" });
    own.row.appendChild(pencil);
    bubbleClick(pencil);
    assert.equal(rig.edit.isOpen(), true);
    assert.equal(rig.edit.getEditing().row, own.row);
    rig.edit.destroy();
  });

  it("opens the last own message on ArrowUp and preserves the edit text on redraw", () => {
    const rig = makeEditRig();
    rig.addRow({ raw: "古い発言", ts: "t1" });
    const target = rig.addRow({ raw: "直前の発言", ts: "t2" });
    rig.addRow({ role: "assistant", raw: "返事", ts: "t3", editable: false });
    assert.equal(rig.edit.openLastOwnMessage(), true);
    const ta = rig.edit.getEditing().textarea;
    assert.equal(ta.value, "直前の発言");
    assert.equal(rig.doc.activeElement, ta);
    ta.value = "編集中の文";
    ta.dispatch({ type: "input" });

    target.row.remove();
    const replacement = makeEl("div", { class: "chat-line" });
    const bubble = makeEl("div", { class: "chat-line-bubble chat-bubble user" });
    bubble.setAttribute("data-raw-text", "直前の発言");
    bubble.setAttribute("data-message-ts", "t2");
    bubble.setAttribute("data-editable", "1");
    replacement.appendChild(bubble);
    rig.container.appendChild(replacement);
    rig.edit.afterRender();
    assert.equal(rig.edit.isOpen(), true);
    assert.equal(rig.edit.getEditing().row, replacement);
    assert.equal(replacement.classList.contains("editing"), true);
    assert.equal(rig.edit.getEditing().textarea.value, "編集中の文");
    assert.equal(rig.doc.activeElement, rig.edit.getEditing().textarea);
    rig.edit.cancelEdit();
    rig.edit.destroy();
  });

  it("shows notices and confirms edit by rewinding and sending the new text", async () => {
    const rig = makeEditRig();
    const target = rig.addRow({
      raw: "> hina\n\n元の本文", ts: "2026-12-23T10:00:00+09:00", attachments: true,
    });
    rig.edit.openForRow(target.row);
    const editing = rig.edit.getEditing();
    const editorEl = editing.editorEl;
    assert.ok(editorEl.querySelector(".chat-line-editor-notice").textContent
      .includes("これより後のやり取りは会話から消えます。実行済みの作業は取り消されません"));
    assert.ok(editorEl.querySelector(".chat-line-editor-attachment").textContent
      .includes("添付は引き継がれません。必要なら付け直してください"));
    assert.equal(editing.textarea.value, "元の本文");
    assert.equal(editorEl.querySelector(".chat-line-editor-confirm").textContent, "ここからやり直す");
    assert.equal(editorEl.querySelector(".chat-line-editor-confirm").disabled, false);

    editing.textarea.value = "   ";
    editing.textarea.dispatch({ type: "input" });
    assert.equal(editorEl.querySelector(".chat-line-editor-confirm").disabled, true);
    assert.equal(await rig.edit.confirmEdit(), false);
    assert.equal(rig.rewinds.length, 0);
    assert.equal(rig.edit.isOpen(), true);

    editing.textarea.value = "新しい本文";
    editing.textarea.dispatch({ type: "input" });
    assert.equal(await rig.edit.confirmEdit(), true);
    assert.equal(rig.rewinds.length, 1);
    assert.equal(rig.rewinds[0].ts, "2026-12-23T10:00:00+09:00");
    assert.equal(rig.rewinds[0].text, "> hina\n\n元の本文");
    assert.equal(rig.removed.length, 1);
    assert.equal(rig.removed[0][2], "2026-12-23T10:00:00+09:00");
    assert.equal(rig.renders.length, 1);
    assert.equal(rig.sends.length, 1);
    assert.equal(rig.sends[0].text, "> hina\n\n新しい本文");
    assert.equal(rig.sends[0].opts.targetAnima, "sora");
    assert.equal(rig.sends[0].opts.targetThread, "default");
    assert.equal(rig.edit.isOpen(), false);
    assert.equal(target.bubble.classList.contains("editing"), false);
  });

  it("confirms with Ctrl+Enter, stops streaming first, and keeps quote only on body edits", async () => {
    const rig = makeEditRig({ streaming: true });
    const target = rig.addRow({ raw: "> sora\n\n本文", ts: "ts-1" });
    rig.edit.openForRow(target.row);
    const ta = rig.edit.getEditing().textarea;
    ta.value = "更新";
    ta.dispatch({ type: "input" });
    ta.dispatch({
      type: "keydown", key: "Enter", ctrlKey: true,
      preventDefault() {}, stopPropagation() {},
    });
    await flush();
    assert.equal(rig.stops.length, 1);
    assert.equal(rig.stops[0].via, "streaming");
    assert.equal(rig.stops[0].opts.focusInput, false);
    assert.equal(rig.stops[0].opts.restoreIfEmpty, false);
    assert.equal(rig.rewinds[0].text, "> sora\n\n本文");
    assert.equal(rig.edit.isOpen(), false);
  });

  it("cancels edit on Escape and keeps text when confirm fails", async () => {
    const rig = makeEditRig();
    const target = rig.addRow({ raw: "本文", ts: "ts-1" });
    rig.edit.openForRow(target.row);
    rig.doc.dispatch({
      type: "keydown", key: "Escape",
      preventDefault() {}, stopImmediatePropagation() {}, stopPropagation() {},
    });
    assert.equal(rig.edit.isOpen(), false);
    assert.equal(target.row.classList.contains("editing"), false);

    rig.edit.openForRow(target.row);
    const ta = rig.edit.getEditing().textarea;
    ta.value = "残す文";
    ta.dispatch({ type: "input" });
    rig.setRewindImpl(async () => {
      const err = new Error("busy");
      err.code = "busy";
      throw err;
    });
    assert.equal(await rig.edit.confirmEdit(), false);
    assert.equal(rig.edit.isOpen(), true);
    assert.equal(ta.value, "残す文");
    const errEl = rig.edit.getEditing().editorEl.querySelector(".chat-line-editor-error");
    assert.equal(errEl.textContent, globalThis.__t("chat.edit.error_busy"));
    assert.equal(errEl.hidden, false);
    ta.value = "直す";
    ta.dispatch({ type: "input" });
    assert.equal(errEl.hidden, true);

    for (const [code, messageKey] of [
      ["not_found", "chat.edit.error_not_found"],
      ["too_old", "chat.edit.error_too_old"],
    ]) {
      rig.setRewindImpl(async () => {
        const err = new Error(code);
        err.code = code;
        throw err;
      });
      assert.equal(await rig.edit.confirmEdit(), false);
      assert.equal(rig.edit.getEditing().editorEl.querySelector(".chat-line-editor-error").textContent,
        globalThis.__t(messageKey));
    }
    rig.setRewindImpl(async () => { throw new Error("offline"); });
    assert.equal(await rig.edit.confirmEdit(), false);
    assert.equal(rig.edit.getEditing().editorEl.querySelector(".chat-line-editor-error").textContent,
      globalThis.__t("chat.edit.error_network"));
    rig.edit.cancelEdit();
    rig.edit.destroy();
  });

  it("reloads history for a live message and reports network failures", async () => {
    const live = {
      role: "user", text: "ライブ", timestamp: "2026-12-23T10:10:00+09:00",
    };
    const rig = makeEditRig({
      liveMessages: [live],
      fetchChatFeedHistory: async () => ({
        items: [{
          kind: "message",
          message: {
            role: "human", content: "ライブ", ts: "server-ts-1", source_key: "chat",
          },
        }],
        has_more: false,
      }),
    });
    const target = rig.addRow({
      raw: "ライブ", ts: "2026-12-23T10:10:00+09:00", live: true,
    });
    rig.edit.openForRow(target.row);
    assert.equal(rig.edit.getEditing().targetTs, "2026-12-23T10:10:00+09:00");
    assert.equal(rig.edit.getEditing().isLive, true);
    const ta = rig.edit.getEditing().textarea;
    ta.value = "ライブ更新";
    ta.dispatch({ type: "input" });
    assert.equal(await rig.edit.confirmEdit(), true);
    assert.equal(rig.rewinds.length, 1);
    assert.equal(rig.rewinds[0].ts, "server-ts-1");
    assert.equal(rig.edit.isOpen(), false);

    rig.state.fetchChatFeedHistory = async () => { throw new Error("offline"); };
    const target2 = rig.addRow({ raw: "ライブ2", ts: "client-ts-2", live: true });
    rig.edit.openForRow(target2.row);
    rig.edit.getEditing().textarea.value = "更新2";
    rig.edit.getEditing().textarea.dispatch({ type: "input" });
    assert.equal(await rig.edit.confirmEdit(), false);
    assert.equal(rig.edit.isOpen(), true);
    assert.equal(rig.edit.getEditing().editorEl.querySelector(".chat-line-editor-error").textContent,
      globalThis.__t("chat.edit.error_network"));
    rig.edit.cancelEdit();
    rig.edit.destroy();
  });
});

// ── Tests: streaming controller UI, queue and steer routing ────────────

if (!globalThis.CSS?.escape) globalThis.CSS = { escape: (value) => String(value) };

function makeStreamingRig(options = {}) {
  const doc = fakeEnv();
  const els = {};
  const add = (id, tag = "div") => {
    const el = makeEl(tag);
    el.setAttribute("id", id);
    els[id] = el;
    doc.body.appendChild(el);
    return el;
  };
  add("chatPageInput", "textarea");
  add("chatPageSendBtn", "button");
  const hint = add("chatStreamHint", "div");
  hint.hidden = true;
  const later = add("chatQueueLaterBtn", "button");
  later.hidden = true;
  add("chatPagePending");
  add("chatPagePendingList");
  add("chatPagePendingLabel");
  const notice = add("chatPageStoppedNotice");
  notice.hidden = true;
  add("chatPageStoppedText");
  add("chatPageStoppedSend", "button");
  add("chatPageMessages");
  add("chatContextRing");
  add("chatPageForm", "form");
  const replyChip = add("chatReplyChip");
  replyChip.hidden = true;
  add("chatReplyText");

  const attachments = {
    images: [], displayImages: [], files: [], displayFiles: [],
    processing: false,
    getPendingImages() { return this.images; },
    getDisplayImages() { return this.displayImages; },
    getPendingFiles() { return this.files; },
    getDisplayFiles() { return this.displayFiles; },
    getImageCount() { return this.images.length; },
    getFileCount() { return this.files.length; },
    isProcessingFiles() { return this.processing; },
    clearImages() { this.images = []; this.displayImages = []; this.files = []; this.displayFiles = []; },
    restoreImages(imgs = [], display = []) { this.images = [...imgs]; this.displayImages = [...display]; },
    restoreFiles(files = [], display = []) { this.files = [...files]; this.displayFiles = [...display]; },
  };
  const env = freshManager(options.manager || {});
  const state = {
    modelByThread: {},
    selectedAnima: "sora",
    selectedThreadId: "default",
    animas: [{ name: "sora", label: "Sora" }],
    threads: { sora: [{ id: "default", name: "メイン" }, { id: "other", name: "別" }] },
    users: [],
    manager: env.manager,
    imageInputManager: attachments,
    container: els.chatPageMessages,
    boundListeners: [],
    replyTarget: null,
  };
  const calls = { renderChat: [], animaTabs: 0, threadTabs: 0, stops: [], sends: [] };
  const ctx = {
    $: (id) => {
      if (!els[id]) els[id] = makeEl(id === "chatPageInput" ? "textarea" : "div");
      return els[id];
    },
    state,
    deps: {
      t: globalThis.__t,
      api: async () => ({}),
      escapeHtml: (value) => String(value),
      renderMarkdown: (value) => String(value),
      renderSafeMarkdown: (value) => String(value),
      timeStr: (value) => String(value || ""),
      smartTimestamp: (value) => String(value || ""),
      fetchActiveStream: async () => null,
      fetchStreamProgress: async () => null,
      logger: { warn() {}, info() {}, debug() {}, error() {} },
      CONSTANTS: { HISTORY_PAGE_SIZE: 50, TOOL_RESULT_TRUNCATE: 500 },
    },
    controllers: {
      anima: { renderAnimaTabs() { calls.animaTabs += 1; } },
      thread: {
        renderThreadTabs() { calls.threadTabs += 1; },
        nameThread: async () => {},
      },
      renderer: {
        renderChat(...args) { calls.renderChat.push(args); },
        isUserDetached: () => false,
        renderStreamingBubble: () => {},
        markResponseComplete: () => {},
        reattach: () => {},
        setupChatObserver: () => {},
        initScrollTracking: () => {},
      },
      activity: { addLocalActivity() {} },
      events: { clearReplyTarget() {}, showReplyError() {} },
      workIndicator: {
        onStreamSettled() {}, onToolStart() {}, onToolEnd() {},
        onThinkingStart() {}, onThinkingEnd() {},
      },
      edit: { openLastOwnMessage: () => false },
      imageVoice: { initImageInput: () => {} },
      memoryPopover: { open: () => {} },
    },
  };
  const controller = createStreaming(ctx);
  ctx.controllers.streaming = controller;
  const bindEvents = () => {
    ctx.controllers.thread.createNewThread = () => {};
    ctx.controllers.thread.renderThreadDropdownMenu = () => {};
    const events = eventsModule.createEventsController(ctx);
    ctx.controllers.events = events;
    events.bindPaneEvents();
    return events;
  };
  return { env, state, ctx, els, controller, attachments, calls, bindEvents };
}

function startStream(rig, text = "最初") {
  return rig.controller.sendChat(text, {
    targetAnima: "sora", targetThread: "default",
    images: [], displayImages: [], files: [], displayFiles: [],
  });
}

describe("streaming controller flow", () => {
  afterEach(() => ChatSessionManager.resetInstance());

  it("updates send button, hint and later button for idle, streaming and stopping", async () => {
    const rig = makeStreamingRig();
    const { controller, els, env } = rig;
    controller.updateSendButton();
    assert.equal(els.chatPageSendBtn.disabled, true);
    assert.equal(els.chatPageSendBtn.getAttribute("aria-label"), globalThis.__t("chat.send"));
    assert.equal(els.chatStreamHint.hidden, true);

    els.chatPageInput.value = "こんにちは";
    controller.updateSendButton();
    assert.equal(els.chatPageSendBtn.disabled, false);
    assert.ok(els.chatPageSendBtn.title.includes(globalThis.__t("chat.send")));
    assert.equal(els.chatPageSendBtn.getAttribute("aria-label"), globalThis.__t("chat.send"));

    let releaseInterrupt;
    env.interruptImpl = async () => new Promise((resolve) => { releaseInterrupt = resolve; });
    startStream(rig);
    await flush();
    controller.updateSendButton();
    assert.equal(els.chatPageSendBtn.classList.contains("steer"), true);
    assert.equal(els.chatPageSendBtn.disabled, false);
    assert.equal(els.chatPageSendBtn.getAttribute("aria-label"), globalThis.__t("chat.steer_send"));
    assert.equal(els.chatPageSendBtn.title, globalThis.__t("chat.steer_send"));
    assert.equal(els.chatStreamHint.hidden, false);
    assert.equal(els.chatStreamHint.textContent, globalThis.__t("chat.stream_hint"));
    assert.equal(els.chatQueueLaterBtn.hidden, false);
    assert.equal(els.chatQueueLaterBtn.disabled, false);
    assert.equal(els.chatQueueLaterBtn.textContent, globalThis.__t("chat.queue_later"));

    els.chatPageInput.value = "";
    controller.updateSendButton();
    assert.equal(els.chatPageSendBtn.classList.contains("stop"), true);
    assert.equal(els.chatPageSendBtn.getAttribute("aria-label"), globalThis.__t("chat.stop_stream"));
    assert.equal(els.chatQueueLaterBtn.disabled, true);

    const stopping = controller.stopStreaming();
    controller.updateSendButton();
    assert.equal(els.chatPageSendBtn.classList.contains("stopping"), true);
    assert.equal(els.chatPageSendBtn.classList.contains("stop"), true);
    assert.equal(els.chatPageSendBtn.disabled, false);
    assert.equal(els.chatPageSendBtn.getAttribute("aria-label"), globalThis.__t("chat.stopping_stream"));
    assert.equal(els.chatPageSendBtn.title, globalThis.__t("chat.stopping_stream"));
    assert.equal(els.chatQueueLaterBtn.hidden, true);
    assert.equal(els.chatStreamHint.hidden, false);

    const entry = findEntry(env, "sora");
    finishEntry(entry, "途中", true);
    releaseInterrupt({ status: "interrupted" });
    assert.equal(await stopping, true);
    controller.updateSendButton();
    assert.equal(els.chatPageSendBtn.classList.contains("stopping"), false);
    assert.equal(els.chatStreamHint.hidden, true);
    assert.equal(els.chatStreamHint.textContent, globalThis.__t("chat.stream_hint"));
  });

  it("keeps the queue waiting after stop and lets the user send it manually", async () => {
    const rig = makeStreamingRig();
    const { controller, els, env, state } = rig;
    env.interruptImpl = async (anima, thread) => {
      finishEntry(findEntry(env, anima, thread), "", true);
      return { status: "interrupted" };
    };
    startStream(rig, "最初");
    await flush();
    els.chatPageInput.value = "後で送る";
    controller.addToQueue();
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 1);
    assert.equal(els.chatPageInput.value, "");

    await controller.submitChat();
    assert.equal(env.interrupts.length, 0);
    assert.equal(env.manager.isStreamingFor("sora", "default"), true);

    els.chatPageInput.value = "";
    const stopped = await controller.submitChat({ fromButton: true });
    assert.equal(stopped, true);
    assert.equal(env.interrupts.length, 1);
    assert.equal(env.manager.isStreamingFor("sora", "default"), false);
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 1);
    assert.equal(els.chatPageStoppedNotice.hidden, false);
    assert.equal(els.chatPageStoppedText.textContent, globalThis.__t("chat.queue_stopped_message"));
    assert.equal(els.chatPageInput.value, "最初");

    await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 1);
    assert.equal(env.active.length, 1);

    await controller.sendStoppedQueue();
    await flush();
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 0);
    assert.equal(env.active.length, 2);
    assert.equal(findEntry(env, "sora", "default").body.message, "後で送る");
    assert.equal(els.chatPageStoppedNotice.hidden, true);
    finishEntry(findEntry(env, "sora", "default"), "完了", false);
    await flush();
    void state;
  });

  it("sends a steer bubble, clears its pending mark and keeps one assistant bubble", async () => {
    const rig = makeStreamingRig();
    const { controller, els, env } = rig;
    const steerTs = "2026-12-23T10:05:00+09:00";
    env.steerImpl = async () => ({ status: "steered", ts: steerTs });
    startStream(rig);
    await flush();
    els.chatPageInput.value = "割り込み";
    const result = await controller.submitChat({ fromButton: true });
    assert.equal(result.status, "steered");
    const messages = env.manager.getMessages("sora", "default");
    const users = messages.filter((m) => m.role === "user");
    assert.deepEqual(users.map((m) => m.text), ["最初", "割り込み"]);
    assert.equal(messages.filter((m) => m.role === "assistant").length, 1);
    const steered = users[1];
    assert.equal(steered.ts, steerTs);
    assert.equal(steered.steerPending, true);
    const assistantIdx = messages.findIndex((m) => m.role === "assistant");
    assert.equal(messages.indexOf(steered) < assistantIdx, true);
    assert.equal(env.manager.markSteerRead("sora", "default", steerTs), true);
    assert.equal(steered.steerPending, undefined);
    assert.equal(els.chatPageInput.value, "");
    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
  });

  it("stops and resends normally when steer is unsupported or files are attached", async () => {
    const rig = makeStreamingRig();
    const { controller, els, env, attachments } = rig;
    env.interruptImpl = async (anima, thread) => {
      const msg = stopMessageOf(env.manager, anima, thread);
      msg.text = "途中の文";
      finishEntry(findEntry(env, anima, thread), "途中の文", true);
      return { status: "interrupted" };
    };
    env.steerImpl = async () => ({ status: "unsupported" });
    startStream(rig, "最初");
    await flush();
    const message = stopMessageOf(env.manager, "sora");
    message.text = "途中の文";
    els.chatPageInput.value = "続き";
    const result = await controller.submitChat({ fromButton: true });
    assert.equal(result.status, "sent");
    assert.equal(env.interrupts.length, 1);
    assert.equal(env.steerImpl ? env.steers.length : 0, 1);
    const messages = env.manager.getMessages("sora", "default");
    assert.equal(messages.find((m) => m.role === "assistant" && m.interrupted).text, "途中の文");
    assert.equal(messages.filter((m) => m.role === "user").at(-1).text, "続き");
    assert.equal(env.active.length, 2);
    assert.equal(findEntry(env, "sora").body.message, "続き");
    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();

    // A non-image attachment bypasses steer and goes through stop-and-resend.
    const rig2 = makeStreamingRig();
    rig2.env.interruptImpl = async (anima, thread) => {
      const msg = stopMessageOf(rig2.env.manager, anima, thread);
      msg.text = "途中";
      finishEntry(findEntry(rig2.env, anima, thread), "途中", true);
      return { status: "interrupted" };
    };
    startStream(rig2, "ファイル付き");
    await flush();
    stopMessageOf(rig2.env.manager, "sora").text = "途中";
    rig2.attachments.files = ["doc"];
    rig2.attachments.displayFiles = ["doc.txt"];
    rig2.els.chatPageInput.value = "添付メッセージ";
    const fileResult = await rig2.controller.submitChat({ fromButton: true });
    assert.equal(fileResult.status, "sent");
    assert.equal(rig2.env.steers.length, 0);
    assert.equal(rig2.env.interrupts.length, 1);
    assert.equal(findEntry(rig2.env, "sora").body.message, "添付メッセージ");
    assert.deepEqual(findEntry(rig2.env, "sora").body.files, ["doc"]);
    finishEntry(findEntry(rig2.env, "sora"), "完了", false);
    await flush();
    void attachments;
  });

  it("waits for the current stream to end on idle steer and then sends normally", async () => {
    const rig = makeStreamingRig();
    const { controller, els, env } = rig;
    let releaseSteer;
    env.steerImpl = async () => new Promise((resolve) => { releaseSteer = resolve; });
    startStream(rig);
    await flush();
    els.chatPageInput.value = "待って";
    const pending = controller.submitChat({ fromButton: true });
    await flush();
    assert.equal(env.steers.length, 1);
    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
    releaseSteer({ status: "idle" });
    const result = await pending;
    assert.equal(result.status, "sent");
    assert.equal(env.active.length, 2);
    assert.equal(findEntry(env, "sora").body.message, "待って");
    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
  });

  it("restores failed steer text to input or queue front when input is not empty", async () => {
    const rig = makeStreamingRig();
    const { controller, els, env } = rig;
    env.steerImpl = async () => { throw new Error("network"); };
    startStream(rig);
    await flush();
    els.chatPageInput.value = "失敗する文";
    const result = await controller.submitChat({ fromButton: true });
    assert.equal(result.status, "failed");
    assert.equal(els.chatPageInput.value, "失敗する文");
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 0);

    // If the user already typed something else, keep that input and put the failed text at the queue front.
    let releaseSteer;
    env.steerImpl = async () => new Promise((resolve, reject) => {
      releaseSteer = reject;
    });
    startStream(rig, "次の発言");
    await flush();
    els.chatPageInput.value = "元の文";
    const pending = controller.submitChat({ fromButton: true });
    await flush();
    els.chatPageInput.value = "別の入力";
    releaseSteer(new Error("timeout"));
    const failed = await pending;
    assert.equal(failed.status, "failed");
    assert.equal(els.chatPageInput.value, "別の入力");
    const queue = env.manager.getPendingQueue("sora", "default");
    assert.equal(queue.length, 1);
    assert.equal(queue[0].text, "元の文");
    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
  });

  it("serializes consecutive steers preserving order", async () => {
    const rig = makeStreamingRig();
    const { controller, els, env } = rig;
    let releaseFirst;
    env.steerImpl = async (_anima, _thread, message) => {
      if (message === "1") return new Promise((resolve) => { releaseFirst = resolve; });
      return { status: "steered", ts: "2026-12-23T10:06:00+09:00" };
    };
    startStream(rig);
    await flush();
    els.chatPageInput.value = "1";
    const first = controller.submitChat({ fromButton: true });
    els.chatPageInput.value = "2";
    const second = controller.submitChat({ fromButton: true });
    await flush();
    assert.deepEqual(env.steers.map((call) => call.message), ["1"]);
    releaseFirst({ status: "steered", ts: "2026-12-23T10:05:00+09:00" });
    const [r1, r2] = await Promise.all([first, second]);
    assert.equal(r1.status, "steered");
    assert.equal(r2.status, "steered");
    assert.deepEqual(env.steers.map((call) => call.message), ["1", "2"]);
    const users = env.manager.getMessages("sora", "default").filter((m) => m.role === "user");
    assert.deepEqual(users.map((m) => m.text), ["最初", "1", "2"]);
    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
  });

  it("schedules queued messages after a natural finish and supports edit/remove/send-now actions", async () => {
    const rig = makeStreamingRig();
    const { controller, els, env } = rig;
    startStream(rig);
    await flush();
    els.chatPageInput.value = "キュー1";
    controller.addToQueue();
    els.chatPageInput.value = "キュー2";
    controller.addToQueue();
    assert.deepEqual(env.manager.getPendingQueue("sora", "default").map((item) => item.text),
      ["キュー1", "キュー2"]);

    els.chatPageInput.value = "編集用";
    controller.editQueueItem(0);
    assert.equal(els.chatPageInput.value, "キュー1");
    assert.deepEqual(env.manager.getPendingQueue("sora", "default").map((item) => item.text),
      ["編集用", "キュー2"]);
    assert.ok(els.chatPagePendingList.innerHTML.includes(globalThis.__t("chat.queue_send_now")));
    assert.ok(els.chatPagePendingList.innerHTML.includes("chat.queue_send_now") === false);

    env.steerImpl = async (_anima, _thread, message) => ({
      status: "steered", ts: message === "キュー2" ? "ts-2" : "ts-1",
    });
    const sentNow = await controller.sendQueueItemNow(1);
    assert.equal(sentNow.status, "steered");
    assert.deepEqual(env.steers.map((call) => call.message), ["キュー2"]);
    assert.deepEqual(env.manager.getPendingQueue("sora", "default").map((item) => item.text),
      ["編集用"]);

    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
    await new Promise((resolve) => setTimeout(resolve, 220));
    assert.equal(env.active.length, 2);
    assert.equal(findEntry(env, "sora").body.message, "編集用");
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 0);
    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
  });
});

describe("stop ordering, rapid stop and natural finish race", () => {
  afterEach(() => ChatSessionManager.resetInstance());

  it("reuses one stop for repeated taps and does not send the next message before the stop settles", async () => {
    const rig = makeStreamingRig();
    const { controller, els, env } = rig;
    let releaseInterrupt;
    env.interruptImpl = () => new Promise((resolve) => { releaseInterrupt = resolve; });
    startStream(rig, "最初");
    await flush();

    const stop1 = controller.stopStreaming({ restoreIfEmpty: true, focusInput: true });
    const stop2 = controller.stopStreaming({ restoreIfEmpty: true, focusInput: true });
    await flush();
    assert.equal(env.interrupts.length, 1);

    els.chatPageInput.value = "次";
    const next = controller.submitChat({ fromButton: true });
    await flush();
    assert.equal(env.active.length, 1);
    assert.equal(env.steers.length, 0);
    assert.equal(els.chatPageInput.value, "");

    finishEntry(findEntry(env, "sora"), "途中", true);
    releaseInterrupt({ status: "interrupted" });
    assert.equal(await stop1, true);
    assert.equal(await stop2, true);
    const sent = await next;
    assert.equal(sent.status, "sent");
    assert.equal(env.active.length, 2);
    assert.equal(env.steers.length, 0);
    assert.equal(findEntry(env, "sora").body.message, "次");
    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
  });

  it("keeps the queue waiting when the stream finishes naturally during a pending stop", async () => {
    const rig = makeStreamingRig();
    const { controller, els, env } = rig;
    env.steerImpl = async () => ({ status: "steered", ts: "ts-natural" });
    startStream(rig, "最初");
    await flush();

    els.chatPageInput.value = "後で";
    controller.addToQueue();
    let releaseInterrupt;
    env.interruptImpl = () => new Promise((resolve) => { releaseInterrupt = resolve; });
    const stopping = controller.stopStreaming({ restoreIfEmpty: true, focusInput: true });
    await flush();
    assert.equal(env.interrupts.length, 1);

    finishEntry(findEntry(env, "sora"), "自然な完了", false);
    releaseInterrupt({ status: "interrupted" });
    assert.equal(await stopping, true);
    await flush();
    await new Promise((resolve) => setTimeout(resolve, 220));
    assert.deepEqual(env.manager.getPendingQueue("sora", "default").map((item) => item.text), ["後で"]);
    assert.equal(env.active.length, 1);
    assert.equal(env.manager.isStreamingFor("sora", "default"), false);

    const sent = controller.sendStoppedQueue();
    await flush(20);
    assert.equal(env.active.length, 2);
    assert.equal(findEntry(env, "sora").body.message, "後で");
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 0);
    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
    void sent;
  });
});

describe("events controller keyboard and Escape flow", () => {
  afterEach(() => ChatSessionManager.resetInstance());

  function keydown(el, props) {
    const event = { type: "keydown", preventDefault() { this.prevented = true; }, ...props };
    el.dispatch(event);
    return event;
  }

  function escape(props = {}) {
    const event = { type: "keydown", key: "Escape", preventDefault() { this.prevented = true; }, ...props };
    document.dispatch(event);
    return event;
  }

  it("queues on Tab only while streaming with content outside IME, and auto-sends after finish", async () => {
    const rig = makeStreamingRig();
    rig.bindEvents();
    const { controller, els, env } = rig;
    env.steerImpl = async (_anima, _thread, message) => ({ status: "steered", ts: `ts-${message}` });

    els.chatPageInput.value = "普通";
    let event = keydown(els.chatPageInput, { key: "Tab", shiftKey: false });
    assert.equal(event.prevented, undefined);
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 0);

    startStream(rig);
    await flush();

    els.chatPageInput.value = "";
    event = keydown(els.chatPageInput, { key: "Tab", shiftKey: false });
    assert.equal(event.prevented, undefined);
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 0);

    els.chatPageInput.value = "変換中";
    event = keydown(els.chatPageInput, { key: "Tab", shiftKey: false, isComposing: true });
    assert.equal(event.prevented, undefined);
    event = keydown(els.chatPageInput, { key: "Tab", shiftKey: false, keyCode: 229 });
    assert.equal(event.prevented, undefined);
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 0);

    event = keydown(els.chatPageInput, { key: "Tab", shiftKey: true });
    assert.equal(event.prevented, undefined);
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 0);

    event = keydown(els.chatPageInput, { key: "Tab", shiftKey: false });
    assert.equal(event.prevented, true);
    assert.deepEqual(env.manager.getPendingQueue("sora", "default").map((item) => item.text), ["変換中"]);
    assert.equal(els.chatPageInput.value, "");

    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
    await new Promise((resolve) => setTimeout(resolve, 220));
    assert.equal(env.manager.getPendingQueue("sora", "default").length, 0);
    assert.equal(env.active.length, 2);
    assert.equal(findEntry(env, "sora").body.message, "変換中");
    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
    void controller;
  });

  it("keeps Enter-to-send setting, Alt+Enter queue, and empty Enter while streaming not stopping", async () => {
    const rig = makeStreamingRig();
    rig.bindEvents();
    const { controller, els, env } = rig;
    env.steerImpl = async (_anima, _thread, message) => ({ status: "steered", ts: `ts-${message}` });
    startStream(rig);
    await flush();

    localStorage.setItem("aw-enter-to-send", "true");
    els.chatPageInput.value = "";
    const empty = keydown(els.chatPageInput, { key: "Enter", shiftKey: false });
    assert.equal(empty.prevented, true);
    await flush();
    assert.equal(env.interrupts.length, 0);
    assert.equal(env.manager.isStreamingFor("sora", "default"), true);

    els.chatPageInput.value = "後で";
    const alt = keydown(els.chatPageInput, { key: "Enter", altKey: true });
    assert.equal(alt.prevented, true);
    assert.deepEqual(env.manager.getPendingQueue("sora", "default").map((item) => item.text), ["後で"]);
    assert.equal(els.chatPageInput.value, "");

    els.chatPageInput.value = "割り込み";
    const enter = keydown(els.chatPageInput, { key: "Enter", shiftKey: false });
    assert.equal(enter.prevented, true);
    await flush(60);
    assert.equal(env.steers.length, 1);
    assert.equal(env.steers[0].message, "割り込み");
    assert.equal(els.chatPageInput.value, "");

    localStorage.removeItem("aw-enter-to-send");
    els.chatPageInput.value = "コントロール";
    const plain = keydown(els.chatPageInput, { key: "Enter", shiftKey: false });
    assert.equal(plain.prevented, undefined);
    assert.equal(env.steers.length, 1);
    const ctrl = keydown(els.chatPageInput, { key: "Enter", ctrlKey: true });
    assert.equal(ctrl.prevented, true);
    await flush(60);
    assert.equal(env.steers.length, 2);
    assert.equal(env.steers[1].message, "コントロール");
    finishEntry(findEntry(env, "sora"), "完了", false);
    await flush();
    void controller;
  });

  it("Escape closes menus, overlays, quotes and editing first, ignores IME and unfocused panes, then stops", async () => {
    const rig = makeStreamingRig();
    rig.bindEvents();
    const { controller, els, env, state } = rig;
    els.chatPageMessages.classList.add("focused");
    state.container = els.chatPageMessages;
    let cancelCalls = 0;
    state.replyTarget = { text: "引用", name: "Sora" };
    env.interruptImpl = async (anima, thread) => {
      finishEntry(findEntry(env, anima, thread), "途中", true);
      return { status: "interrupted" };
    };
    startStream(rig, "元の発言");
    await flush();

    escape({ isComposing: true });
    await flush();
    assert.equal(env.interrupts.length, 0);

    const area = rig.ctx.$("chatAddConversationArea");
    area.classList.add("open");
    escape();
    await flush();
    assert.equal(area.classList.contains("open"), false);
    assert.equal(env.interrupts.length, 0);

    els.chatReplyChip.hidden = false;
    escape();
    await flush();
    assert.equal(els.chatReplyChip.hidden, true);
    assert.equal(env.interrupts.length, 0);

    rig.ctx.controllers.edit = { isOpen: () => true, cancelEdit: () => { cancelCalls += 1; } };
    escape();
    await flush();
    assert.equal(cancelCalls, 1);
    assert.equal(env.interrupts.length, 0);

    const overlay = makeEl("div", { class: "chat-file-viewer-overlay" });
    document.body.appendChild(overlay);
    escape();
    await flush();
    assert.equal(env.interrupts.length, 0);
    overlay.remove();

    state.paneHost = { getFocused: () => ({ ctx: {} }) };
    escape();
    await flush();
    assert.equal(env.interrupts.length, 0);
    state.paneHost = null;
    rig.ctx.controllers.edit = { isOpen: () => false };

    els.chatPageInput.value = "";
    env.interruptImpl = async (anima, thread) => {
      finishEntry(findEntry(env, anima, thread), "", true);
      return { status: "interrupted" };
    };
    escape();
    await flush();
    assert.equal(env.interrupts.length, 1);
    assert.equal(env.manager.isStreamingFor("sora", "default"), false);
    assert.equal(els.chatPageInput.value, "元の発言");
    assert.equal(document.activeElement, els.chatPageInput);
    void controller;
  });
});

describe("render utils edit marks and chat notes", () => {
  const opts = {
    escapeHtml: (value) => String(value),
    renderMarkdown: (value) => String(value),
    smartTimestamp: () => "",
    lineChat: true,
    animaName: "sora",
    currentUserNames: new Set(["human", "me"]),
    truncateLen: 100,
  };

  it("marks only own chat messages editable", () => {
    const ownHistory = renderUtils.renderHistoryMessage({
      role: "human", content: "自分の発言", from_person: "human", source_key: "chat", ts: "t1",
    }, opts);
    assert.ok(ownHistory.includes('data-editable="1"'));
    assert.ok(ownHistory.includes('data-action="edit"'));
    const ownNoFrom = renderUtils.renderHistoryMessage({ role: "human", content: "履歴", ts: "t2" }, opts);
    assert.ok(ownNoFrom.includes('data-editable="1"'));
    const ownLive = renderUtils.renderLiveBubble({ role: "user", text: "ライブ", timestamp: "t3" }, opts);
    assert.ok(ownLive.includes('data-editable="1"'));
    assert.ok(ownLive.includes('data-live="1"'));
    assert.equal(renderUtils.renderHistoryMessage({
      role: "human", content: "Slack", from_person: "human", via: "slack", ts: "t4",
    }, opts).includes('data-editable="1"'), false);
    assert.equal(renderUtils.renderHistoryMessage({
      role: "human", content: "他", from_person: "Taro", ts: "t5",
    }, opts).includes('data-editable="1"'), false);
    assert.equal(renderUtils.renderHistoryMessage({
      role: "human", content: "別", from_person: "hina", ts: "t6",
    }, opts).includes('data-editable="1"'), false);
    assert.equal(renderUtils.renderHistoryMessage({
      role: "assistant", content: "返事", from_person: "sora", ts: "t7",
    }, opts).includes('data-editable="1"'), false);
    assert.equal(renderUtils.renderHistoryMessage({
      role: "human", type: "human_notify", content: "通知", from_person: "human", ts: "t8",
    }, opts).includes('data-editable="1"'), false);
  });

  it("renders interrupted and pending steer notes", () => {
    const interrupted = renderUtils.renderLiveBubble({
      role: "assistant", text: "途中", timestamp: "t1", interrupted: true,
    }, opts);
    assert.ok(interrupted.includes("chat-interrupted-note"));
    assert.ok(interrupted.includes("中断しました"));
    const emptyNote = renderUtils.renderLiveBubble({
      role: "assistant", text: "", timestamp: "t2", interrupted: true,
    }, opts);
    assert.ok(emptyNote.includes("中断しました"));
    const steered = renderUtils.renderLiveBubble({
      role: "user", text: "割り込み", timestamp: "t3", steered: true, steerPending: true,
    }, opts);
    assert.ok(steered.includes("chat-steer-pending"));
    assert.ok(steered.includes("届けています"));
    const read = renderUtils.renderLiveBubble({
      role: "user", text: "割り込み", timestamp: "t3", steered: true, steerRead: true,
    }, opts);
    assert.equal(read.includes("chat-steer-pending"), false);
  });
});

describe("i18n keys and copy", () => {
  it("aligns ja/en/ko keys and contains the required flow copy", () => {
    const json = (name) => JSON.parse(readFileSync(new URL(`i18n/${name}.json`, root), "utf8"));
    const ja = json("ja");
    const en = json("en");
    const ko = json("ko");
    const chatKeys = (messages) => Object.keys(messages).filter((key) => key.startsWith("chat.")).sort();
    assert.deepEqual(chatKeys(ja), chatKeys(en));
    assert.deepEqual(chatKeys(ja), chatKeys(ko));
    for (const key of Object.keys(ja).filter((key) => key.startsWith("chat."))) {
      for (const locale of [en, ko]) assert.equal(typeof locale[key], "string", `${key} exists in every locale`);
    }
    assert.equal(ja["chat.queue_stopped_message"], "止めました。キューは待機中");
    assert.equal(ja["chat.stream_hint"], "送信: 割り込み ・ Tab: 終わってから送る ・ Esc: 止める");
    assert.equal(ja["chat.edit.rewind"], "ここからやり直す");
    assert.equal(ja["chat.edit.rewind_notice"],
      "これより後のやり取りは会話から消えます。実行済みの作業は取り消されません");
    assert.equal(ja["chat.edit.attachment_notice"],
      "添付は引き継がれません。必要なら付け直してください");
    assert.equal(ja["chat.interrupted_now"], "中断しました");
  });
});
