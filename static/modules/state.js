/* ── State & DOM refs ──────────────────────── */

import { bracketLinkedPaths, linkedFileKind, linkedFilePath, linkedFileUrl } from "../shared/chat/linked-file.js";
import { basePath } from "/shared/base-path.js";
import {
  escapeAttr,
  escapeHtml,
  nowTimeStr,
  smartTimestamp,
  timeStr,
} from "/shared/html-utils.js";
export { escapeAttr, escapeHtml, nowTimeStr, smartTimestamp, timeStr };

export const state = {
  uiTheme: "default",
  currentUser: null,
  currentUserRole: null,
  authMode: null,
  demoMode: false,
  animas: [],            // AnimaStatus[]
  selectedAnima: null,   // string (name)
  animaDetail: null,     // full detail object
  // chatHistories removed — now managed by ChatSessionManager
  activeMemoryTab: "episodes",
  activeRightTab: "state",
  wsConnected: false,
  sessionList: null,      // cached session list for selected anima
};

const $id = (id) => document.getElementById(id);

export const dom = {
  systemStatus: $id("systemStatus"),
  systemStatusText: $id("systemStatusText"),
  loginScreen: $id("loginScreen"),
  userList: $id("userList"),
  guestLoginBtn: $id("guestLoginBtn"),
  userInfo: $id("userInfo"),
  currentUserLabel: $id("currentUserLabel"),
  logoutBtn: $id("logoutBtn"),
};

// ── Helpers ────────────────────────────────

export function statusClass(status) {
  if (!status) return "status-offline";
  const s = status.toLowerCase();
  if (s === "idle" || s === "running") return "status-idle";
  if (s === "thinking" || s === "processing" || s === "busy" || s === "bootstrapping") return "status-thinking";
  if (s === "error") return "status-error";
  return "status-offline";
}

