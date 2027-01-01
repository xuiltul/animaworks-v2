// Off line, a page gets the last answer. Secrets are never among what is kept.
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import test from "node:test";

registerHooks({
  resolve: (specifier, context, next) =>
    next(specifier.startsWith("/shared/") ? new URL(`../../static${specifier}`, import.meta.url).href : specifier, context),
});

const every = globalThis.setInterval;
globalThis.setInterval = (...args) => every(...args).unref(); // the logger's timer must not hold the run open
globalThis.window = Object.assign(globalThis, { addEventListener() {} });
globalThis.document = { querySelector: () => null, dispatchEvent() {} }; // read while the modules load
const rows = new Map();
const request = (result) => ({ result });
globalThis.indexedDB = {
  open() {
    const db = {
      transaction() {
        const tx = { objectStore: () => ({ get: (key) => request(rows.get(key)), put: (row) => request(rows.set(row.key, row)) }) };
        setTimeout(() => tx.oncomplete(), 0);
        return tx;
      },
    };
    const req = request(db);
    setTimeout(() => req.onsuccess(), 0);
    return req;
  },
};
let down = false;
globalThis.fetch = async (url) => {
  if (down) throw new TypeError("Load failed");
  return new Response(JSON.stringify({ url }), { headers: { etag: 'W/"1"' } });
};
const { api } = await import("../../static/modules/api.js");
const quiet = { logErrors: false };

test("a lost read answers with the last copy; secrets and writes do not", async () => {
  for (const path of ["/api/goals", "/api/users", "/api/vault/overview", "/api/system/config"]) await api(path, quiet);
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.deepEqual([...rows.keys()].sort(), ["get:/api/goals", "get:/api/users"]);
  down = true;
  assert.match((await api("/api/goals", quiet)).url, /\/api\/goals$/);
  for (const path of ["/api/vault/overview", "/api/system/config", "/api/usage"]) await assert.rejects(api(path, quiet), /Load failed/);
  await assert.rejects(api("/api/goals", { ...quiet, method: "POST" }), /Load failed/);
});
