// Goals page pure logic: node --test tests/frontend/goals.test.mjs
import { describe, it } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

function load(path) {
  const source = readFileSync(new URL(path, import.meta.url), "utf8")
    .replace(/^import\b[\s\S]*?;$/gm, "");
  return import(`data:text/javascript;base64,${Buffer.from(source).toString("base64")}`);
}

const logic = await load("../../static/pages/goals/logic.js");

// A deterministic translator: tests assert keys and interpolation values.
function translate(key, vars = {}) {
  const pairs = Object.keys(vars).sort().map((name) => `${name}=${vars[name]}`);
  return pairs.length ? `${key}|${pairs.join(",")}` : key;
}

describe("goal grouping and badge", () => {
  it("counts review goals and goals with questions as needing the human", () => {
    const goals = [
      { id: "g1", status: "review", questions: 0 },
      { id: "g2", status: "active", questions: 2 },
      { id: "g3", status: "waiting", questions: 1 },
      { id: "g4", status: "active", questions: 0 },
      { id: "g5", status: "closed", questions: 0 },
      { id: "g6", status: "paused", questions: 0 },
    ];
    assert.equal(logic.badgeCount(goals), 3);
    assert.equal(logic.badgeCount([]), 0);
    assert.equal(logic.badgeCount(null), 0);
    assert.equal(logic.needsHuman({ status: "review" }), true);
    assert.equal(logic.needsHuman({ status: "active", questions: "1" }), true);
    assert.equal(logic.needsHuman({ status: "active", questions: 0 }), false);
  });

  it("keeps questions ahead of other cards in the needs group", () => {
    const groups = logic.groupGoals([
      { id: "a", status: "active", questions: 0 },
      { id: "b", status: "review", questions: 0 },
      { id: "c", status: "waiting", questions: 0 },
      { id: "d", status: "paused", questions: 0 },
      { id: "e", status: "closed", questions: 0 },
      { id: "f", status: "active", questions: 1 },
    ]);
    assert.deepEqual(groups.map((entry) => entry.key), ["needs", "running", "waiting", "paused", "closed"]);
    assert.deepEqual(groups.find((entry) => entry.key === "needs").goals.map((g) => g.id), ["b", "f"]);
    assert.deepEqual(groups.find((entry) => entry.key === "running").goals.map((g) => g.id), ["a"]);
    assert.deepEqual(groups.find((entry) => entry.key === "waiting").goals.map((g) => g.id), ["c"]);
    assert.deepEqual(groups.find((entry) => entry.key === "paused").goals.map((g) => g.id), ["d"]);
    assert.deepEqual(groups.find((entry) => entry.key === "closed").goals.map((g) => g.id), ["e"]);
  });

  it("maps statuses to allowed actions", () => {
    assert.deepEqual(logic.allowedActions({ status: "active" }), ["pause", "close"]);
    assert.deepEqual(logic.allowedActions({ status: "waiting" }), ["pause", "close"]);
    assert.deepEqual(logic.allowedActions({ status: "paused" }), ["resume", "close"]);
    assert.deepEqual(logic.allowedActions({ status: "review" }), ["close", "send_back"]);
    assert.deepEqual(logic.allowedActions({ status: "closed" }), []);
    assert.deepEqual(logic.allowedActions("active"), ["pause", "close"]);
    assert.deepEqual(logic.allowedActions(null), []);
  });
});

