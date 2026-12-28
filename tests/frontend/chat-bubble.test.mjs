// Chat bubble behavior without a browser: node --test tests/frontend/chat-bubble.test.mjs
import { describe, it } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const shared = new URL("../../static/shared/", import.meta.url);
const messages = JSON.parse(readFileSync(new URL("../../static/i18n/ja.json", import.meta.url), "utf8"));
globalThis.__t = (key, vars = {}) => (messages[key] ?? key).replace(/\{(\w+)\}/g, (_, name) => vars[name]);

/** Load a module with its own imports replaced by `header`. */
function load(path, header = "") {
  const source = readFileSync(new URL(path, shared), "utf8").replace(/^import\b[\s\S]*?;$/gm, "");
  return import(`data:text/javascript;base64,${Buffer.from(`${header}\n${source}`).toString("base64")}`);
}

const htmlUtils = await load("html-utils.js");
globalThis.__htmlUtils = htmlUtils;

const longPress = await load("chat/long-press.js");
globalThis.__longPress = longPress;

const replyTarget = await load("chat/reply-target.js");

const thinking = await load("chat/thinking-bubble.js", `
  const t = globalThis.__t;
  const escapeHtml = globalThis.__htmlUtils.escapeHtml;
  const faceUrl = () => "";
`);
globalThis.__thinking = thinking;

const renderUtils = await load("chat/render-utils.js", `
  const t = globalThis.__t;
  const _escapeAttr = globalThis.__htmlUtils.escapeAttr;
  const api = async () => ({});
  const bustUrl = () => "";
  const faceUrl = () => "";
  const setWorkOpen = globalThis.__thinking.setWorkOpen;
  const isWorkOpen = globalThis.__thinking.isWorkOpen;
  const createLongPressController = globalThis.__longPress.createLongPressController;
  const openMessageMenu = () => {};
`);

const escapeHtml = htmlUtils.escapeHtml;
const t = globalThis.__t;

describe("quiet streaming reply bubble", () => {
  it("keeps only dots and the last work talk, without tool names or step lists", () => {
    const now = 1_700_000_000_000;
    const originalNow = Date.now;
    Date.now = () => now;
    try {
      const msg = {
        role: "assistant",
        streaming: true,
        text: "",
        think: {
          id: "think-1",
          startedAt: now - 2_000,
          phase: "tool",
          steps: [
            { kind: "say", text: "下書きを調べます", done: true },
            { kind: "tool", tool: "read_file", toolId: "call-1", target: "docs/plan.md", done: false },
          ],
        },
      };
      const html = thinking.thinkRenderHooks.zone(msg);
      assert.match(html, /aria-label="返信を書いています"/);
      assert.match(html, /class="dots"><i><\/i><i><\/i><i><\/i><\/span>/);
      assert.match(html, /class="think-said" aria-hidden="true">下書きを調べます</);
      assert.match(html, /class="think-time"[^>]* hidden>/);
      assert.doesNotMatch(html, /read_file|docs\/plan\.md|<ul|<li|手順|Steps|考え中|止める|think-bar/);
    } finally {
      Date.now = originalNow;
    }
  });

  it("shows elapsed time only after ten seconds", () => {
    const now = 1_700_000_000_000;
    const originalNow = Date.now;
    Date.now = () => now;
    const msg = (startedAt) => ({
      role: "assistant",
      streaming: true,
      text: "",
      think: { id: "think-2", startedAt, phase: "thinking", steps: [{ kind: "think" }] },
    });
    try {
      const atNine = thinking.thinkRenderHooks.zone(msg(now - 9_999));
      assert.match(atNine, /class="think-time"[^>]* hidden>/);
      assert.doesNotMatch(atNine, /0:09|0:10/);

      const atTen = thinking.thinkRenderHooks.zone(msg(now - 10_000));
      assert.match(atTen, />0:10<\/span>/);
      assert.doesNotMatch(atTen, /class="think-time"[^>]* hidden>/);

      const atTwelve = thinking.thinkRenderHooks.zone(msg(now - 12_500));
      assert.match(atTwelve, />0:12<\/span>/);
    } finally {
      Date.now = originalNow;
    }
  });
});

