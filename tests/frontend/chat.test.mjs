// Chat page modules without a browser: node --test tests/frontend/*.test.mjs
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

const { newestHistoryTs, unsettledMessages } = await load("chat/live-messages.js");
const { bracketLinkedPaths, linkedFileKind, linkedFilePath, linkedFileUrl } = await load("chat/linked-file.js");
const threads = await load("chat/thread-logic.js", "const t = globalThis.__t;");

describe("live messages", () => {
  const at = (minute) => `2026-12-23T10:${String(minute).padStart(2, "0")}:00+09:00`;
  const history = (...items) => [{ messages: items.map(([role, content, minute]) => ({ role, content, ts: at(minute) })) }];
  const sent = (text, after) => ({ role: "user", text, afterTs: at(after), timestamp: at(after) });

  it("drops what history holds", () => {
    const live = [sent("はい", 1), { role: "assistant", text: "返信", timestamp: at(2) }];
    assert.deepEqual(unsettledMessages(live, history(["human", "はい", 2], ["assistant", "返信", 3])), []);
  });

  it("keeps a message whose words were also sent earlier", () => {
    const live = [sent("はい", 1)];
    assert.deepEqual(unsettledMessages(live, history(["human", "はい", 1])), live);
  });

  it("drops an interrupted reply once a later message has settled", () => {
    const live = [sent("A", 1), { role: "assistant", text: "途中", timestamp: at(1) }, sent("B", 2)];
    assert.deepEqual(unsettledMessages(live, history(["human", "A", 2], ["human", "B", 3])), []);
  });

  it("keeps a reply that is not stored yet when the one before had the same words", () => {
    const stored = history(["human", "A", 1], ["assistant", "了解です", 2], ["human", "B", 3]);
    const reply = { role: "assistant", text: "了解です", timestamp: at(3) };
    const left = unsettledMessages([sent("B", 2), reply], stored);
    assert.deepEqual(left, [reply]);
    assert.deepEqual(unsettledMessages(left, stored), [reply]);
    const later = history(["human", "A", 1], ["assistant", "了解です", 2], ["human", "B", 3], ["assistant", "了解です", 4]);
    assert.deepEqual(unsettledMessages(left, later), []);
  });

  it("finds the newest server time", () => {
    assert.equal(newestHistoryTs({ sessions: history(["human", "A", 1], ["assistant", "B", 4]) }), at(4));
    assert.equal(newestHistoryTs(null), "");
  });
});

describe("chat history", () => {
  it("keeps older pages when the newest page is loaded again", async () => {
    globalThis.__history = await load("chat/history-loader.js");
    globalThis.__live = { newestHistoryTs, unsettledMessages };
    const { ChatSessionManager } = await load("chat/session-manager.js", `
      const { createHistoryState, applyHistoryData, mergePolledHistory, hasHistoryContent, hasFeedConversation } = globalThis.__history;
      const { newestHistoryTs, unsettledMessages } = globalThis.__live;
      const basePath = "";`);
    const manager = ChatSessionManager.getInstance();
    const page = (hours, hasMore) => {
      const items = hours.map((hour) => {
        const ts = `2026-12-23T${hour}:00:00+09:00`;
        return { kind: "message", message: { ts, role: "human", content: hour } };
      });
      return { items, has_more: hasMore, next_before: hasMore ? items[0].message.ts : null };
    };
    const shown = () => manager.getHistoryState("sora", "default").sessions.flatMap((s) => s.messages).map((m) => m.content);
    await manager.loadHistory("sora", "default", 50, async () => page(["10", "11"], true));
    await manager.loadMoreHistory("sora", "default", 50, async () => page(["08", "09"], false));
    await manager.loadHistory("sora", "default", 50, async () => page(["11", "12"], true));
    assert.deepEqual(shown(), ["08", "09", "10", "11", "12"]);
  });
});

