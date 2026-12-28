// Optional browser E2E: build the binary and provide playwright-core and CHROME.
const { chromium } = require("playwright-core"),
  fs = require("fs"),
  cp = require("child_process"),
  assert = require("assert");
(async () => {
  let child, browser;
  const errors = [];
  const temp = fs.mkdtempSync("/tmp/awui."),
    root = temp + "/data",
    state = temp + "/state",
    p = root + "/animas/example";
  try {
    fs.mkdirSync(p + "/assets", { recursive: true });
    fs.writeFileSync(p + "/IDENTITY.md", "test");
    fs.writeFileSync(root + "/config.json", JSON.stringify({
      setup_complete: true, locale: "ja", animas: { example: {} },
      credentials: { anthropic: { type: "api_key", api_key: "test-key" } },
      anima_defaults: { model: "claude-sonnet-4-6", credential: "anthropic", max_tokens: 1024 },
      human_notification: { enabled: false, channels: [], web_ui: false },
    }));
    fs.writeFileSync(root + "/auth.json", JSON.stringify({
      auth_mode: "local_trust", trust_localhost: true, owner: { username: "tester", role: "owner" },
    }));
    fs.writeFileSync(
      p + "/status.json",
      JSON.stringify({ model: "claude-sonnet-4-6", enabled: true }),
    );
    for (const n of ["icon.png", "avatar_bustup.png"])
      fs.writeFileSync(
        p + "/assets/" + n,
        Buffer.from(
          "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZEAAAAASUVORK5CYII=",
          "base64",
        ),
      );
    // The runtime server needs a v1 folder with its CLIs and an engine; both are stand-ins here.
    const v1 = temp + "/v1", home = temp + "/home", cli = temp + "/claude";
    fs.mkdirSync(v1 + "/.venv/bin", { recursive: true });
    fs.mkdirSync(home);
    fs.mkdirSync(state, { mode: 0o700 });
    for (const name of ["python", "animaworks", "animaworks-tool"])
      fs.writeFileSync(v1 + "/.venv/bin/" + name, "#!/bin/sh\nexit 0\n", { mode: 0o755 });
    fs.writeFileSync(root + "/permissions.global.json", "{}");
    const said = (event) => JSON.stringify({ type: "stream_event", event, session_id: "s1" });
    fs.writeFileSync(cli, `#!/bin/sh
case "$*" in *--version*) echo "2.1.0 (Claude Code)"; exit 0;; esac
echo "$*" >> "${temp}/argv"
while [ -e "${temp}/hold" ]; do sleep 0.1; done
cat <<'JSON'
${said({ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } })}
${said({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "RUSTUI" } })}
${said({ type: "content_block_stop", index: 0 })}
{"type":"result","subtype":"success","is_error":false,"result":"RUSTUI","session_id":"s1","num_turns":1}
JSON
`, { mode: 0o755 });
    child = cp.spawn("./target/debug/animaworks-v2", [root, state, "0"], {
      env: {
        PATH: "/usr/bin:/bin",
        AW_V2_STATIC: process.env.AW_V2_STATIC,
        AW_V2_RUNTIME: "1",
        HOME: home,
        ANIMAWORKS_V1_DIR: v1,
        ANIMAWORKS_CLAUDE_CLI: cli,
        AW_V2_WHISPER_BIN: process.env.AW_V2_WHISPER_BIN,
        AW_V2_WHISPER_MODEL: process.env.AW_V2_WHISPER_MODEL,
      },
      stdio: "inherit",
    });
    browser = await chromium.launch({
      executablePath: process.env.CHROME,
      headless: true,
      args: ["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream", "--autoplay-policy=no-user-gesture-required"],
    });
    for (let i = 0; i < 200 && !fs.existsSync(state + "/api.sock"); i++)
      await new Promise((resolve) => setTimeout(resolve, 25));
    assert(fs.existsSync(state + "/api.sock"), "server startup");
    const url = JSON.parse(
        cp.execFileSync("curl", [
          "-fsS",
          "--unix-socket",
          state + "/api.sock",
          "-XPOST",
          "http://localhost/api/web/ticket",
        ]),
      ).url,
      origin = new URL(url).origin;
    const c = await browser.newContext({ locale: "ja-JP" }),
      pg = await c.newPage();
    pg.on("pageerror", (e) => errors.push(e.message.slice(0, 120)));
    pg.on("response", (r) => {
      if (r.status() >= 400 && !r.url().includes("/assets/face/"))
        errors.push([r.status(), new URL(r.url()).pathname]);
    });
    // Nothing leaves the machine: the Markdown library comes from the vendored copy.
    const local = (r) => {
      const target = r.request().url();
      if (target.startsWith(origin + "/")) return r.continue();
      if (target.endsWith("/marked/marked.min.js"))
        return r.fulfill({ path: "vendor/marked/marked.min.js", contentType: "text/javascript" });
      return r.abort();
    };
    await pg.route("**/*", local);
    await pg.goto(url);
    await pg.waitForTimeout(1700);
    await pg
      .locator("textarea.chat-input")
      .first()
      .fill("Test", { timeout: 4500 });
    await pg
      .locator("button:has(.chat-send-icon)")
      .first()
      .click({ timeout: 3500 });
    await pg
      .getByText("RUSTUI", { exact: true })
      .first()
      .waitFor({ timeout: 6000 });
    await pg.reload();
    await pg
      .getByText("RUSTUI", { exact: true })
      .first()
      .waitFor({ timeout: 6000 });
    console.log("persist OK");
    // On touch screens a long press opens a menu: reply, copy, or select a part of the text.
    const phone = await browser.newContext({
      locale: "ja-JP", viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true,
      storageState: await c.storageState(), permissions: ["clipboard-read", "clipboard-write"],
    });
    const tp = await phone.newPage();
    tp.on("pageerror", (e) => errors.push(e.message.slice(0, 120)));
    await tp.route("**/*", local);
    await tp.goto(pg.url());
    const said1 = tp.locator(".chat-line-bubble.assistant", { hasText: "RUSTUI" }).first();
    await said1.waitFor({ timeout: 6000 });
    await tp.waitForTimeout(800);
    const touch = await phone.newCDPSession(tp), menu = tp.locator(".chat-msg-menu");
    const hold = async (target) => {
      const box = await target.boundingBox();
      const point = { x: box.x + 25, y: box.y + box.height / 2 };
      await touch.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [point] });
      await tp.waitForTimeout(750);
      await touch.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
      await tp.waitForTimeout(150);
    };
    await hold(said1);
    assert(await menu.isVisible(), "the long press opens the menu and its release keeps it open");
    if (process.env.SHOT) await tp.screenshot({ path: process.env.SHOT + ".menu.png" });
    await menu.locator('[data-menu-action="copy"]').tap();
    assert.equal(await tp.evaluate(() => navigator.clipboard.readText()), "RUSTUI");
    await menu.waitFor({ state: "detached" });
    await hold(said1);
    await menu.locator('[data-menu-action="select"]').tap();
    if (process.env.SHOT) await tp.screenshot({ path: process.env.SHOT + ".select.png" });
    // Headless Chrome never selects by long press, so check that nothing blocks it and select by mouse.
    const part = menu.locator(".chat-msg-menu-text");
    assert(await part.evaluate((el) => getComputedStyle(el.firstElementChild || el).userSelect === "text"
      && el.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true }))), "nothing blocks a long press");
    await part.getByText("RUSTUI").dblclick();
    assert.equal(await tp.evaluate(() => String(getSelection()).trim()), "RUSTUI", "text can be selected");
    await menu.locator('[data-menu-action="close"]').tap();
    await hold(said1);
    await tp.touchscreen.tap(195, 60);
    await menu.waitFor({ state: "detached", timeout: 2000 }); // a tap outside closes it
    await hold(said1);
    await menu.locator('[data-menu-action="reply"]').tap();
    await tp.locator(".chat-line-reply-chip").first().waitFor({ timeout: 2000 });
    await phone.close();
    // A mouse selects by dragging, however long the button is held first.
    const text = await pg.locator(".chat-line-bubble.assistant p", { hasText: "RUSTUI" }).first().boundingBox();
    await pg.mouse.move(text.x + 1, text.y + text.height / 2);
    await pg.mouse.down();
    await pg.waitForTimeout(700);
    await pg.mouse.move(text.x + text.width + 2, text.y + text.height / 2, { steps: 5 });
    await pg.mouse.up();
    assert.equal(await pg.evaluate(() => String(getSelection()).trim()), "RUSTUI", "a mouse can select");
    assert.equal(await pg.locator(".chat-msg-menu").count(), 0);
    await pg.evaluate(() => getSelection().removeAllRanges());
    console.log("message menu OK");
    // The model button opens a popover with the model and effort of the thread, on phones too.
    const model = pg.locator('[data-chat-id="chatPageModel"]').first(),
      effort = pg.locator('[data-chat-id="chatPageEffort"]').first(),
      button = pg.locator(".chat-model-btn").first();
    await pg.setViewportSize({ width: 390, height: 844 });
    assert(!(await model.isVisible()), "closed at first");
    await button.click();
    assert(await model.isVisible() && await effort.isVisible(), "popover on phones");
    assert(await model.locator("option").count() > 1, "models are listed");
    await pg.setViewportSize({ width: 1280, height: 720 });
    await effort.selectOption("low");
    await pg.locator("textarea.chat-input").first().click();
    assert(!(await model.isVisible()), "a click outside closes it");
    await pg.waitForTimeout(800);
    await pg.reload();
    await pg.getByText("RUSTUI", { exact: true }).first().waitFor({ timeout: 6000 });
    assert.equal(await effort.inputValue(), "low", "the effort is remembered");
    // Click a sent message, change it, and the conversation restarts from there.
    await pg.locator(".chat-line-bubble.user").last().click();
    await pg.locator(".chat-line-editor-input").fill("Changed");
    await pg.locator(".chat-line-editor-confirm").click();
    await pg.locator(".chat-line-bubble.user", { hasText: "Changed" }).waitFor({ timeout: 6000 });
    await pg.waitForTimeout(1500);
    assert.equal(await pg.locator(".chat-line-bubble.user").count(), 1, "the old message is gone");
    assert.equal(await pg.locator(".chat-line-bubble.user").first().getAttribute("data-raw-text"), "Changed");
    assert.match(fs.readFileSync(temp + "/argv", "utf8").trim().split("\n").pop(), /--effort low/);
    console.log("redo and effort OK");
    // While one thread works, a message in another is worked on at once.
    const send = async (text) => {
      await pg.locator("textarea.chat-input").first().fill(text);
      await pg.locator("button:has(.chat-send-icon)").first().click();
    };
    const runs = () => fs.readFileSync(temp + "/argv", "utf8").split("--output-format").length;
    const before = runs();
    fs.writeFileSync(temp + "/hold", "");
    await send("Long work");
    await pg.locator(".think").first().waitFor({ timeout: 6000 });
    await pg.locator('[data-chat-id="chatNewThreadBtn"]').first().click();
    await send("Second thread");
    for (let i = 0; i < 60 && runs() < before + 2; i++) await pg.waitForTimeout(100);
    assert.equal(runs(), before + 2, "both threads run while neither has finished");
    if (process.env.SHOT) await pg.screenshot({ path: process.env.SHOT });
    fs.unlinkSync(temp + "/hold");
    await pg.getByText("RUSTUI", { exact: true }).first().waitFor({ timeout: 6000 });
    console.log("two threads at once OK");
    for (const route of [
      "",
      "board",
      "task-board",
      "activity",
      "settings",
      "chat",
    ]) {
      await pg.goto(origin + "/#/" + route);
      await pg.waitForTimeout(850);
      assert.equal(
        await pg.locator("a.nav-item.active").count(),
        1,
        route || "home",
      );
    }
    const api = origin + "/api/animas/example";
    const post = (url, data) =>
      c.request.post(url, { headers: { Origin: origin }, data });
    const r = await post(api + "/chat/stream", {
      message: "Read file",
      files: [
        {
          name: "test.txt",
          media_type: "text/plain",
          data: Buffer.alloc(2200000, 65).toString("base64"),
        },
      ],
    });
    console.log("upload", r.status(), (await r.text()).includes("RUSTUI"));
    assert(r.ok() && (await r.text()).includes("RUSTUI"));
    const name = fs.readdirSync(p + "/attachments")[0];
    assert(
      (
        await (
          await c.request.get(api + "/attachments/" + encodeURIComponent(name))
        ).body()
      ).equals(Buffer.alloc(2200000, 65)),
    );
    console.log("download verified");
    const get = async (route) => {
      const res = await c.request.get(origin + "/api/" + route);
      assert(res.ok(), route);
      return res.json();
    };
    fs.mkdirSync(root + "/shared/channels", { recursive: true });
    const ts = new Date().toISOString();
    fs.writeFileSync(
      root + "/shared/channels/news.jsonl",
      JSON.stringify({ ts, from: "example", text: "note" }),
    );
    fs.mkdirSync(p + "/activity_log", { recursive: true });
    const localDay = new Date(
      Date.now() - new Date().getTimezoneOffset() * 60000,
    )
      .toISOString()
      .slice(0, 10);
    fs.writeFileSync(
      p + "/activity_log/" + localDay + ".jsonl",
      JSON.stringify({ ts, type: "cron_executed" }),
    );
    assert.equal((await get("channels/news")).messages[0].text, "note");
    assert.equal(
      (await get("activity/recent?grouped=true")).groups[0].events[0].anima,
      "example",
    );
    assert.equal((await get("org/chart")).tree[0].name, "example");
    const put = (route, data) =>
      c.request.put(origin + "/api/settings/" + route, {
        headers: { Origin: origin },
        data,
      });
    assert((await put("activity-level", { activity_level: 80 })).ok());
    assert.equal(
      (
        await (
          await c.request.get(origin + "/api/settings/activity-level")
        ).json()
      ).activity_level,
      80,
    );
    assert.equal(
      (await put("activity-level", { activity_level: 0 })).status(),
      400,
    );
    assert.equal(
      (
        await put("activity-schedule", {
          activity_schedule: [
            { start: "08:00", end: "12:00", level: 80 },
            { start: "10:00", end: "14:00", level: 100 },
          ],
        })
      ).status(),
      400,
    );
    assert((await post(api + "/stop", {})).ok());
    assert((await post(api + "/start", {})).ok());
    assert.deepEqual(errors, []);
    console.log("pages, management and settings OK");
    if (process.env.AW_V2_WHISPER_BIN) {
      cp.execFileSync("say", [
        "-v",
        "Kyoko",
        "-o",
        temp + "/a.wav",
        "--data-format=LEI16@16000",
        "こんにちは。今日は音声のテストをしています。",
      ]);
      const wav = fs.readFileSync(temp + "/a.wav");
      const voice = await pg.evaluate(
        async (bytes) =>
          new Promise((resolve, reject) => {
            const w = new WebSocket(
                "ws://" + location.host + "/ws/voice/example",
              ),
              events = [];
            const end = () => {
              w.close();
              resolve(events);
            };
            setTimeout(end, 20000);
            w.onmessage = (e) => {
              if (typeof e.data !== "string") {
                events.push("audio " + e.data.size);
                end();
                return;
              }
              const m = JSON.parse(e.data);
              events.push([m.type, m.state || m.text || m.message]);
              if (m.state === "ready") {
                w.send(Uint8Array.from(atob(bytes), (c) => c.charCodeAt(0)));
                w.send('{"type":"speech_end"}');
              }
            };
          }),
        wav.subarray(wav.indexOf("data") + 8).toString("base64"),
      );
      console.log("voice", voice);
      assert(
        voice.some((x) => x[0] === "transcript" && x[1].includes("テスト")),
      );
      assert(
        voice.some((x) => typeof x === "string" && x.startsWith("audio ")),
      );
    }
  } finally {
    if (browser) await browser.close();
    if (child) child.kill();
    fs.rmSync(temp, { recursive: true, force: true });
  }
})().catch((e) => {
  console.error(e);
  process.exitCode = 1;
});