describe("finished reply work control", () => {
  const baseOpts = {
    escapeHtml,
    renderMarkdown: (text) => escapeHtml(text),
    smartTimestamp: () => "12:00",
    lineChat: true,
    animaName: "sora",
    threadId: "main",
    think: thinking.thinkRenderHooks,
    knownAnimaNames: [],
    currentUserNames: [],
    renderChatImages: () => "",
    renderChatFiles: () => "",
  };

  it("shows the work button only when work exists and keeps lazy history", () => {
    const done = renderUtils.renderHistoryMessage({
      role: "assistant",
      content: "終わりました",
      ts: "2026-01-02T03:04:00Z",
      tool_calls_detail: "lazy",
      tool_calls: [
        { tool_name: "read_file", input: { file_path: "docs/plan.md" }, result: "ok", tool_use_id: "u1" },
      ],
    }, baseOpts);
    assert.match(done, /data-action="work"/);
    assert.match(done, /aria-expanded="false"/);
    assert.match(done, /作業の内容/);
    assert.match(done, /data-lazy-tool-calls="true"/);
    assert.match(done, /<summary><\/summary>/);
    assert.doesNotMatch(done, /手順|Steps/);

    const plain = renderUtils.renderHistoryMessage({
      role: "assistant",
      content: "ただの返事",
      ts: "2026-01-02T03:05:00Z",
    }, baseOpts);
    assert.doesNotMatch(plain, /data-action="work"|作業の内容|think-fold/);
  });

  it("renders the finished fold without Steps n and keeps open state", () => {
    const msg = {
      role: "assistant",
      streaming: false,
      text: "完了",
      think: {
        id: "think-3",
        steps: [
          { kind: "think", done: true },
          { kind: "tool", tool: "read_file", target: "docs/plan.md", done: true },
        ],
      },
    };
    const closed = thinking.renderStepsFold(msg);
    assert.match(closed, /data-work-key="think-3"/);
    assert.match(closed, /<summary><\/summary>/);
    assert.doesNotMatch(closed, /Steps|手順/);

    thinking.setWorkOpen("think-3", true);
    const open = thinking.renderStepsFold(msg);
    assert.match(open, /data-work-key="think-3" open/);
    thinking.setWorkOpen("think-3", false);

    assert.equal(thinking.renderStepsFold({
      think: { id: "think-4", steps: [{ kind: "think", done: true }] },
    }), "");
  });
});

describe("sticky reply chip", () => {
  it("normalises content and escapes the quote and name", () => {
    const content = replyTarget.replyChipContent(
      { type: "message", name: "sora", text: "  最初の行\n次の行   " },
      "fallback",
    );
    assert.deepEqual(content, { name: "sora", quote: "最初の行 次の行" });

    const markup = replyTarget.renderReplyChipMarkup(t, escapeHtml, {
      name: "sora",
      text: "  最初の行\n次の行   ",
    });
    assert.match(markup, /data-chat-id="chatReplyName">sora</);
    assert.match(markup, /data-chat-id="chatReplyText">最初の行 次の行</);
    assert.match(markup, /data-chat-id="chatReplyCancel"/);
    assert.match(markup, /aria-label="返信をやめる"/);

    const xss = replyTarget.renderReplyChipMarkup(t, escapeHtml, {
      name: "<b>&",
      text: '<img src=x onerror=alert(1)> & "q"',
    });
    assert.match(xss, /&lt;b&gt;&amp;/);
    assert.match(xss, /&lt;img src=x onerror=alert\(1\)&gt; &amp; &quot;q&quot;/);
    assert.doesNotMatch(xss, /<img|<b>/);
  });

  it("removes the chip only for plain Escape or empty-input Backspace", () => {
    assert.equal(replyTarget.replyRemovalKey({ key: "Escape" }, "", true), "escape");
    assert.equal(replyTarget.replyRemovalKey({ key: "Escape", isComposing: true }, "", true), "");
    assert.equal(replyTarget.replyRemovalKey({ key: "Escape", keyCode: 229 }, "", true), "");
    assert.equal(replyTarget.replyRemovalKey({ key: "Backspace" }, "", true), "backspace");
    assert.equal(replyTarget.replyRemovalKey({ key: "Backspace" }, "x", true), "");
    assert.equal(replyTarget.replyRemovalKey({ key: "Escape" }, "", false), "");
  });
});

