// Optional browser E2E: build the binary and provide playwright-core and CHROME.
const { chromium } = require("playwright-core"),
  fs = require("fs"),
  http = require("http"),
  cp = require("child_process"),
  assert = require("assert");
(async () => {
  const mock = http.createServer((req, res) => {
    req.resume();
    req.on("end", () => {
      res.setHeader("Content-Type", "application/json");
      res.end(
        JSON.stringify({
          choices: [
            {
              finish_reason: "stop",
              message: { role: "assistant", content: "RUSTUI" },
            },
          ],
        }),
      );
    });
  });
  await new Promise((r) => mock.listen(0, "127.0.0.1", r));
  let child, browser;
  const errors = [];
  const temp = fs.mkdtempSync("/tmp/awui."),
    root = temp + "/data",
    state = temp + "/state",
    p = root + "/animas/example";
  try {
    fs.mkdirSync(p + "/assets", { recursive: true });
    fs.writeFileSync(p + "/IDENTITY.md", "test");
    fs.writeFileSync(
      p + "/status.json",
      JSON.stringify({ model: "openai/mock", enabled: true }),
    );
    for (const n of ["icon.png", "avatar_bustup.png"])
      fs.writeFileSync(
        p + "/assets/" + n,
        Buffer.from(
          "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZEAAAAASUVORK5CYII=",
          "base64",
        ),
      );
    child = cp.spawn("./target/debug/animaworks-v2", [root, state, "0"], {
      env: {
        PATH: "/usr/bin:/bin",
        AW_V2_STATIC: process.env.AW_V2_STATIC,
        AW_V2_OPENAI_BASE: "http://127.0.0.1:" + mock.address().port,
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
    // Isolated context with no owner cookie. No actual meeting or outbound message.
    fs.writeFileSync(p + "/permissions.json", JSON.stringify({
      commands: {}, external_tools: {allow: ["meeting"]},
    }));
    const vm = await browser.newContext();
    const page = await vm.newPage();
    await page.goto(origin + "/api/system/health");
    const privatePost = (path, data) => JSON.parse(cp.execFileSync("curl", [
      "-fsS", "--max-time", "5", "--unix-socket", state + "/api.sock",
      "-H", "Content-Type: application/json", "-d", JSON.stringify(data),
      "http://localhost/api/" + path,
    ]));
    const { ticket } = privatePost("meeting/example/ticket", {});
    assert.deepStrictEqual(await page.evaluate(async ticket => {
      const profile = "/api/voice/meeting-profile/example";
      const get = async path => (await fetch(path)).status;
      const login = async () => (await fetch("/_meeting", {
        method: "POST", headers: {"X-AW-Meeting":ticket},
      })).status;
      return [await get(profile), await login(), await login(), await get(profile),
        await get("/api/animas"),await get("/api/voice/meeting-profile/other")];
    },ticket),[401,204,401,200,403,403]);
    await page.addInitScript(() => {
      window.calls = [];
      window.joined = false;
      const real = window.fetch;
      window.fetch = (path, options) => {
        const u = new URL(path, location.href);
        if (!u.pathname.startsWith("/fake/")) return real(path,options);
        window.calls.push(u.pathname.slice(6));
        return Promise.resolve(Response.json({
          meeting: window.joined, muted: false, participants: [],
          left: true, shown: true, shared: true, posted: true,
        }));
      };
      // Silent virtual input. Do not capture a real microphone.
      navigator.mediaDevices.getUserMedia = async () =>
        new AudioContext().createMediaStreamDestination().stream;
    });
    await vm.clearCookies();
    await page.goto(origin + "/_meeting");
    assert.strictEqual(await page.evaluate(t => window.startMeeting(t,{anima:"example"}),ticket),false);
    const launch = privatePost("meeting/example/ticket", {});
    assert(await page.evaluate(t => window.startMeeting(t,{
      anima:"example",control:"/fake",board:"board",board_via:"control",control_token:"test-only"
    }),launch.ticket));
    assert.strictEqual(page.url(),origin+"/meeting.html");
    assert(await page.evaluate(() => !window.__awLaunch && !window.startMeeting && !sessionStorage.length));
    assert.strictEqual(await page.evaluate(async () => (await fetch("/api/animas")).status),403);
    await page.waitForFunction(() => window.calls.includes("state"));
    assert(!await page.evaluate(() => !!window.__meetingVoice?.isConnected));
    await page.evaluate(() => window.joined = true);
    await page.waitForFunction(() => window.__meetingVoice?.isConnected && window.__meetingVoice._vad?.running);
    assert(privatePost("internal/voice/meeting-board",{anima:"example",text:"test"}).ok);
    assert(privatePost("internal/voice/meeting-chat",{anima:"example",text:"test"}).posted);
    assert(privatePost("internal/voice/meeting-leave",{anima:"example"}).leaving);
    await page.waitForFunction(() => document.body.innerText.includes("退出しました") && !window.__meetingVoice.isConnected);
    assert.deepStrictEqual(await page.evaluate(() =>
      window.calls.filter(k => ["board","share","chat","leave"].includes(k))
    ), ["board","share","chat","leave"]);
    assert.strictEqual(await page.evaluate(async () => (await fetch("/meeting.html")).status),401);
    await vm.close();
    fs.unlinkSync(p + "/permissions.json");
    const c = await browser.newContext({ locale: "ja-JP" }),
      pg = await c.newPage();
    pg.on("pageerror", (e) => errors.push(e.message.slice(0, 120)));
    pg.on("response", (r) => {
      if (r.status() >= 400)
        errors.push([r.status(), new URL(r.url()).pathname]);
    });
    await pg.route("**/*", (r) =>
      r
        .request()
        .url()
        .startsWith(origin + "/")
        ? r.continue()
        : r.abort(),
    );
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
    fs.writeFileSync(
      root + "/shared/external_tasks.json",
      JSON.stringify({
        tasks: [{ status: "open", title: "test" }, { status: "closed" }],
      }),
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
    assert.equal((await get("external-tasks?status=open")).meta.total_count, 1);
    assert.equal(
      (await get("activity/recent?grouped=true")).groups[0].events[0].anima,
      "example",
    );
    assert.equal((await get("org/chart")).tree[0].name, "example");
    const bad = await post(api + "/chat/stream", {
      message: "invalid",
      images: [{ media_type: "image/png", data: "YWJj" }],
    });
    assert.equal(bad.status(), 400);
    assert.equal(fs.readdirSync(p + "/attachments").length, 1);

    for (const [f, v] of [
      ["identity", { content: "Updated" }],
      ["model", { model: "openai/mock2" }],
      [
        "permissions",
        {
          commands: { allow_all: false },
          external_tools: { allow_all: false },
        },
      ],
    ]) {
      let u = await c.request.put(api + "/" + f, {
        headers: { Origin: origin },
        data: v,
      });
      assert(u.ok(), f + " " + u.status());
    }

    const stored = fs.readFileSync(p + "/permissions.json", "utf8");
    assert.equal(
      (
        await c.request.put(api + "/permissions", {
          headers: { Origin: origin },
          data: { commands: {} },
        })
      ).status(),
      400,
    );
    assert(
      (
        await c.request.put(api + "/role", {
          headers: { Origin: origin },
          data: { role: "engineer" },
        })
      ).ok(),
    );
    assert.equal(fs.readFileSync(p + "/permissions.json", "utf8"), stored);
    assert.equal((await get("animas/example")).model, "openai/mock2");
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
    mock.close();
    fs.rmSync(temp, { recursive: true, force: true });
  }
})().catch((e) => {
  console.error(e);
  process.exitCode = 1;
});