describe("goal waits", () => {
  it("puts waits for the human first without changing relative order", () => {
    const waits = [
      { id: "w1", for_human: false },
      { id: "w2", for_human: true },
      { id: "w3", for_human: false },
      { id: "w4", for_human: true },
    ];
    assert.deepEqual(logic.sortedWaits(waits).map((w) => w.id), ["w2", "w4", "w1", "w3"]);
    assert.deepEqual(logic.sortedWaits(null), []);
  });

  it("summarizes unique waits and falls back to the status reason", () => {
    assert.equal(
      logic.waitSummary({
        waits: [
          { what: "reply from alpha" },
          { what: "reply from alpha" },
          { what: "task beta" },
        ],
      }),
      "reply from alpha · task beta",
    );
    assert.equal(logic.waitSummary({ waits: [], status_reason: "nothing to do" }), "nothing to do");
    assert.equal(logic.waitSummary({}), "");
  });

  it("marks due times as overdue only at or after the due moment", () => {
    const now = Date.parse("2026-01-15T12:00:00Z");
    assert.equal(logic.isOverdue("2026-01-15T11:59:59Z", now), true);
    assert.equal(logic.isOverdue("2026-01-15T12:00:00Z", now), true);
    assert.equal(logic.isOverdue("2026-01-15T12:00:01Z", now), false);
    assert.equal(logic.isOverdue("", now), false);
    assert.equal(logic.isOverdue("not-a-date", now), false);
    assert.equal(logic.isOverdue(null, now), false);
  });

  it("describes wake conditions", () => {
    const now = Date.parse("2026-01-15T12:00:00Z");
    assert.equal(logic.waitWakeText({ wake: { type: "message", from: ["alpha", "beta"] } }, translate, now),
      "goals.wake_message_from|names=alpha, beta");
    assert.equal(logic.waitWakeText({ wake: { type: "message", from: [] } }, translate, now),
      "goals.wake_message_any");
    assert.equal(logic.waitWakeText({ wake: { type: "task", task_id: "t-1" } }, translate, now),
      "goals.wake_task|id=t-1");
    assert.equal(logic.waitWakeText({ wake: { type: "file", path: "notes/a.md" } }, translate, now),
      "goals.wake_file|path=notes/a.md");
    assert.equal(logic.waitWakeText({ wake: { type: "none" } }, translate, now), "goals.wake_none");
    assert.equal(logic.waitWakeText({ wake: { type: "time", at: "2026-01-15T13:00:00Z" } }, translate, now),
      "goals.wake_time|time=goals.time_in_hours|count=1");
  });
});

describe("goal time text", () => {
  const now = Date.parse("2026-01-15T12:00:00Z");

  it("uses relative text for recent and near times", () => {
    assert.equal(logic.timeText("2026-01-15T12:00:30Z", now, translate), "goals.time_soon");
    assert.equal(logic.timeText("2026-01-15T11:59:30Z", now, translate), "goals.time_just_now");
    assert.equal(logic.timeText("2026-01-15T12:05:00Z", now, translate), "goals.time_in_minutes|count=5");
    assert.equal(logic.timeText("2026-01-15T11:55:00Z", now, translate), "goals.time_minutes_ago|count=5");
    assert.equal(logic.timeText("2026-01-15T14:00:00Z", now, translate), "goals.time_in_hours|count=2");
    assert.equal(logic.timeText("2026-01-15T10:00:00Z", now, translate), "goals.time_hours_ago|count=2");
    assert.equal(logic.timeText("2026-01-18T12:00:00Z", now, translate), "goals.time_in_days|count=3");
    assert.equal(logic.timeText("2026-01-12T12:00:00Z", now, translate), "goals.time_days_ago|count=3");
  });

  it("uses absolute local text for older dates and unknown for bad input", () => {
    const far = logic.timeText("2026-02-01T12:00:00Z", now, translate);
    assert.match(far, /^2026-\d{2}-\d{2} \d{2}:\d{2}$/);
    assert.equal(logic.timeText("bad", now, translate), "goals.time_unknown");
    assert.equal(logic.timeText(null, now, translate), "goals.time_unknown");
  });

  it("formats durations with translation keys", () => {
    assert.equal(logic.formatDuration(500, translate), "goals.duration_seconds|value=0.5");
    assert.equal(logic.formatDuration(12_000, translate), "goals.duration_seconds|value=12");
    assert.equal(logic.formatDuration(90_000, translate), "goals.duration_minutes|value=2");
    assert.equal(logic.formatDuration(5_400_000, translate), "goals.duration_hours|value=1.5");
  });
});

describe("goal usage", () => {
  it("builds seven local-day rows newest first and normalizes entries", () => {
    const now = new Date(2026, 0, 15, 12, 0, 0).getTime();
    const usage = {
      "2026-01-15": {
        turns: 2,
        input_tokens: 100,
        output_tokens: 50,
        cache_read_tokens: 20,
        cache_write_tokens: 5,
        duration_ms: 1500,
      },
      "2026-01-14": { turns: 1 },
      "2026-01-01": { turns: 9 },
    };
    const rows = logic.usageLast7Days(usage, now);
    assert.equal(rows.length, 7);
    assert.equal(rows[0].date, "2026-01-15");
    assert.equal(rows[0].turns, 2);
    assert.equal(rows[0].input_tokens, 100);
    assert.equal(rows[0].output_tokens, 50);
    assert.equal(rows[0].cache_read_tokens, 20);
    assert.equal(rows[0].cache_write_tokens, 5);
    assert.equal(rows[0].duration_ms, 1500);
    assert.equal(rows[1].date, "2026-01-14");
    assert.equal(rows[1].turns, 1);
    assert.equal(rows[1].input_tokens, 0);
    assert.equal(rows[6].date, "2026-01-09");
    assert.equal(rows[6].turns, 0);
  });

  it("prefers the server's usage_today and falls back to usage for today", () => {
    const now = new Date(2026, 0, 15, 12, 0, 0).getTime();
    const direct = logic.usageToday({ usage_today: { turns: 3, input_tokens: 7 } }, now);
    assert.equal(direct.turns, 3);
    assert.equal(direct.input_tokens, 7);
    const fallback = logic.usageToday({ usage: { "2026-01-15": { turns: 2 } } }, now);
    assert.equal(fallback.turns, 2);
    assert.equal(logic.usageToday({ usage: {} }, now), null);
    assert.equal(logic.usageTokens(fallback), 0);
    assert.equal(logic.usageCache({ cache_read_tokens: 4, cache_write_tokens: 6 }), 10);
    assert.equal(logic.formatCount(12345), "12,345");
    assert.equal(logic.formatCount(undefined), "0");
  });
});