function makeNode({ dataset = {}, closest = () => null } = {}) {
  const listeners = new Map();
  const classes = new Set();
  return {
    dataset: { ...dataset },
    classList: {
      add: (name) => classes.add(name),
      remove: (name) => classes.delete(name),
      contains: (name) => classes.has(name),
      toggle: (name, on) => {
        if (on === undefined) {
          if (classes.has(name)) { classes.delete(name); return false; }
          classes.add(name);
          return true;
        }
        if (on) classes.add(name); else classes.delete(name);
        return Boolean(on);
      },
    },
    addEventListener(event, handler, opts) {
      if (!listeners.has(event)) listeners.set(event, []);
      listeners.get(event).push({ handler, opts });
    },
    removeEventListener(event, handler) {
      const list = listeners.get(event) || [];
      const index = list.findIndex((entry) => entry.handler === handler);
      if (index >= 0) list.splice(index, 1);
    },
    dispatch(event, payload) {
      for (const entry of listeners.get(event) || []) entry.handler(payload);
    },
  };
}

describe("long press menu", () => {
  function setup() {
    const timers = new Map();
    let nextTimer = 1;
    const vibrations = [];
    const triggered = [];
    const container = makeNode();
    const doc = makeNode();
    const win = { getSelection: () => null };
    const nav = { vibrate: (ms) => vibrations.push(ms) };
    const row = makeNode({ dataset: { notificationId: "n1", callbackId: "c1" } });
    const bubble = makeNode({
      dataset: {
        replyText: "元のメッセージ",
        replyName: "sora",
        messageTs: "2026-01-02T03:04:00Z",
      },
    });
    bubble.closest = (selector) => {
      if (selector === ".chat-line-bubble") return bubble;
      if (selector === ".chat-line") return row;
      return null;
    };
    const controller = longPress.createLongPressController(container, {
      onTrigger: (payload) => triggered.push(payload),
      doc,
      win,
      nav,
      setTimer: (fn, ms) => {
        const id = nextTimer++;
        timers.set(id, { fn, ms });
        return id;
      },
      clearTimer: (id) => timers.delete(id),
    });
    return { timers, vibrations, triggered, container, doc, bubble, controller };
  }

  it("triggers after 450ms and suppresses the following click once", () => {
    const { timers, vibrations, triggered, container, doc, bubble, controller } = setup();
    container.dispatch("pointerdown", {
      pointerId: 1,
      pointerType: "touch",
      clientX: 20,
      clientY: 20,
      target: bubble,
    });
    assert.equal(timers.size, 1);
    const [{ fn, ms }] = [...timers.values()];
    assert.equal(ms, longPress.LONG_PRESS_MS);
    assert.equal(bubble.classList.contains("pressing"), true);
    assert.equal(triggered.length, 0);

    fn();
    assert.equal(triggered.length, 1);
    assert.deepEqual(triggered[0].target, {
      type: "notification",
      notificationId: "n1",
      callbackId: "c1",
      text: "元のメッセージ",
      name: "sora",
      messageTs: "2026-01-02T03:04:00Z",
    });
    assert.equal(bubble.classList.contains("pressing"), false);
    assert.deepEqual(vibrations, [15]);

    let prevented = 0;
    let stopped = 0;
    let immediate = 0;
    container.dispatch("click", {
      preventDefault: () => { prevented += 1; },
      stopPropagation: () => { stopped += 1; },
      stopImmediatePropagation: () => { immediate += 1; },
    });
    assert.deepEqual([prevented, stopped, immediate], [1, 1, 1]);

    let nextPrevented = 0;
    container.dispatch("click", { preventDefault: () => { nextPrevented += 1; } });
    assert.equal(nextPrevented, 0);
    controller.destroy();
  });

  it("cancels when the pointer moves at least 10px", () => {
    const { timers, triggered, container, doc, bubble, controller } = setup();
    container.dispatch("pointerdown", {
      pointerId: 2,
      pointerType: "touch",
      clientX: 20,
      clientY: 20,
      target: bubble,
    });
    assert.equal(timers.size, 1);
    doc.dispatch("pointermove", { pointerId: 2, clientX: 30, clientY: 20 });
    assert.equal(timers.size, 0);
    assert.equal(bubble.classList.contains("pressing"), false);
    assert.equal(triggered.length, 0);
    controller.destroy();
  });

  it("leaves a held mouse button to text selection", () => {
    const { timers, container, bubble, controller } = setup();
    container.dispatch("pointerdown", {
      pointerId: 3, pointerType: "mouse", button: 0, clientX: 20, clientY: 20, target: bubble,
    });
    assert.equal(timers.size, 0);
    assert.equal(bubble.classList.contains("pressing"), false);
    controller.destroy();
  });
});
