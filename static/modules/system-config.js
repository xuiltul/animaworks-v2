/* ── System config, read once per page load ──── */

import { api } from "./api.js";

let _promise = null;

/** The server's UI settings. Start-up needs them in several places; they travel once. */
export function systemConfig() {
  if (!_promise) {
    _promise = api("/api/system/config", { redirectOnUnauthorized: false });
    _promise.catch(() => { _promise = null; });
  }
  return _promise;
}

/** The few settings kept on the device for the next start. */
export function bootConfig(config) {
  return {
    locale: config?.locale || "ja",
    theme: config?.ui?.theme || "default",
    demoMode: config?.ui?.demo_mode === true,
  };
}
