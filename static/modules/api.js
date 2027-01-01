/* ── API Helper ────────────────────────────── */

import { createLogger } from "../shared/logger.js";
import { basePath } from "../shared/base-path.js";
import { recall, remember, storeGeneration } from "./local-store.js";

const logger = createLogger("api");
const _inflightRequests = new Map();

// The body and ETag of recent JSON answers. Asking again with the ETag costs a few
// bytes while nothing has changed, which is what most polls find.
const _known = new Map();
const KNOWN_MAX = 80;
const KNOWN_MAX_CHARS = 1_000_000;
/* The last answer to what the pages list, shown again while the line is down. Nothing
   that may carry a secret is here: not the configuration, not the vault. */
const KEPT = /^\/api\/(system\/(status|connections|scheduler)|notifications\/awaiting|external-tasks|task-board(\/summary|\/outcomes)?|activity\/recent|org\/chart|usage|goals(\/[^/?]+\/[^/?]+)?|hub\/(info|members)|users|auth\/me|settings\/(activity-level|openai-auth|anthropic-auth|cli-tools)|animas)(\?|$)/;

/** A read that is still running after this is on a dead connection. */
const READ_TIMEOUT_MS = 60_000;

function _prefixed(path) {
  if (basePath && path.startsWith(`${basePath}/`)) return path;
  if (basePath && path.startsWith("/")) return `${basePath}${path}`;
  return path;
}

/**
 * Send a base-path aware JSON API request.
 *
 * Use `rawResponse` for binary or HEAD requests. `throwOnHttpError: false` and
 * `acceptedStatuses` are available when the caller needs to inspect statuses.
 */
function _inflightKey(path, opts) {
  const method = String(opts.method || "GET").toUpperCase();
  if (method !== "GET" && method !== "HEAD") return null;
  if (method === "GET" && opts.rawResponse) return null;
  if (opts.signal) return null;

  const url = _prefixed(path);
  const headers = [...new Headers(opts.headers || {}).entries()].sort(([a], [b]) => a.localeCompare(b));
  return JSON.stringify([
    method,
    url,
    opts.cache || "no-store",
    headers,
    Boolean(opts.rawResponse),
    Boolean(opts.redirectOnUnauthorized ?? true),
    Boolean(opts.logErrors ?? true),
    Boolean(opts.throwOnHttpError ?? true),
    [...(opts.acceptedStatuses || [])].sort(),
  ]);
}

export function api(path, opts = {}) {
  const key = _inflightKey(path, opts);
  if (key && _inflightRequests.has(key)) return _inflightRequests.get(key);

  const request = _sendRequest(path, opts);
  if (key) {
    _inflightRequests.set(key, request);
    request.then(
      () => { if (_inflightRequests.get(key) === request) _inflightRequests.delete(key); },
      () => { if (_inflightRequests.get(key) === request) _inflightRequests.delete(key); },
    );
  }
  return request;
}

function _reportNetwork(ok) {
  if (typeof document !== "undefined" && typeof CustomEvent === "function") {
    document.dispatchEvent?.(new CustomEvent("aw:net", { detail: { ok } }));
  }
}

async function _sendRequest(path, opts = {}) {
  const {
    redirectOnUnauthorized = true,
    logErrors = true,
    acceptedStatuses = [],
    rawResponse = false,
    throwOnHttpError = true,
    ...fetchOpts
  } = opts;
  const generation = storeGeneration();
  const keep = (data) => {
    if (KEPT.test(path) && generation === storeGeneration()) void remember(`get:${path}`, data);
    return data;
  };
  try {
    fetchOpts.credentials = "same-origin";
    if (!fetchOpts.cache) fetchOpts.cache = "no-store";
    const url = _prefixed(path);
    const callerSignal = fetchOpts.signal;
    const isRead = String(fetchOpts.method || "GET").toUpperCase() === "GET" && !rawResponse;
    const known = isRead ? _known.get(url) : null;
    if (known) {
      const headers = new Headers(fetchOpts.headers || {});
      headers.set("If-None-Match", known.etag);
      fetchOpts.headers = headers;
    }
    if (isRead && !fetchOpts.signal && typeof AbortSignal?.timeout === "function") {
      fetchOpts.signal = AbortSignal.timeout(READ_TIMEOUT_MS);
    }
    const res = await fetch(url, fetchOpts).catch(async (err) => {
      if (callerSignal?.aborted) throw err;
      _reportNetwork(false);
      if (isRead && typeof document !== "undefined") document.dispatchEvent?.(new CustomEvent("aw:read-missed", { detail: { path } }));
      const kept = isRead && KEPT.test(path) ? await recall(`get:${path}`) : null;
      if (kept === null) throw err;
      return { kept };
    });
    if (res.kept !== undefined) return res.kept;
    _reportNetwork(true);
    if (known && res.status === 304) return JSON.parse(known.text);

    if (res.status === 401 && redirectOnUnauthorized) {
      // Redirect to the top-level login screen on auth failure. Reloading the
      // current page loops on sub-apps like /workspace/ that start from a
      // saved username and hit 401 again on every load.
      if (logErrors) logger.warn("Unauthorized, redirecting to login", { url: path });
      // Without this the next start would trust the remembered session and come back here.
      try { localStorage.removeItem("aw-boot"); } catch { /* storage unavailable */ }
      window.location.href = `${basePath}/`;
      throw new Error("Unauthorized");
    }

    if (!res.ok && throwOnHttpError && !acceptedStatuses.includes(res.status)) {
      if (logErrors) logger.error("API request failed", { url: path, status: res.status, statusText: res.statusText });
      const payload = await res.json().catch(() => ({}));
      const detail = payload?.detail;
      const message = (typeof detail === "string" ? detail : detail?.message) || payload?.message || payload?.error;
      const error = new Error(message || `API ${res.status}: ${res.statusText}`);
      error.status = res.status;
      error.payload = payload;
      throw error;
    }
    if (!isRead) return rawResponse ? res : res.json();
    const etag = res.headers?.get?.("etag");
    if (!etag || res.status !== 200) return res.ok ? keep(await res.json()) : res.json();
    const text = await res.text();
    _known.delete(url);
    if (text.length <= KNOWN_MAX_CHARS) {
      _known.set(url, { etag, text });
      if (_known.size > KNOWN_MAX) _known.delete(_known.keys().next().value);
    }
    return keep(JSON.parse(text));
  } catch (err) {
    if (logErrors && err.message && !err.message.startsWith("API ") && err.message !== "Unauthorized" && !err.status) {
      logger.error("Network error", { url: path, error: err.message });
    }
    throw err;
  }
}
