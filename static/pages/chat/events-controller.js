// ── Event Binding Controller ──────────────────
import { saveDraft, chatInputMaxHeight } from "./ctx.js";
import { clearReplyTarget, getReplyTarget, setReplyTarget, replyChipContent, replyRemovalKey } from "../../shared/chat/reply-target.js";

function _positionDropdown(menu, trigger, { align = "right" } = {}) {
  const rect = trigger.getBoundingClientRect();
  const gap = 5;
  menu.style.position = "fixed";
  menu.style.top = `${rect.bottom + gap}px`;
  menu.style.bottom = "auto";

  if (align === "beside") {
    // Open next to a rail button (left column) instead of over the sidebar.
    menu.style.right = "auto";
    menu.style.left = `${rect.right + gap}px`;
    menu.style.top = "auto";
    menu.style.bottom = `${Math.max(8, window.innerHeight - rect.bottom)}px`;
  } else if (align === "right") {
    menu.style.left = "auto";
    menu.style.right = `${window.innerWidth - rect.right}px`;
  } else {
    menu.style.right = "auto";
    menu.style.left = `${rect.left}px`;
  }

  requestAnimationFrame(() => {
    const mRect = menu.getBoundingClientRect();
    if (mRect.right > window.innerWidth - 8) {
      menu.style.left = "auto";
      menu.style.right = "8px";
    }
    if (mRect.left < 8) {
      menu.style.right = "auto";
      menu.style.left = "8px";
    }
    if (align === "beside" && mRect.top < 8) {
      menu.style.bottom = "auto";
      menu.style.top = `${rect.bottom + gap}px`;
    }
    if (align !== "beside" && mRect.bottom > window.innerHeight - 8) {
      menu.style.top = "auto";
      menu.style.bottom = `${window.innerHeight - rect.top + gap}px`;
    }
  });
}

function _resetDropdownPosition(menu) {
  menu.style.position = "";
  menu.style.top = "";
  menu.style.bottom = "";
  menu.style.left = "";
  menu.style.right = "";
}

