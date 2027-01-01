/* ── On-device store ───────────────────────────
   What the chat showed last, so the next start paints it at once and the network only
   has to bring what changed. Everything here belongs to the signed-in user and is
   dropped on logout, on a rejected session, and when another user signs in. */

const DB_NAME = "aw-local";
const STORE = "kv";
const BOOT_KEY = "aw-boot";
const MAX_AGE_MS = 30 * 24 * 3600 * 1000;
const MAX_ENTRIES = 300;
const MAX_ENTRY_CHARS = 1_500_000;
const MEDIA_CACHE = "aw-media-v1";

let _dbPromise = null;
/** key -> JSON already stored, so an unchanged poll writes nothing */
const _stored = new Map();
let _generation = 0;

function _open() {
  if (_dbPromise) return _dbPromise;
  _dbPromise = new Promise((resolve, reject) => {
    if (typeof indexedDB === "undefined") { reject(new Error("no indexedDB")); return; }
    const req = indexedDB.open(DB_NAME, 1);
    req.onupgradeneeded = () => req.result.createObjectStore(STORE, { keyPath: "key" }).createIndex("at", "at");
    req.onsuccess = () => {
      // iOS closes the connection of a suspended app; open again on the next use.
      req.result.onclose = () => { _dbPromise = null; };
      resolve(req.result);
    };
    req.onerror = () => reject(req.error);
    req.onblocked = () => reject(new Error("indexedDB blocked"));
  });
  _dbPromise.catch(() => { _dbPromise = null; });
  return _dbPromise;
}

async function _run(mode, work) {
  for (let attempt = 0; ; attempt += 1) {
    try {
      const db = await _open();
      return await new Promise((resolve, reject) => {
        const tx = db.transaction(STORE, mode);
        const req = work(tx.objectStore(STORE));
        tx.oncomplete = () => resolve(req?.result);
        tx.onerror = () => reject(tx.error);
        tx.onabort = () => reject(tx.error);
      });
    } catch (err) {
      _dbPromise = null;
      if (attempt > 0) throw err;
    }
  }
}

/** Keep `value` under `key`. Never throws: losing the copy only costs speed. */
export async function remember(key, value) {
  const json = JSON.stringify(value);
  if (!json || json.length > MAX_ENTRY_CHARS || _stored.get(key) === json) return;
  _stored.set(key, json);
  const generation = _generation;
  try {
    await _run("readwrite", (store) => (generation === _generation ? store.put({ key, json, at: Date.now() }) : null));
  } catch {
    _stored.delete(key);
  }
}

/** Changes when the store is emptied: what was gathered before must not be written after. */
export const storeGeneration = () => _generation;

/** The value kept under `key`, or null. Never throws. */
export async function recall(key) {
  try {
    const row = await _run("readonly", (store) => store.get(key));
    if (!row || Date.now() - row.at > MAX_AGE_MS) return null;
    _stored.set(key, row.json);
    return JSON.parse(row.json);
  } catch {
    return null;
  }
}

/** When `key` was last written (epoch ms), 0 when it is not held. */
export async function rememberedAt(key) {
  try {
    return (await _run("readonly", (store) => store.get(key)))?.at || 0;
  } catch {
    return 0;
  }
}

/** Drop entries that are too old or too many. */
export async function tidyLocalStore() {
  try {
    const rows = await _run("readonly", (store) => store.index("at").getAllKeys());
    const extra = rows.slice(0, Math.max(0, rows.length - MAX_ENTRIES));
    await _run("readwrite", (store) => {
      for (const key of extra) store.delete(key);
      const old = store.index("at").openCursor(IDBKeyRange.upperBound(Date.now() - MAX_AGE_MS));
      old.onsuccess = () => { if (old.result) { old.result.delete(); old.result.continue(); } };
      return old;
    });
  } catch { /* tried again on the next start */ }
}

/** Remove everything that belongs to the signed-in user from this device. */
export async function forgetLocalData() {
  _generation += 1;
  _stored.clear();
  try { localStorage.removeItem(BOOT_KEY); localStorage.removeItem("aw-avatars"); } catch { /* storage unavailable */ }
  await Promise.allSettled([
    _run("readwrite", (store) => store.clear()),
    typeof caches === "undefined" ? null : caches.delete(MEDIA_CACHE),
  ]);
}

// ── Start-up facts: read synchronously, before the first paint ──

/** @returns {{ user: object, config: object } | null} */
export function readBoot() {
  try {
    const boot = JSON.parse(localStorage.getItem(BOOT_KEY) || "null");
    return boot?.user?.username ? boot : null;
  } catch {
    return null;
  }
}

export function writeBoot(patch) {
  try {
    const boot = { ...JSON.parse(localStorage.getItem(BOOT_KEY) || "{}"), ...patch };
    localStorage.setItem(BOOT_KEY, JSON.stringify(boot));
  } catch { /* storage unavailable: every start asks the server first */ }
}