describe("thread names", () => {
  it("makes a first name from the message", () => {
    for (const [text, want] of [
      ["NASの構成を相談したい", "NASの構成を相談したい"],
      ["見積の件です。金額を確認して", "見積の件です"],
      ["/Users/user/Mobile\\ Documents/work/scan.pdf これ何？", "scan.pdf これ何"],
      ["/Users/user/Mobile Documents/work/Mr A 1.pdf\nどう思う", "Mr A 1.pdf"],
      ["> 引用\n\n- 返事です", "返事です"],
      ["https://example.com/a/b?c=1 を読んで", "example.com を読んで"],
      ["[Hermes からのメッセージ]\n疎通テスト", "疎通テスト"],
      ["あ".repeat(40), `${"あ".repeat(24)}…`],
      ["  \n", ""],
    ]) assert.equal(threads.provisionalTitle(text), want, text);
  });

  it("replaces only names that say nothing", () => {
    const ts = "2026-12-20T07:50:00+09:00";
    const list = [
      { id: "default", label: "メイン" },
      { id: "a", label: "スレッド 07:50", lastTs: ts },
      { id: "b", label: "/Users/user/Library/..." },
      { id: "c", label: "自分で付けた名前" },
      { id: "d", label: "新しいスレッド" },
      { id: "e", label: "古い名前" },
    ];
    const { list: named } = threads.applyThreadTitles(list, {
      b: { preview: "/Users/user/Library/work/a.pdf を見て" },
      c: { preview: "本文" },
      e: { title: "保存された題名", preview: "本文" },
    }, () => "12/20 07:50");
    assert.deepEqual(named.map((thread) => thread.label), [
      "メイン", "スレッド 12/20 07:50", "a.pdf を見て", "自分で付けた名前", "新しいスレッド", "保存された題名",
    ]);
    assert.equal(threads.applyThreadTitles(named, {}, () => "12/20 07:50").changed, false);
  });
});

describe("thread order", () => {
  it("lists recent threads first and archives stale ones after a merge", () => {
    const iso = (days) => new Date(Date.now() - days * 86400e3).toISOString();
    const merged = threads.mergeThreadsFromSessions([{ id: "default", label: "メイン" }], {
      threads: [["old", 30], ["new", 1], ["mid", 3]].map(([id, days]) => ({ thread_id: id, last_timestamp: iso(days) })),
    });
    assert.deepEqual(merged.map((thread) => thread.id), ["default", "new", "mid", "old"]);
    const { list } = threads.autoArchiveStaleThreads(merged);
    assert.deepEqual(list.filter((thread) => thread.archived).map((thread) => thread.id), ["old"]);
  });
});

describe("empty threads", () => {
  it("leave the archive, unless the server holds a conversation", () => {
    const list = [
      { id: "default", label: "メイン" },
      ...["gone", "kept"].map((id) => ({ id, label: "新しいスレッド", archived: true })),
      { id: "open", label: "新しいスレッド" },
    ];
    const merged = threads.mergeThreadsFromSessions(list, { threads: [{ thread_id: "kept", last_timestamp: "2026-12-20T00:00:00Z" }] });
    assert.deepEqual(merged.map((thread) => thread.id).sort(), ["default", "kept", "open"]);
  });
});

describe("linked files", () => {
  it("recognises paths on the server and nothing else", () => {
    assert.equal(linkedFilePath("sandbox:/home/user/work/報告.pdf"), "/home/user/work/報告.pdf");
    assert.equal(linkedFilePath("file:///home/user/a%20b.md"), "/home/user/a b.md");
    assert.equal(linkedFilePath("/home/user/100%.txt"), "/home/user/100%.txt");
    for (const other of ["https://example.com/home/a", "/api/animas", "#/chat", "", null]) assert.equal(linkedFilePath(other), "");
  });

  it("builds the URL and the view", () => {
    assert.equal(linkedFileUrl("sora", "/home/a b/#1.xlsx", { preview: true }), "/api/animas/sora/file-previews/home/a%20b/%231.xlsx");
    assert.equal(linkedFileKind("a.XLSX"), "xlsx");
    assert.equal(linkedFileKind("sale.ics"), "other");
  });

  it("brackets targets with spaces", () => {
    assert.equal(bracketLinkedPaths("[a](sandbox:/home/a b (1).pdf) [b](sandbox:/home/b.md)"), "[a](<sandbox:/home/a b (1).pdf>) [b](sandbox:/home/b.md)");
  });
});