describe("goal evidence, messages and events", () => {
  it("turns only http(s) evidence into links", () => {
    const items = logic.evidenceItems([
      "  https://example.test/report  ",
      "http://example.test/notes",
      "plain text",
      "",
      { id: "ignored" },
    ]);
    assert.equal(items.length, 4);
    assert.equal(items[0].trimmed, "https://example.test/report");
    assert.equal(items[0].url, "https://example.test/report");
    assert.equal(items[1].url, "http://example.test/notes");
    assert.equal(items[2].url, "");
    assert.equal(items[3].url, "");
    assert.deepEqual(logic.evidenceItems(null), []);
  });

  it("selects common message fields and falls back to the goal thread id", () => {
    const message = { sender: "alpha", text: "ready", timestamp: "2026-01-15T12:00:00Z" };
    assert.equal(logic.messageFrom(message), "alpha");
    assert.equal(logic.messageBody(message), "ready");
    assert.equal(logic.messageTime(message), "2026-01-15T12:00:00Z");
    assert.equal(logic.messageFrom({ from: "beta", content: "hi" }), "beta");
    assert.equal(logic.messageBody({ from: "beta", content: "hi" }), "hi");
    assert.equal(logic.messageTime({ ts: 1 }), "1");
    assert.equal(logic.goalThreadId({ id: "g123", thread_id: "custom" }), "goal-g123");
    assert.equal(logic.goalThreadId({ id: "g123" }), "goal-g123");
    assert.equal(logic.goalThreadId({ thread_id: "custom" }), "custom");
    assert.equal(logic.goalThreadId(null), "");
  });

  it("explains why an event happened and labels known types", () => {
    assert.equal(
      logic.eventDetail({ data: { reason: "quiet timer elapsed", from: ["alpha"], path: "notes/a.md" } }),
      "quiet timer elapsed · alpha · notes/a.md",
    );
    assert.equal(logic.eventDetail({ data: { status: "waiting", note: "waiting for reply" } }), "waiting for reply · waiting");
    assert.equal(logic.eventDetail({ data: "plain reason" }), "plain reason");
    assert.equal(logic.eventDetail({ data: { other: { nested: true } } }), "");
    assert.equal(logic.eventDetail(null), "");
    const known = new Set(["goals.event_wake", "goals.status_review", "goals.group_needs"]);
    const lookup = (key) => (known.has(key) ? `tr:${key}` : key);
    assert.equal(logic.eventTypeLabel("wake", lookup), "tr:goals.event_wake");
    assert.equal(logic.eventTypeLabel("custom_type", lookup), "custom_type");
    assert.equal(logic.statusLabel("review", lookup), "tr:goals.status_review");
    assert.equal(logic.statusLabel("custom", lookup), "custom");
    assert.equal(logic.groupLabel("needs", lookup), "tr:goals.group_needs");
  });
});

describe("goals i18n keys", () => {
  it("has valid JSON and the same new keys in all three locales", () => {
    const files = ["ja.json", "en.json", "ko.json"];
    const maps = files.map((file) =>
      JSON.parse(readFileSync(new URL(`../../static/i18n/${file}`, import.meta.url), "utf8")));
    for (const messages of maps) {
      const newKeys = Object.keys(messages).filter((key) => key === "nav.goals" || key.startsWith("goals."));
      assert.ok(newKeys.length > 0);
      for (const key of newKeys) {
        assert.equal(typeof messages[key], "string");
        assert.ok(messages[key].trim().length > 0, `${key} must not be empty`);
      }
    }
    const keySets = maps.map((messages) =>
      Object.keys(messages).filter((key) => key === "nav.goals" || key.startsWith("goals.")).sort());
    assert.deepEqual(keySets[0], keySets[1]);
    assert.deepEqual(keySets[1], keySets[2]);
  });
});
