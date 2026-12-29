// ── Chat Page (Orchestrator) ──────────────────
import { t } from "/shared/i18n.js";
import { createPaneHost } from "./chat/pane-host.js";

let _host = null;

function readTarget(options = {}) {
  let params = options?.params;
  if (!params && options?.query) params = new URLSearchParams(options.query);
  if (!params && typeof window !== "undefined") {
    const hash = window.location?.hash || "";
    const queryIndex = hash.indexOf("?");
    if (queryIndex >= 0) params = new URLSearchParams(hash.slice(queryIndex + 1));
  }
  if (!params || typeof params.get !== "function") return null;
  const anima = params.get("anima") || params.get("owner") || "";
  if (!anima) return null;
  const thread = params.get("thread") || params.get("thread_id") || "default";
  return { anima, thread: thread || "default", label: params.get("label") || "" };
}

export function render(container, options = {}) {
  container.innerHTML = `
    <div class="chat-page-layout" data-chat-id="chatPageLayout">
      <div class="chat-pane-host" data-chat-id="chatPaneHost"></div>
    </div>
  `;

  _host = createPaneHost(container);
  _host.bindSharedEvents();
  _host.restoreLayout();
  if (_host.panes.length === 0) _host.addPane();
  const target = readTarget(options);
  if (target) void _host.openConversation(target.anima, target.thread, target.label);
}

export function destroy() {
  if (!_host) return;
  _host.destroy();
  _host = null;
}

export function splitPane() {
  return _host?.splitPane() ?? null;
}

function getPaneHost() {
  return _host;
}
