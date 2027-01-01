/* AnimaWorks service worker.
   Keeps the UI's own files on the device, so the home-screen app opens without waiting
   for the network. `scripts/web/build.mjs` fills in FILES; the server fills in the base
   path and the version. Conversations are not handled here (modules/local-store.js). */

const BASE = "__AW_BASE__";
const VERSION = "__AW_VERSION__";
/** path under /_v/<version>/ -> content hash */
const FILES = {/*AW_FILES*/};

const FILE_CACHE = "aw-files-v1"; // keyed by content hash: an update fetches only what changed
const MEDIA_CACHE = "aw-media-v1"; // avatars
const MEDIA_MAX = 300;
const SHELL_PATH = `${BASE}/`;
const shellKey = (version) => `${BASE}/_sw/shell/${version}`;
const fileKey = (hash) => `${BASE}/_sw/file/${hash}`;
const versionedPrefix = `${BASE}/_v/`;

async function fetchInto(cache, url, key, mode = "default") {
  const res = await fetch(url, { cache: mode, credentials: "same-origin" });
  if (!res.ok || res.redirected) throw new Error(`${res.status} ${url}`);
  await cache.put(key, res.clone());
  return res;
}

async function install() {
  const cache = await caches.open(FILE_CACHE);
  const missing = [];
  for (const [path, hash] of Object.entries(FILES)) {
    if (!(await cache.match(fileKey(hash)))) missing.push([path, hash]);
  }
  // A few at a time: on a slow line the page that is open keeps some room, and what has
  // arrived stays even when the line drops before the end.
  const worker = async () => {
    for (let next = missing.shift(); next; next = missing.shift()) {
      const [path, hash] = next;
      await fetchInto(cache, `${versionedPrefix}${VERSION}/${path}`, fileKey(hash));
    }
  };
  await Promise.all([worker(), worker(), worker()]);
  const shell = await fetchInto(cache, SHELL_PATH, shellKey(VERSION), "no-store");
  // The server was updated again in the middle: the page would name files not held here.
  if (!(await shell.text()).includes(`${versionedPrefix}${VERSION}/`)) {
    await cache.delete(shellKey(VERSION));
    throw new Error("version changed during install");
  }
}

async function activate() {
  const cache = await caches.open(FILE_CACHE);
  const keep = new Set([shellKey(VERSION), ...Object.values(FILES).map(fileKey)]);
  for (const req of await cache.keys()) {
    if (!keep.has(new URL(req.url).pathname)) await cache.delete(req);
  }
  await self.clients.claim();
}

async function serveShell(request) {
  const held = await caches.match(shellKey(VERSION), { cacheName: FILE_CACHE });
  return held || fetch(request);
}

async function serveFile(request, path) {
  const hash = FILES[path];
  const cache = await caches.open(FILE_CACHE);
  const held = await cache.match(fileKey(hash));
  if (held) {
    // A kept response remembers the address it came from, and a module's imports resolve
    // against that: after an update the page would run old and new copies side by side.
    // A response made here takes the address that was asked for.
    return new Response(held.body, { headers: { "Content-Type": held.headers.get("Content-Type") || "" } });
  }
  const res = await fetch(request);
  if (res.ok) await cache.put(fileKey(hash), res.clone());
  return res;
}

/** The avatar URL carries its validator (`v=`), so a held copy is never out of date. */
async function serveMedia(request) {
  const cache = await caches.open(MEDIA_CACHE);
  const held = await cache.match(request);
  if (held) return held;
  const res = await fetch(request);
  if (res.ok && res.status === 200) {
    await cache.put(request, res.clone());
    const keys = await cache.keys();
    for (const old of keys.slice(0, Math.max(0, keys.length - MEDIA_MAX))) await cache.delete(old);
  }
  return res;
}

/** Faces keep one address when redrawn: show the held one, and look for a newer one now and then. */
const FACE_CHECK_MS = 30 * 60 * 1000;
const faceChecked = new Map();
async function serveFace(event) {
  const { request } = event;
  const cache = await caches.open(MEDIA_CACHE);
  const held = await cache.match(request);
  const refresh = async () => {
    const res = await fetch(request);
    if (res.status === 200) await cache.put(request, res.clone());
    return res;
  };
  if (!held) return refresh();
  if (Date.now() - (faceChecked.get(request.url) || 0) > FACE_CHECK_MS) {
    faceChecked.set(request.url, Date.now());
    event.waitUntil(refresh().catch(() => {}));
  }
  return held;
}

self.addEventListener("install", (event) => event.waitUntil(install()));
self.addEventListener("activate", (event) => event.waitUntil(activate()));

self.addEventListener("message", (event) => {
  if (event.data === "skip-waiting") self.skipWaiting();
});

self.addEventListener("fetch", (event) => {
  const { request } = event;
  if (request.method !== "GET") return;
  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;

  if (request.mode === "navigate") {
    if (url.pathname === SHELL_PATH) event.respondWith(serveShell(request));
    return;
  }
  if (url.pathname.startsWith(versionedPrefix)) {
    const path = url.pathname.slice(versionedPrefix.length).replace(/^[^/]+\//, "");
    if (Object.hasOwn(FILES, path)) event.respondWith(serveFile(request, path));
    return;
  }
  // Small pictures without a version in the address are handled like faces.
  const asset = /\/api\/animas\/[^/]+\/assets\//.test(url.pathname);
  if (asset && (url.pathname.includes("/assets/face/")
      || (url.searchParams.has("size") && !url.searchParams.has("v")))) {
    event.respondWith(serveFace(event));
    return;
  }
  if (asset && url.searchParams.has("v") && !request.headers.has("range")) {
    event.respondWith(serveMedia(request));
  }
});