// ── KaTeX integration ────────────────────────
// The bundled UI loads the formula library only when a text may hold a formula;
// "aw:math-ready" then asks for that text to be drawn again.
let _mathLoading = null;
function _ensureMath(text) {
  if (_mathInitialized || _mathLoading || !window.__awLoadMath || !/\$|\\[([]/.test(text)) return;
  _mathLoading = window.__awLoadMath().then(() => {
    _initMath();
    document.dispatchEvent(new CustomEvent("aw:math-ready"));
  }).catch(() => { _mathLoading = null; });
}

let _mathInitialized = false;
function _initMath() {
  if (_mathInitialized || typeof markedKatex === "undefined") return;
  marked.use(markedKatex({ throwOnError: false, output: "htmlAndMathml" }));
  _mathInitialized = true;
}

let _katexInitialized = false;
function _ensureKatex(text) {
  _ensureMath(text);
  if (_katexInitialized) return;
  _initMath();
  marked.use({ extensions: [_cjkStrongExtension], tokenizer: { del: _doubleTildeOnly } });
  _katexInitialized = true;
}

// Only "~~" strikes text out. With marked's single "~" too, paths such as
// "com~apple~CloudDocs" and ranges such as "10~20" lose their tildes.
function _doubleTildeOnly(src) {
  return /^~(?!~)/.test(src) ? undefined : false; // false: marked's own rule
}

// CommonMark only closes "**" when it is followed by a space or punctuation,
// so Japanese like "**桜庭 咲良（さくら）**と申します" stayed as literal
// asterisks. This tokenizer runs before marked's own and ignores flanking.
const _cjkStrongExtension = {
  name: "cjkStrong",
  level: "inline",
  start(src) {
    const i = src.indexOf("**");
    return i < 0 ? undefined : i;
  },
  tokenizer(src) {
    const m = /^\*\*(?![\s*])([^\n]*?[^\s*])\*\*/.exec(src);
    if (!m) return undefined;
    return { type: "strong", raw: m[0], text: m[1], tokens: this.lexer.inlineTokens(m[1]) };
  },
};

const _markedRenderer = new marked.Renderer();
const _origLinkRenderer = _markedRenderer.link.bind(_markedRenderer);
_markedRenderer.link = function (token) {
  const path = _mdAnimaCtx && linkedFilePath(token.href);
  if (path) return _linkedFileHtml(path, this.parser.parseInline(token.tokens));
  const html = _origLinkRenderer(token);
  return html.replace(/^<a /, '<a target="_blank" rel="noopener noreferrer" ');
};
let _mdAnimaCtx = null;

/** A link to a file on the server opens in the file viewer, or downloads if it has no view. */
function _linkedFileHtml(path, label) {
  const name = path.split("/").pop();
  const kind = linkedFileKind(name);
  const href = escapeAttr(basePath + linkedFileUrl(_mdAnimaCtx, path));
  const viewer = kind === "other"
    ? ` download="${escapeAttr(name)}"`
    : ` data-chat-file-preview data-anima="${escapeAttr(_mdAnimaCtx)}" data-path="${escapeAttr(path)}"`
      + ` data-name="${escapeAttr(name)}" data-kind="${kind}"`;
  return `<a href="${href}" class="chat-linked-file" title="${escapeAttr(name)}"${viewer}>${label}</a>`;
}

function _resolveAnimaSrc(src) {
  if (!_mdAnimaCtx || !src) return src;
  const path = linkedFilePath(src);
  if (path) return escapeAttr(`${basePath}${linkedFileUrl(_mdAnimaCtx, path)}?inline=1`);
  if (src.startsWith("attachments/")) {
    const file = src.slice("attachments/".length);
    return `${basePath}/api/animas/${encodeURIComponent(_mdAnimaCtx)}/attachments/${encodeURIComponent(file)}`;
  }
  if (src.startsWith("assets/")) {
    const file = src.slice("assets/".length);
    return `${basePath}/api/animas/${encodeURIComponent(_mdAnimaCtx)}/assets/${encodeURIComponent(file)}`;
  }
  return src;
}

_markedRenderer.image = function (token) {
  // Models also write videos and documents as images.
  const path = _mdAnimaCtx && linkedFilePath(token.href);
  if (path && linkedFileKind(path) !== "image") return _linkedFileHtml(path, escapeHtml(token.text || path.split("/").pop()));
  const src = _resolveAnimaSrc(token.href || "");
  const alt = escapeHtml(token.text || "Image");
  return `<img src="${src}" alt="${alt}" class="chat-attached-image" loading="lazy" onerror="this.onerror=null;this.classList.add('chat-attached-image-error');this.alt='Image unavailable';" />`;
};

_markedRenderer.code = function (token) {
  const lang = (token.lang || "").trim();
  const fileMatch = lang.match(/^file:(.+)$/i);
  if (!fileMatch) {
    const escaped = escapeHtml(token.text || "");
    const langClass = lang ? ` class="language-${escapeHtml(lang)}"` : "";
    return `<pre><code${langClass}>${escaped}</code></pre>`;
  }
  const filename = fileMatch[1].trim();
  const content = token.text || "";
  if (content.length > 100 * 1024) {
    const id = window.__registerArtifactContent?.(content) || "";
    return `<div class="text-artifact-card" data-filename="${escapeAttr(filename)}" data-content-id="${escapeAttr(id)}">` +
      `<span class="text-artifact-icon">\uD83D\uDCC4</span>` +
      `<span class="text-artifact-name">${escapeHtml(filename)}</span>` +
      `</div>`;
  }
  return `<div class="text-artifact-card" data-filename="${escapeAttr(filename)}" data-content="${escapeAttr(content)}">` +
    `<span class="text-artifact-icon">\uD83D\uDCC4</span>` +
    `<span class="text-artifact-name">${escapeHtml(filename)}</span>` +
    `</div>`;
};

const _markedOptions = { breaks: true, renderer: _markedRenderer };

// ── Foster-parenting prevention ──────────────────
// An unclosed <table> in the HTML string makes the HTML5 parser enter
// "in table" mode where non-table end tags (</div>) are ignored.
// This causes subsequent chat-msg-row elements to nest inside the
// previous bubble.  Round-tripping through a detached element forces
// the browser to auto-close every tag, producing well-formed HTML.
const _sanitizerEl = document.createElement("div");

// An unclosed <select>, <div> or <details> breaks the surrounding structure the same way.
const _UNCLOSED_RISK_RE = /<(?:table|select|div|details)\b/i;

function _ensureClosedTags(html) {
  if (!html || !_UNCLOSED_RISK_RE.test(html)) return html;
  _sanitizerEl.innerHTML = html;
  return _sanitizerEl.innerHTML;
}

// A "---" line right under a paragraph is a Setext <h2> in Markdown. Anima
// replies join progress notes with single newlines and then a "---" divider,
// which turned every note into one big bold heading. Treat it as a rule.
export function breakSetextHeadings(text) {
  if (typeof text !== "string" || !text.includes("---")) return text;
  const lines = text.split("\n");
  const out = [];
  let inFence = false;
  for (const line of lines) {
    if (/^\s{0,3}(```|~~~)/.test(line)) inFence = !inFence;
    if (!inFence && /^\s{0,3}-{3,}\s*$/.test(line) && out.length && out[out.length - 1].trim() !== "") {
      out.push("");
    }
    out.push(line);
  }
  return out.join("\n");
}

export function renderMarkdown(text, animaName) {
  _ensureKatex(text);
  _mdAnimaCtx = animaName || null;
  try {
    return _ensureClosedTags(marked.parse(bracketLinkedPaths(breakSetextHeadings(text)), _markedOptions));
  } catch {
    return escapeHtml(text);
  } finally {
    _mdAnimaCtx = null;
  }
}

export function renderSafeMarkdown(text) {
  if (!text) return "";
  _ensureKatex(text);
  try {
    return _ensureClosedTags(marked.parse(breakSetextHeadings(escapeHtml(text)), _markedOptions));
  } catch {
    return escapeHtml(text);
  }
}
