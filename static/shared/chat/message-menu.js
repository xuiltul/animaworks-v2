// ── Message Menu ────────────────────────────────
// A long press on a bubble opens this sheet: reply, copy all, or pick a part of the text.
// Bubbles cannot be selected on touch screens (the press would fight the browser's own
// selection), so the last choice shows the message on a page where selection works normally.

import { t } from "../i18n.js";

const ICONS = {
  reply: '<path d="M9 14 4 9l5-5"/><path d="M4 9h10.5a5.5 5.5 0 0 1 0 11H11"/>',
  copy: '<rect x="9" y="9" width="12" height="12" rx="2"/><path d="M5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1"/>',
  select: '<path d="M9 4h2a1 1 0 0 1 1 1v14a1 1 0 0 1-1 1H9"/><path d="M15 4h-2a1 1 0 0 0-1 1v14a1 1 0 0 0 1 1h2"/><path d="M8 8H4v8h4"/><path d="M16 8h4v8h-4"/>',
};
const NOT_TEXT = "button, details, audio, video, img, input, textarea, .streaming-cursor, .chat-human-notify-actions, .chat-line-editor";
const COPIED_MS = 700;

/** Copy text; `host` holds the fallback field, since everything outside an open dialog is inert. */
export async function copyText(text, host) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const field = document.createElement("textarea");
    field.value = text;
    field.readOnly = true;
    field.style.cssText = "position:fixed;top:0;opacity:0;";
    host.appendChild(field);
    field.select();
    let copied = false;
    try { copied = document.execCommand("copy"); } catch { /* reported by the caller */ }
    field.remove();
    return copied;
  }
}

function _button(action, label) {
  const button = document.createElement("button");
  button.type = "button";
  button.className = "chat-msg-menu-item";
  button.dataset.menuAction = action;
  button.innerHTML = `<svg viewBox="0 0 24 24" aria-hidden="true">${ICONS[action]}</svg><span></span>`;
  button.lastElementChild.textContent = label;
  return button;
}

/** The message as shown in the bubble, without its controls. */
function _selectableBody(bubble, rawText) {
  const body = document.createElement("div");
  body.className = "chat-msg-menu-text";
  const copy = bubble.cloneNode(true);
  copy.querySelectorAll(NOT_TEXT).forEach((node) => node.remove());
  copy.querySelectorAll("[id]").forEach((node) => node.removeAttribute("id"));
  if (copy.textContent.trim()) {
    body.append(...copy.childNodes);
  } else {
    body.classList.add("plain");
    body.textContent = rawText;
  }
  return body;
}

export function openMessageMenu({ bubble, target, onReply }) {
  document.querySelector(".chat-msg-menu")?.close();
  const rawText = bubble.dataset.rawText || target.text || bubble.textContent || "";
  const body = _selectableBody(bubble, rawText);
  const dialog = document.createElement("dialog");
  dialog.className = "chat-msg-menu";
  dialog.setAttribute("aria-label", t("chat.line.menu"));

  const preview = document.createElement("p");
  preview.className = "chat-msg-menu-preview";
  preview.textContent = body.textContent.trim().slice(0, 160);
  const copy = _button("copy", t("chat.line.copy"));
  const close = document.createElement("button");
  close.type = "button";
  close.className = "chat-msg-menu-close";
  close.dataset.menuAction = "close";
  close.textContent = t("common.aria_close");
  dialog.append(preview, _button("reply", t("chat.line.reply")));
  if (rawText.trim()) dialog.append(copy, _button("select", t("chat.line.select_text")));
  dialog.append(close);

  function showText() {
    const hint = document.createElement("p");
    hint.className = "chat-msg-menu-hint";
    hint.textContent = t("chat.line.select_hint");
    copy.lastElementChild.textContent = t("chat.line.copy_all");
    dialog.classList.add("selecting");
    dialog.replaceChildren(hint, body, copy, close);
    body.scrollTop = 0;
  }

  // The finger that opened the menu is still down: its release must not press anything here.
  let pressed = false;
  dialog.addEventListener("pointerdown", () => { pressed = true; });
  dialog.addEventListener("click", async (event) => {
    if (!pressed && event.detail !== 0) return;
    if (event.target === dialog) {
      // The sheet's own padding also reports the dialog; only the backdrop closes it.
      const box = dialog.getBoundingClientRect();
      const inside = event.clientX >= box.left && event.clientX <= box.right
        && event.clientY >= box.top && event.clientY <= box.bottom;
      if (!inside) dialog.close();
      return;
    }
    const action = event.target.closest("[data-menu-action]")?.dataset.menuAction;
    if (action === "close") dialog.close();
    else if (action === "reply") {
      dialog.close();
      onReply?.(target);
    } else if (action === "select") showText();
    else if (action === "copy") {
      const copied = await copyText(rawText, dialog);
      if (!copied && !dialog.classList.contains("selecting")) showText();
      copy.lastElementChild.textContent = t(copied ? "chat.line.copied" : "chat.line.copy_failed");
      if (copied) setTimeout(() => dialog.close(), COPIED_MS);
    }
  });
  dialog.addEventListener("close", () => dialog.remove());
  document.body.appendChild(dialog);
  dialog.showModal();
  return dialog;
}