export function createEventsController(ctx) {
  const $ = ctx.$;
  const { state, deps } = ctx;
  const { t } = deps;

  function addListener(id, event, handler) {
    const el = $(id);
    if (el) {
      el.addEventListener(event, handler);
      state.boundListeners.push({ el, event, handler });
    }
  }

  let _replyFlashTimer = null;

  function _showReplyChip(show) {
    const chip = $("chatReplyChip");
    const slot = $("chatReplySlot");
    if (chip) chip.hidden = !show;
    if (slot) slot.hidden = !show;
  }

  function showReplyTarget(target) {
    const normalized = setReplyTarget(state, {
      ...target,
      animaName: state.selectedAnima,
      threadId: state.selectedThreadId,
    });
    const chip = $("chatReplyChip");
    const nameEl = $("chatReplyName");
    const quoteEl = $("chatReplyText");
    if (!chip || !nameEl || !quoteEl) {
      $("chatPageInput")?.focus();
      return;
    }
    if (!normalized) {
      _showReplyChip(false);
      $("chatPageInput")?.focus();
      return;
    }
    const { name, quote } = replyChipContent(normalized, normalized.name || state.selectedAnima || "");
    nameEl.textContent = name;
    quoteEl.textContent = quote;
    chip.classList.remove("failed");
    _showReplyChip(true);
    $("chatPageInput")?.focus();
  }

  function clearChatReplyTarget() {
    clearReplyTarget(state);
    const chip = $("chatReplyChip");
    const nameEl = $("chatReplyName");
    const quoteEl = $("chatReplyText");
    if (chip) {
      chip.hidden = true;
      chip.classList.remove("failed");
    }
    const slot = $("chatReplySlot");
    if (slot) slot.hidden = true;
    if (nameEl) nameEl.textContent = "";
    if (quoteEl) quoteEl.textContent = "";
  }

  function showReplyError(message) {
    const chip = $("chatReplyChip");
    const quoteEl = $("chatReplyText");
    if (!chip || !quoteEl) return;
    chip.classList.add("failed");
    quoteEl.textContent = message;
    _showReplyChip(true);
  }

  function _flashReplySource(target) {
    const messages = $("chatPageMessages");
    if (!messages || !target) return;
    const bubbles = [...messages.querySelectorAll(".chat-line-bubble")];
    const ts = target.messageTs || "";
    let bubble = ts ? bubbles.find((el) => el.dataset.messageTs === ts) : null;
    if (!bubble && target.notificationId) {
      bubble = bubbles.find((el) => el.dataset.notificationId === target.notificationId) || null;
    }
    if (!bubble && target.text) {
      bubble = bubbles.find((el) =>
        (el.dataset.replyText || el.dataset.rawText || "") === target.text) || null;
    }
    if (!bubble) return;
    const row = bubble.closest(".chat-line") || bubble;
    const reduced = window.matchMedia?.("(prefers-reduced-motion: reduce)")?.matches;
    row.scrollIntoView?.({ behavior: reduced ? "auto" : "smooth", block: "center" });
    bubble.classList.remove("reply-flash");
    void bubble.offsetWidth;
    bubble.classList.add("reply-flash");
    if (_replyFlashTimer) clearTimeout(_replyFlashTimer);
    _replyFlashTimer = setTimeout(() => bubble.classList.remove("reply-flash"), 1200);
  }

  function isImeEvent(e) {
    return Boolean(e?.isComposing || e?.keyCode === 229);
  }

  function paneIsFocused() {
    const host = state.paneHost;
    if (host?.getFocused) {
      const focused = host.getFocused();
      if (focused) return focused.ctx === ctx || focused.el === state.container;
    }
    const paneEl = state.container;
    if (!paneEl) return true;
    if (paneEl.classList?.contains("focused")) return true;
    const active = document.activeElement;
    if (active && paneEl.contains?.(active)) return true;
    const anyFocused = typeof document.querySelector === "function"
      ? document.querySelector(".chat-pane.focused")
      : null;
    return !anyFocused;
  }

  function closeOpenMenu() {
    let closed = false;
    const area = $("chatAddConversationArea");
    if (area?.classList.contains("open")) {
      area.classList.remove("open");
      const menu = $("chatAddConversationMenu");
      if (menu) _resetDropdownPosition(menu);
      closed = true;
    }
    const threadDropdown = $("chatThreadDropdown");
    if (threadDropdown?.classList.contains("open")) {
      threadDropdown.classList.remove("open");
      const menu = $("chatThreadDropdownMenu");
      if (menu) _resetDropdownPosition(menu);
      closed = true;
    }
    const userMenu = $("chatUnifiedUserMenu");
    if (userMenu?.classList.contains("open")) {
      userMenu.classList.remove("open");
      closed = true;
    }
    return closed;
  }

  function hasOpenOverlay() {
    const selectors = [
      ".chat-file-viewer-overlay",
      ".text-artifact-modal-overlay",
      ".aw-call-screen:not([hidden])",
      ".aw-memory-overlay:not([hidden])",
      ".chat-waiting-list",
      "#chatBustupOverlay.visible",
    ];
    for (const selector of selectors) {
      if (document.querySelector(selector)) return true;
    }
    return false;
  }

  function bindPaneEvents() {
    const showBg = $("chatShowBackground");
    if (showBg) {
      showBg.checked = localStorage.getItem("aw-chat-show-bg") !== "false";
      const handleShowBgChange = () => {
        localStorage.setItem("aw-chat-show-bg", showBg.checked ? "true" : "false");
        ctx.controllers.renderer.renderChat(false);
      };
      showBg.addEventListener("change", handleShowBgChange);
      state.boundListeners.push({ el: showBg, event: "change", handler: handleShowBgChange });
    }
    addListener("chatReplyCancel", "click", clearChatReplyTarget);
    addListener("chatReplyChip", "click", (e) => {
      if (e.target?.closest?.(".chat-line-reply-cancel")) return;
      _flashReplySource(getReplyTarget(state));
    });

    // Add conversation picker
    addListener("chatAddConversationBtn", "click", e => {
      e.stopPropagation();
      const area = $("chatAddConversationArea");
      if (!area) return;
      const nextOpen = !area.classList.contains("open");
      area.classList.toggle("open", nextOpen);
      if (nextOpen) {
        ctx.controllers.anima.renderAddConversationMenu();
        const menu = $("chatAddConversationMenu");
        const btn = $("chatAddConversationBtn");
        if (menu && btn) _positionDropdown(menu, btn, { align: "beside" });
      }
    });
    const closeMenu = e => {
      const area = $("chatAddConversationArea");
      if (!area || !area.classList.contains("open")) return;
      if (e.target instanceof Element && area.contains(e.target)) return;
      area.classList.remove("open");
      const menu = $("chatAddConversationMenu");
      if (menu) _resetDropdownPosition(menu);
    };
    document.addEventListener("pointerdown", closeMenu);
    state.boundListeners.push({ el: document, event: "pointerdown", handler: closeMenu });

    // New thread
    addListener("chatNewThreadBtn", "click", () => ctx.controllers.thread.createNewThread());

    // Chat form submit
    addListener("chatPageForm", "submit", e => { e.preventDefault(); ctx.controllers.streaming.submitChat({ fromButton: true }); });

    // Focus textarea on wrap click
    const inputWrap = state.container.querySelector(".chat-input-wrap");
    const focusInput = e => {
      if (e.target instanceof Element && e.target.closest("button, input, select, textarea, a, .chat-line-reply-chip")) return;
      $("chatPageInput")?.focus();
    };
    if (inputWrap) {
      inputWrap.addEventListener("pointerdown", focusInput);
      state.boundListeners.push({ el: inputWrap, event: "pointerdown", handler: focusInput });
      inputWrap.addEventListener("click", focusInput);
      state.boundListeners.push({ el: inputWrap, event: "click", handler: focusInput });
    }

    // Textarea shortcuts
    addListener("chatPageInput", "keydown", e => {
      if (isImeEvent(e)) return;
      const input = $("chatPageInput");
      const chipVisible = !$("chatReplyChip")?.hidden;
      const removal = replyRemovalKey(e, input?.value || "", chipVisible);
      if (removal === "escape") {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation?.();
        clearChatReplyTarget();
        return;
      }
      if (removal === "backspace") {
        e.preventDefault();
        clearChatReplyTarget();
        return;
      }
      const key = e.key;
      if (key === "Enter" && e.altKey) {
        e.preventDefault();
        ctx.controllers.streaming.addToQueue();
        return;
      }
      if (key === "Enter" && (e.ctrlKey || e.metaKey)) {
        e.preventDefault();
        ctx.controllers.streaming.submitChat();
        return;
      }
      if (key === "Enter" && !e.shiftKey && localStorage.getItem("aw-enter-to-send") === "true") {
        e.preventDefault();
        ctx.controllers.streaming.submitChat();
        return;
      }
      if (key === "Tab" && !e.shiftKey) {
        const name = state.selectedAnima;
        const tid = state.selectedThreadId || "default";
        const active = Boolean(name) && Boolean(
          state.manager?.isStreamingFor?.(name, tid) || state.manager?.isStoppingFor?.(name, tid),
        );
        const hasText = Boolean(input?.value?.trim());
        const imgMgr = state.imageInputManager;
        const hasAttachments = Boolean(
          (imgMgr?.getImageCount?.() || 0)
          || (imgMgr?.getFileCount?.() || 0)
          || (imgMgr?.getPendingImages?.()?.length || 0)
          || (imgMgr?.getPendingFiles?.()?.length || 0),
        );
        if (active && (hasText || hasAttachments)) {
          e.preventDefault();
          ctx.controllers.streaming.addToQueue();
          return;
        }
      }
      if (key === "ArrowUp" && !e.shiftKey && !e.altKey && !e.ctrlKey && !e.metaKey) {
        if (input && input.value === "") {
          const opened = ctx.controllers.edit?.openLastOwnMessage?.();
          if (opened) {
            e.preventDefault();
            return;
          }
        }
      }
    });

    // Queue / pending (queue button removed — auto-queue via Enter during streaming)
    addListener("chatPagePendingCancel", "click", () => {
      if (state.selectedAnima) state.manager.clearQueue(state.selectedAnima, state.selectedThreadId);
      ctx.controllers.streaming.clearStoppedQueue?.();
      ctx.controllers.streaming.hidePendingIndicator();
      ctx.controllers.streaming.updateSendButton();
    });
    addListener("chatQueueLaterBtn", "click", () => {
      ctx.controllers.streaming.addToQueue();
    });
    addListener("chatPageStoppedSend", "click", () => {
      ctx.controllers.streaming.sendStoppedQueue();
    });

    const paneKeydown = e => {
      if (e.key !== "Escape" || isImeEvent(e)) return;
      if (e.__awEditCanceled) return;
      const edit = ctx.controllers.edit;
      if (edit?.isOpen?.()) {
        edit.cancelEdit?.();
        e.preventDefault();
        return;
      }
      const editingRow = document.querySelector(".chat-line.editing");
      if (editingRow) {
        if (edit?.cancelEdit) edit.cancelEdit();
        else editingRow.classList.remove("editing");
        e.preventDefault();
        return;
      }
      if (closeOpenMenu()) {
        e.preventDefault();
        return;
      }
      const chip = $("chatReplyChip");
      if (chip && !chip.hidden) {
        clearChatReplyTarget();
        e.preventDefault();
        return;
      }
      if (hasOpenOverlay()) return;
      if (!paneIsFocused()) return;
      const name = state.selectedAnima;
      const tid = state.selectedThreadId || "default";
      if (!name) return;
      if (!state.manager?.isStreamingFor?.(name, tid)) return;
      e.preventDefault();
      void ctx.controllers.streaming.stopStreaming({ restoreIfEmpty: true, focusInput: true });
    };
    document.addEventListener("keydown", paneKeydown);
    state.boundListeners.push({ el: document, event: "keydown", handler: paneKeydown });

    // Auto-resize + draft save
    addListener("chatPageInput", "input", () => {
      const el = $("chatPageInput");
      if (el) {
        el.style.height = "auto";
        el.style.height = Math.min(el.scrollHeight, chatInputMaxHeight()) + "px";
        saveDraft(state.selectedAnima, el.value || "", state.selectedThreadId);
      }
      ctx.controllers.streaming.updateSendButton();
    });

    // Attach / file input
    addListener("chatPageAttachBtn", "click", () => { $("chatPageFileInput")?.click(); });
    addListener("chatPageFileInput", "change", () => {
      const fi = $("chatPageFileInput");
      if (fi?.files.length > 0) { state.imageInputManager?.addFiles(fi.files); fi.value = ""; }
    });

    // Split / close pane
    addListener("chatSplitPaneBtn", "click", () => { state.paneHost?.splitPane(); });
    addListener("chatClosePaneBtn", "click", () => {
      if (state.paneId != null) state.paneHost?.removePane(state.paneId);
    });

    // Image input + voice init
    ctx.controllers.imageVoice.initImageInput();

    // Infinite scroll observer + scroll-to-bottom tracking
    ctx.controllers.renderer.setupChatObserver();
    ctx.controllers.renderer.initScrollTracking();

    // Demo suggest card click (event delegation on messages container)
    addListener("chatPageMessages", "click", e => {
      const card = e.target.closest(".demo-suggest-card");
      if (!card) return;
      const prompt = card.dataset.demoPrompt;
      if (!prompt) return;
      const input = $("chatPageInput");
      if (input) {
        input.value = prompt;
        input.dispatchEvent(new Event("input", { bubbles: true }));
      }
      ctx.controllers.streaming.submitChat();
    });

    // Demo prompt chips click (event delegation)
    addListener("chatPromptChips", "click", e => {
      const chip = e.target.closest(".chat-prompt-chip");
      if (!chip) return;
      const prompt = chip.dataset.demoPrompt;
      if (!prompt) return;
      const input = $("chatPageInput");
      if (input) {
        input.value = prompt;
        input.dispatchEvent(new Event("input", { bubbles: true }));
      }
      const chipsEl = $("chatPromptChips");
      if (chipsEl) chipsEl.style.display = "none";
    });

    // ── Mobile unified header ──
    _bindUnifiedHeader(addListener);
  }

  function _bindUnifiedHeader(addListener) {
    addListener("chatUnifiedHamburger", "click", () => {
      document.body.classList.toggle("mobile-nav-open");
    });

    addListener("chatUnifiedUserBtn", "click", e => {
      e.stopPropagation();
      const menu = $("chatUnifiedUserMenu");
      const btn = $("chatUnifiedUserBtn");
      if (!menu) return;
      const nextOpen = !menu.classList.contains("open");
      menu.classList.toggle("open", nextOpen);
      if (nextOpen && btn) _positionDropdown(menu, btn);
      else _resetDropdownPosition(menu);
    });
    const closeUserMenu = e => {
      const menu = $("chatUnifiedUserMenu");
      if (!menu || !menu.classList.contains("open")) return;
      const btn = $("chatUnifiedUserBtn");
      if (btn && btn.contains(e.target)) return;
      if (menu.contains(e.target)) return;
      menu.classList.remove("open");
      _resetDropdownPosition(menu);
    };
    document.addEventListener("pointerdown", closeUserMenu);
    state.boundListeners.push({ el: document, event: "pointerdown", handler: closeUserMenu });

    addListener("chatUnifiedUserLogout", "click", () => {
      const mainLogout = document.getElementById("logoutBtn");
      if (mainLogout) mainLogout.click();
    });

    addListener("chatUnifiedInfoBtn", "click", (event) => ctx.controllers.memoryPopover.open(event.currentTarget));

    _populateUnifiedUser();

    addListener("chatThreadDropdownBtn", "click", e => {
      e.stopPropagation();
      const dd = $("chatThreadDropdown");
      if (dd) dd.classList.toggle("open");
      if (dd?.classList.contains("open")) {
        ctx.controllers.thread.renderThreadDropdownMenu?.();
        const menu = $("chatThreadDropdownMenu");
        const btn = $("chatThreadDropdownBtn");
        if (menu && btn) _positionDropdown(menu, btn);
      }
    });
    const closeThreadDropdown = e => {
      const dd = $("chatThreadDropdown");
      if (!dd || !dd.classList.contains("open")) return;
      if (dd.contains(e.target)) return;
      dd.classList.remove("open");
      const menu = $("chatThreadDropdownMenu");
      if (menu) _resetDropdownPosition(menu);
    };
    document.addEventListener("pointerdown", closeThreadDropdown);
    state.boundListeners.push({ el: document, event: "pointerdown", handler: closeThreadDropdown });
  }

  function _populateUnifiedUser() {
    const nameEl = $("chatUnifiedUserName");
    const statusEl = $("chatUnifiedUserStatus");
    const initialEl = $("chatUnifiedUserInitial");
    const userName = document.getElementById("currentUserLabel")?.textContent || "?";
    const statusText = document.getElementById("systemStatusText")?.textContent || "";
    if (nameEl) nameEl.textContent = userName;
    if (statusEl) statusEl.textContent = statusText;
    if (initialEl) initialEl.textContent = (userName.charAt(0) || "?").toUpperCase();
  }

  function updateDemoChips() {
    const chipsEl = $("chatPromptChips");
    if (!chipsEl) return;

    if (!state.demoMode || !state.selectedAnima) {
      chipsEl.style.display = "none";
      return;
    }

    const name = state.selectedAnima.toLowerCase();
    const prompts = [];
    for (let i = 1; i <= 4; i++) {
      const key = `demo.prompts.${name}.${i}`;
      const val = t(key);
      if (val && val !== key) prompts.push(val);
    }

    if (prompts.length === 0) {
      chipsEl.style.display = "none";
      return;
    }

    chipsEl.innerHTML = prompts.map(p =>
      `<button type="button" class="chat-prompt-chip" data-demo-prompt="${p.replace(/"/g, '&quot;')}">${p.length > 40 ? p.slice(0, 37) + "..." : p}</button>`
    ).join("");
    chipsEl.style.display = "flex";
  }

  return { bindPaneEvents, updateDemoChips, showReplyTarget, clearReplyTarget: clearChatReplyTarget, showReplyError };
}
