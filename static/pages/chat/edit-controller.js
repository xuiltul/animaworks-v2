// Inline editing (and rewind) for the user's own chat messages.

const QUOTE_RE = /^> ([^\n]*)\n\n([\s\S]*)$/;

function normalizeText(value) {
  return String(value ?? "").replace(/\r\n/g, "\n").trim();
}

function escapeHtml(value) {
  return String(value ?? "").replace(/[&<>"']/g, (char) => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
  }[char]));
}

function isImeEvent(e) {
  return Boolean(e?.isComposing || e?.keyCode === 229);
}

function dataOf(el, name) {
  if (!el) return "";
  const ds = el.dataset;
  if (ds && name in ds) return ds[name] ?? "";
  const attr = `data-${name.replace(/[A-Z]/g, (ch) => `-${ch.toLowerCase()}`)}`;
  return el.getAttribute?.(attr) ?? "";
}

function parseMessageText(raw) {
  const match = QUOTE_RE.exec(String(raw ?? ""));
  if (match) return { quote: match[1], body: match[2], quoteLine: `> ${match[1]}` };
  return { quote: "", body: String(raw ?? ""), quoteLine: "" };
}

export function createEditController(ctx) {
  const state = ctx.state;
  const listeners = [];
  let editing = null;
  let press = null;
  let lastLongPress = null;
  let boundRoot = null;

  function $t(key, vars) {
    if (ctx.deps?.t) return ctx.deps.t(key, vars);
    if (typeof globalThis.__t === "function") return globalThis.__t(key, vars);
    return key;
  }

  function addListener(el, event, handler) {
    if (!el?.addEventListener) return null;
    el.addEventListener(event, handler);
    const entry = { el, event, handler };
    listeners.push(entry);
    return entry;
  }

  function removeListenerEntry(entry) {
    entry?.el?.removeEventListener?.(entry.event, entry.handler);
    const idx = listeners.indexOf(entry);
    if (idx >= 0) listeners.splice(idx, 1);
  }

  function container() {
    return state.container;
  }

  function rows() {
    const root = container();
    if (!root) return [];
    if (typeof root.querySelectorAll === "function") {
      const found = [...root.querySelectorAll(".chat-line")];
      if (found.length) return found;
      return [...root.querySelectorAll("[data-message-row]")];
    }
    return [];
  }

  function editableBubble(row) {
    if (!row) return null;
    return row.querySelector?.('.chat-line-bubble[data-editable="1"]')
      || row.querySelector?.(".chat-line-bubble")
      || null;
  }

  function isEditableBubble(bubble) {
    return Boolean(bubble && dataOf(bubble, "editable") === "1");
  }

  function currentUserNameSet() {
    const names = new Set(["human", "user"]);
    let current = "";
    if (typeof document !== "undefined" && typeof document.getElementById === "function") {
      const label = document.getElementById("currentUserLabel")?.textContent;
      if (label) current = label.trim();
    }
    try {
      const stored = typeof localStorage !== "undefined" ? localStorage.getItem("animaworks_user") : "";
      if (stored && !current) current = stored;
    } catch {
      // Storage may be unavailable in tests.
    }
    if (current) {
      names.add(current);
      const user = (state.users || []).find((item) => item?.username === current);
      if (user?.display_name) names.add(user.display_name);
    }
    return names;
  }

  function isOwnChatMessage(msg, names) {
    if (!msg) return false;
    if (msg.role !== "human" && msg.role !== "user") return false;
    if (msg.type === "human_notify" || msg.type === "human_reply") return false;
    if (msg.via && msg.via !== "web" && msg.via !== "chat") return false;
    if (msg.source_key && msg.source_key !== "chat") return false;
    const from = String(msg.from_person || msg.speaker || "").trim();
    if (from && !names.has(from) && from.toLowerCase() !== "human") return false;
    return true;
  }

  function historyMessages(hs) {
    const out = [];
    if (!hs) return out;
    if (Array.isArray(hs.feedItems)) {
      for (const item of hs.feedItems) {
        if (item?.kind === "message" && item.message) out.push(item.message);
      }
    }
    if (Array.isArray(hs.sessions)) {
      for (const session of hs.sessions) {
        for (const msg of session?.messages || []) out.push(msg);
      }
    }
    return out;
  }

  function findLiveMessage(name, tid, rawFull, body, targetTs, bubble) {
    const mgr = state.manager;
    const messages = mgr?.getMessages?.(name, tid) || [];
    for (let i = messages.length - 1; i >= 0; i -= 1) {
      const msg = messages[i];
      if (!msg || msg.role !== "user") continue;
      const ts = msg.ts || msg.timestamp || "";
      if (targetTs && ts && String(ts) === String(targetTs)) return msg;
      const text = msg.text || msg.content || "";
      if (rawFull && text === rawFull) return msg;
      if (!rawFull && body && text === body) return msg;
    }
    if (dataOf(bubble, "live") === "1" && !rawFull && !body) {
      for (let i = messages.length - 1; i >= 0; i -= 1) {
        const msg = messages[i];
        if (msg?.role === "user" && ((msg.images?.length || 0) || (msg.files?.length || 0))) return msg;
      }
    }
    return null;
  }

  function findHistoryMatch(hs, editingState, names) {
    const targetRaw = editingState.originalRawFull;
    const targetBody = editingState.originalBody;
    const targetTs = editingState.targetTs;
    const candidates = [];
    for (const msg of historyMessages(hs)) {
      if (!isOwnChatMessage(msg, names)) continue;
      const content = msg.content ?? msg.text ?? "";
      const ts = msg.ts || msg.timestamp || "";
      let score = 0;
      if (targetTs && ts && String(ts) === String(targetTs)) score = 6;
      else if (targetRaw && normalizeText(content) === normalizeText(targetRaw)) score = 4;
      else if (targetBody && normalizeText(content) === normalizeText(targetBody)) score = 3;
      else if (targetBody) {
        const parsed = parseMessageText(content);
        if (parsed.body === targetBody && (!editingState.originalQuote || parsed.quote === editingState.originalQuote)) score = 2;
      } else if (!targetRaw && !targetBody) {
        const hasAtt = (msg.images?.length || 0) + (msg.files?.length || 0) > 0;
        if (hasAtt) score = 1;
      }
      if (score > 0) candidates.push({ msg, ts, score });
    }
    if (!candidates.length) return null;
    candidates.sort((a, b) => {
      if (b.score !== a.score) return b.score - a.score;
      const aTime = Date.parse(a.ts || "") || 0;
      const bTime = Date.parse(b.ts || "") || 0;
      if (aTime !== bTime) return bTime - aTime;
      return 0;
    });
    const best = candidates[0];
    return { msg: best.msg, ts: best.ts };
  }

  function clearEditorError(editState) {
    if (!editState) return;
    editState.error = "";
    if (editState.errorEl) {
      editState.errorEl.textContent = "";
      editState.errorEl.hidden = true;
      if (editState.errorEl.style) editState.errorEl.style.display = "none";
    }
  }

  function showEditorError(editState, code) {
    if (!editState) return;
    editState.error = code;
    const el = editState.errorEl;
    if (!el) return;
    const key = `chat.edit.error_${code}`;
    const text = $t(key);
    el.textContent = text === key ? $t("chat.edit.error_network") : text;
    el.hidden = false;
    if (el.style) el.style.display = "";
  }

  function editorValue(editState) {
    if (!editState) return "";
    if (editState.textarea && editState.textarea.value !== undefined) return String(editState.textarea.value);
    return String(editState.value ?? "");
  }

  function updateConfirmButton(editState = editing) {
    if (!editState) return;
    const value = editorValue(editState);
    if (editState.confirmBtn) {
      editState.confirmBtn.disabled = !value.trim() || editState.submitting;
    }
  }

  function saveSelection(editState) {
    const ta = editState?.textarea;
    if (!ta) return;
    if (typeof ta.selectionStart === "number") editState.selectionStart = ta.selectionStart;
    if (typeof ta.selectionEnd === "number") editState.selectionEnd = ta.selectionEnd;
  }

  function focusEditor(editState) {
    const ta = editState?.textarea;
    if (!ta) return;
    ta.focus?.();
    const len = editorValue(editState).length;
    if (typeof ta.setSelectionRange === "function") {
      const start = Math.max(0, Math.min(editState.selectionStart ?? len, len));
      const end = Math.max(0, Math.min(editState.selectionEnd ?? len, len));
      ta.setSelectionRange(start, end);
    }
  }

  function buildEditorMarkup(editState) {
    const quoteHtml = editState.originalQuote
      ? `<div class="chat-line-editor-quote">${escapeHtml(editState.originalQuoteLine)}</div>`
      : "";
    const attachmentHtml = editState.hasAttachments
      ? `<div class="chat-line-editor-attachment">${escapeHtml($t("chat.edit.attachment_notice"))}</div>`
      : "";
    return `<div class="chat-line-editor" data-chat-edit-editor="1">`
      + quoteHtml
      + `<textarea class="chat-line-editor-input" data-chat-edit-input="1" rows="2" aria-label="${escapeHtml($t("chat.line.edit"))}">${escapeHtml(editorValue(editState))}</textarea>`
      + `<div class="chat-line-editor-notice">${escapeHtml($t("chat.edit.rewind_notice"))}</div>`
      + attachmentHtml
      + `<div class="chat-line-editor-error" data-chat-edit-error="1" hidden></div>`
      + `<div class="chat-line-editor-actions">`
      + `<button type="button" class="chat-line-editor-confirm" data-chat-edit-action="confirm">${escapeHtml($t("chat.edit.rewind"))}</button>`
      + `<button type="button" class="chat-line-editor-cancel" data-chat-edit-action="cancel">${escapeHtml($t("chat.edit.cancel"))}</button>`
      + `</div></div>`;
  }

  function appendHtml(parent, html) {
    if (typeof parent.insertAdjacentHTML === "function") {
      parent.insertAdjacentHTML("beforeend", html);
      return parent.querySelector?.("[data-chat-edit-editor]") || parent.querySelector?.(".chat-line-editor") || null;
    }
    const doc = parent.ownerDocument || (typeof document !== "undefined" ? document : null);
    if (doc?.createElement) {
      const wrap = doc.createElement("div");
      wrap.innerHTML = html;
      const node = wrap.firstElementChild || wrap.firstChild;
      if (node && parent.appendChild) parent.appendChild(node);
      return node || null;
    }
    if (parent.innerHTML !== undefined) {
      parent.innerHTML = `${parent.innerHTML || ""}${html}`;
      return parent.querySelector?.("[data-chat-edit-editor]") || parent.querySelector?.(".chat-line-editor") || null;
    }
    return null;
  }

  function bindEditorDom(editState) {
    const editorEl = editState.editorEl;
    if (!editorEl) return;
    const ta = editorEl.querySelector?.("[data-chat-edit-input]") || editorEl.querySelector?.("textarea") || null;
    const confirmBtn = editorEl.querySelector?.(".chat-line-editor-confirm")
      || editorEl.querySelector?.('[data-chat-edit-action="confirm"]') || null;
    const cancelBtn = editorEl.querySelector?.(".chat-line-editor-cancel")
      || editorEl.querySelector?.('[data-chat-edit-action="cancel"]') || null;
    const errorEl = editorEl.querySelector?.(".chat-line-editor-error")
      || editorEl.querySelector?.("[data-chat-edit-error]") || null;

    editState.textarea = ta;
    editState.confirmBtn = confirmBtn;
    editState.cancelBtn = cancelBtn;
    editState.errorEl = errorEl;
    editState._boundEditorEl = editorEl;

    if (ta) {
      if (ta.value !== editorValue(editState)) ta.value = editorValue(editState);
      editState._editorListeners = editState._editorListeners || [];
      const add = (el, event, handler) => {
        el.addEventListener(event, handler);
        editState._editorListeners.push({ el, event, handler });
      };
      add(ta, "input", () => {
        if (editing !== editState) return;
        editState.value = ta.value ?? "";
        if (editState.error) clearEditorError(editState);
        saveSelection(editState);
        updateConfirmButton(editState);
      });
      add(ta, "keydown", (e) => {
        if (editing !== editState || isImeEvent(e)) return;
        if (e.key === "Escape") {
          e.preventDefault?.();
          e.stopPropagation?.();
          cancelEdit();
          return;
        }
        if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
          e.preventDefault?.();
          e.stopPropagation?.();
          void confirmEdit();
        }
      });
      add(ta, "keyup", () => saveSelection(editState));
      add(ta, "click", () => saveSelection(editState));
      add(ta, "focus", () => { if (editing === editState) editState.focused = true; });
      // Redrawing the talk removes and re-attaches the editor, which also blurs it; only a real blur counts.
      add(ta, "blur", () => {
        queueMicrotask(() => {
          const doc = ta.ownerDocument || (typeof document !== "undefined" ? document : null);
          if (editing === editState && ta.isConnected !== false && doc?.activeElement !== ta) editState.focused = false;
        });
      });
    }
    if (confirmBtn) {
      confirmBtn.addEventListener("click", () => {
        if (editing !== editState) return;
        void confirmEdit();
      });
    }
    if (cancelBtn) {
      cancelBtn.addEventListener("click", () => {
        if (editing !== editState) return;
        cancelEdit();
      });
    }
    if (errorEl) {
      errorEl.hidden = !editState.error;
      errorEl.textContent = editState.error ? $t(`chat.edit.error_${editState.error}`) : "";
      if (errorEl.style) errorEl.style.display = editState.error ? "" : "none";
    }
    updateConfirmButton(editState);
  }

  function clearEditorListeners(editState) {
    for (const entry of editState?._editorListeners || []) {
      entry.el?.removeEventListener?.(entry.event, entry.handler);
    }
    if (editState) editState._editorListeners = [];
  }

  function closeEditing() {
    if (!editing) return;
    const current = editing;
    editing = null;
    current.row?.classList?.remove("editing");
    current.bubble?.classList?.remove("editing");
    clearEditorListeners(current);
    const editorEl = current.editorEl;
    if (editorEl) {
      if (editorEl.parentNode?.removeChild) editorEl.parentNode.removeChild(editorEl);
      else if (typeof editorEl.remove === "function") editorEl.remove();
    }
  }

  function ownsEditor(editState, target) {
    const root = editState?.editorEl;
    if (!root || !target) return false;
    if (root === target) return true;
    return Boolean(root.contains?.(target));
  }

  function createEditorState(row, bubble, rawFull) {
    const parts = parseMessageText(rawFull);
    const targetTs = dataOf(bubble, "messageTs");
    const isLive = dataOf(bubble, "live") === "1";
    const hasAttachments = dataOf(bubble, "hasAttachments") === "1";
    const bios = rawFull.replace(/\r\n/g, "\n");
    const bodyValue = parts.body;
    const targetRowList = rows();
    const rowIndex = targetRowList.indexOf(row);
    const editState = {
      row,
      bubble,
      rawFull: bios,
      originalRawFull: bios,
      originalQuote: parts.quote,
      originalQuoteLine: parts.quoteLine,
      originalBody: bodyValue,
      quoteLine: parts.quoteLine,
      value: bodyValue,
      targetTs,
      isLive,
      hasAttachments,
      targetRowIndex: rowIndex >= 0 ? rowIndex : 0,
      editorEl: null,
      textarea: null,
      confirmBtn: null,
      cancelBtn: null,
      errorEl: null,
      focused: true,
      selectionStart: bodyValue.length,
      selectionEnd: bodyValue.length,
      submitting: false,
      error: "",
      _editorListeners: [],
      liveMsg: findLiveMessage(
        state.selectedAnima,
        state.selectedThreadId || "default",
        bios,
        bodyValue,
        targetTs,
        bubble,
      ),
    };
    return editState;
  }

  function attachEditor(editState, bubble) {
    editState.row?.classList?.add("editing");
    bubble?.classList?.add("editing");
    editState.bubble = bubble;
    let editorEl = editState.editorEl;
    if (!editorEl) {
      const html = buildEditorMarkup(editState);
      editorEl = appendHtml(bubble, html);
      editState.editorEl = editorEl;
    }
    if (!editorEl) return;
    if (editorEl.parentNode !== bubble && bubble.appendChild) {
      bubble.appendChild(editorEl);
    } else if (!editorEl.parentNode && bubble.appendChild) {
      bubble.appendChild(editorEl);
    }
    if (!editState.textarea || editState._boundEditorEl !== editorEl) {
      bindEditorDom(editState);
    } else if (editState.textarea && editState.textarea.value !== editorValue(editState)) {
      editState.textarea.value = editorValue(editState);
    }
    updateConfirmButton(editState);
  }

  function openForRow(row) {
    ensureRootBound();
    if (!row) return false;
    const bubble = editableBubble(row);
    if (!isEditableBubble(bubble)) return false;
    const rawFull = dataOf(bubble, "rawText");
    const already = editing && editing.row === row;
    if (already) {
      focusEditor(editing);
      return true;
    }
    if (editing) closeEditing();
    const editState = createEditorState(row, bubble, rawFull);
    editing = editState;
    attachEditor(editState, bubble);
    if (editState.editorEl) {
      focusEditor(editState);
      editState.editorEl.scrollIntoView?.({ block: "nearest" });
    }
    return true;
  }

  function openLastOwnMessage() {
    ensureRootBound();
    const allRows = rows();
    for (let i = allRows.length - 1; i >= 0; i -= 1) {
      const row = allRows[i];
      const bubble = editableBubble(row);
      if (!isEditableBubble(bubble)) continue;
      if (openForRow(row)) return true;
    }
    return false;
  }

  function isSelectionActive() {
    if (typeof window === "undefined" || typeof window.getSelection !== "function") return false;
    const sel = window.getSelection();
    if (!sel) return false;
    if (typeof sel.toString === "function" && sel.toString().trim()) return true;
    return sel.isCollapsed === false && typeof sel.toString !== "function";
  }

  function shouldIgnoreLongPress(target, row) {
    if (!lastLongPress) return false;
    const sameRow = lastLongPress.row === row;
    const recent = Date.now() - lastLongPress.at < 700;
    lastLongPress = null;
    return sameRow && recent;
  }

  function onPointerDown(e) {
    if (e?.button !== undefined && e.button !== 0) return;
    lastLongPress = null;
    const target = e?.target;
    const row = target?.closest?.(".chat-line");
    if (!row) return;
    const bubble = editableBubble(row);
    if (!isEditableBubble(bubble) || bubble.classList?.contains("editing")) return;
    if (press?.timer) clearTimeout(press.timer);
    const p = { startedAt: Date.now(), target, row, long: false, timer: null };
    p.timer = setTimeout(() => {
      if (press === p) p.long = true;
    }, 400);
    press = p;
  }

  function finishPress(cancelled) {
    if (!press) return;
    const p = press;
    press = null;
    if (p.timer) clearTimeout(p.timer);
    const elapsed = Date.now() - p.startedAt;
    if (cancelled || p.long || elapsed >= 400) {
      lastLongPress = { row: p.row, at: Date.now() };
    }
  }

  function onPointerUp() {
    finishPress(false);
  }

  function onPointerCancel() {
    finishPress(true);
  }

  function onClick(e) {
    const target = e?.target;
    if (!target || typeof target.closest !== "function") return;
    const row = target.closest(".chat-line");
    if (!row) return;
    if (press) {
      const held = press.long || Date.now() - press.startedAt >= 400;
      const pressRow = press.row;
      if (press.timer) clearTimeout(press.timer);
      press = null;
      if (held && pressRow === row) {
        lastLongPress = null;
        return;
      }
    }
    if (shouldIgnoreLongPress(target, row)) return;
    const bubble = editableBubble(row);
    if (!isEditableBubble(bubble)) return;
    if (editing && (editing.row === row || editing.bubble === bubble)) return;
    if (isSelectionActive()) return;

    const actionBtn = target.closest(".chat-line-action");
    if (actionBtn) {
      if (dataOf(actionBtn, "action") !== "edit") return;
      openForRow(row);
      return;
    }
    if (bubble.contains && !bubble.contains(target) && bubble !== target) return;
    if (target.closest("a, img, video, audio, .chat-line-image, .chat-line-images, .chat-line-file, .chat-line-files, .chat-file, .chat-file-card, .chat-files, .chat-image, .chat-images, .chat-image-grid, button, input, textarea, select")) return;
    openForRow(row);
  }

  function onDocumentKeydown(e) {
    if (!editing || e?.key !== "Escape" || isImeEvent(e)) return;
    e.__awEditCanceled = true;
    e.preventDefault?.();
    e.stopImmediatePropagation?.();
    e.stopPropagation?.();
    cancelEdit();
  }

  function cancelEdit() {
    if (!editing) return false;
    if (editing.submitting) return true;
    closeEditing();
    return true;
  }

  function errorCode(error) {
    const raw = String(error?.code || error?.payload?.code || "").toLowerCase();
    if (raw === "busy" || raw === "not_found" || raw === "too_old") return raw;
    if (error?.status === 404) return "not_found";
    if (error?.status === 409) return "busy";
    return "network";
  }

  async function confirmEdit() {
    const editState = editing;
    if (!editState || editState.submitting) return false;
    const value = editorValue(editState);
    if (!value.trim()) {
      updateConfirmButton(editState);
      editState.textarea?.focus?.();
      return false;
    }
    const name = state.selectedAnima;
    const tid = state.selectedThreadId || "default";
    if (!name) return false;
    editState.submitting = true;
    editState.value = value;
    updateConfirmButton(editState);
    if (editState.cancelBtn) editState.cancelBtn.disabled = true;

    const fail = (code) => {
      if (editing !== editState) return false;
      editState.submitting = false;
      if (editState.cancelBtn) editState.cancelBtn.disabled = false;
      afterRender();
      showEditorError(editState, code);
      updateConfirmButton(editState);
      if (editState.focused) focusEditor(editState);
      return false;
    };

    try {
      const mgr = state.manager;
      const streaming = ctx.controllers.streaming;
      const active = Boolean(
        mgr?.isStreamingFor?.(name, tid) || mgr?.isStoppingFor?.(name, tid),
      );
      if (active) {
        if (typeof streaming?.stopStreaming === "function") {
          await streaming.stopStreaming({ focusInput: false, restoreIfEmpty: false });
        } else if (typeof mgr?.stop === "function") {
          await mgr.stop(name, tid);
        }
      }
      if (editing !== editState) return false;

      let targetTs = editState.targetTs || "";
      let liveMsg = editState.liveMsg || null;
      const needsReload = editState.isLive || !targetTs;
      if (needsReload && mgr) {
        let hs = null;
        try {
          if (typeof mgr.loadHistory === "function") {
            let reloadFailed = false;
            const fetchHistory = state.fetchChatFeedHistory || ctx.deps?.fetchChatFeedHistory;
            const trackedFetcher = fetchHistory
              ? async (...args) => {
                try { return await fetchHistory(...args); }
                catch (fetchError) { reloadFailed = true; throw fetchError; }
              }
              : null;
            hs = await mgr.loadHistory(name, tid, 50, trackedFetcher);
            if (reloadFailed) return fail("network");
            if (!hs) hs = mgr.getHistoryState?.(name, tid);
          } else {
            hs = mgr.getHistoryState?.(name, tid);
          }
        } catch (err) {
          return fail(errorCode(err));
        }
        if (editing !== editState) return false;
        if (hs?.loadFailed) return fail("network");
        const names = currentUserNameSet();
        const match = findHistoryMatch(hs || mgr?.getHistoryState?.(name, tid), editState, names);
        if (match?.ts) {
          targetTs = match.ts;
          editState.targetTs = targetTs;
          editState.isLive = false;
        } else if (liveMsg?.ts) {
          targetTs = liveMsg.ts || targetTs;
        } else if (!targetTs) {
          return fail("not_found");
        }
      }
      if (!targetTs) return fail("not_found");

      const finalText = editState.quoteLine
        ? `${editState.quoteLine}\n\n${value}`
        : value;
      const rewindFn = typeof state.rewind === "function"
        ? state.rewind
        : (typeof mgr?.rewind === "function" ? mgr.rewind.bind(mgr) : null);
      if (!rewindFn) return fail("network");
      let result;
      try {
        // The server finds the turn by the text it already has, not by the new one.
        result = await rewindFn(name, tid, targetTs, editState.originalRawFull || editState.rawFull || "");
        if (result && result.status && result.status !== "ok") {
          const err = new Error(String(result.status));
          err.code = result.code || result.status;
          throw err;
        }
        if (result && !result.status && result.code && result.code !== "ok") {
          const err = new Error(String(result.code));
          err.code = result.code;
          err.status = result.httpStatus || result.statusCode;
          throw err;
        }
      } catch (err) {
        return fail(errorCode(err));
      }
      if (editing !== editState) return false;

      const liveTarget = liveMsg;
      closeEditing();
      if (typeof mgr?.removeFromConversation === "function") {
        mgr.removeFromConversation(name, tid, targetTs, liveTarget);
      }
      ctx.controllers.renderer?.renderChat?.(false);
      const sendPromise = ctx.controllers.streaming?.sendChat?.(finalText, {
        targetAnima: name,
        targetThread: tid,
        images: [],
        displayImages: [],
        files: [],
        displayFiles: [],
      });
      if (sendPromise?.catch) sendPromise.catch(() => {});
      return true;
    } catch (err) {
      return fail(errorCode(err));
    }
  }

  function findReplacementRow(editState) {
    const root = container();
    const allRows = rows();
    const candidates = [];
    allRows.forEach((row, idx) => {
      const bubble = editableBubble(row);
      if (!isEditableBubble(bubble)) return;
      const raw = dataOf(bubble, "rawText");
      const ts = dataOf(bubble, "messageTs");
      const matchesRaw = editState.originalRawFull
        ? raw === editState.originalRawFull || normalizeText(raw) === normalizeText(editState.originalRawFull)
        : false;
      const matchesBody = editState.originalBody
        ? normalizeText(raw) === normalizeText(editState.originalBody)
        : false;
      const matchesTs = Boolean(editState.targetTs && ts && String(ts) === String(editState.targetTs));
      const matchesAttachment = !editState.originalRawFull && !editState.originalBody
        && dataOf(bubble, "hasAttachments") === "1";
      if (matchesRaw || matchesBody || matchesTs || matchesAttachment) {
        candidates.push({ row, bubble, idx });
      }
    });
    if (!candidates.length) {
      if (typeof root?.querySelector === "function") {
        const fallback = root.querySelector(".chat-line[data-editing]") || null;
        if (fallback) {
          const bubble = editableBubble(fallback);
          if (isEditableBubble(bubble)) return { row: fallback, bubble, idx: allRows.indexOf(fallback) };
        }
      }
      return null;
    }
    candidates.sort((a, b) => {
      const da = Math.abs(a.idx - editState.targetRowIndex);
      const db = Math.abs(b.idx - editState.targetRowIndex);
      return da - db;
    });
    return candidates[0];
  }

  function afterRender() {
    ensureRootBound();
    if (!editing) return;
    const current = editing;

    if (current.textarea) {
      if (!current._editorListeners || current._editorListeners.length === 0) bindEditorDom(current);
    }

    const oldRowAttached = current.row && (
      typeof current.row.isConnected === "boolean"
        ? current.row.isConnected
        : Boolean(current.row.parentNode)
    );
    let row = oldRowAttached ? current.row : null;
    let bubble = row ? editableBubble(row) : null;
    if (!row || !isEditableBubble(bubble)) {
      const matched = findReplacementRow(current);
      if (!matched) return;
      row = matched.row;
      bubble = matched.bubble;
      current.targetRowIndex = matched.idx >= 0 ? matched.idx : current.targetRowIndex;
    }

    current.row = row;
    attachEditor(current, bubble);
    const rawNow = dataOf(bubble, "rawText");
    const tsNow = dataOf(bubble, "messageTs");
    const liveNow = dataOf(bubble, "live") === "1";
    if (!current.isLive && liveNow) current.isLive = true;
    if (tsNow && (!current.isLive || tsNow !== current.targetTs)) {
      if (!liveNow) {
        current.targetTs = tsNow;
        current.isLive = false;
      }
    }
    if (rawNow && !current.originalRawFull) current.originalRawFull = rawNow;
    updateConfirmButton(current);
    if (current.focused) focusEditor(current);
  }

  function destroy() {
    if (press?.timer) clearTimeout(press.timer);
    press = null;
    lastLongPress = null;
    closeEditing();
    for (const entry of [...listeners]) removeListenerEntry(entry);
  }

  function ensureRootBound() {
    const root = container();
    if (!root || root === boundRoot) return root;
    boundRoot = root;
    addListener(root, "click", onClick);
    addListener(root, "pointerdown", onPointerDown);
    addListener(root, "pointerup", onPointerUp);
    addListener(root, "pointercancel", onPointerCancel);
    return root;
  }
  ensureRootBound();
  if (typeof document !== "undefined") addListener(document, "keydown", onDocumentKeydown);

  return {
    openLastOwnMessage,
    openForRow,
    confirmEdit,
    cancelEdit,
    isOpen: () => Boolean(editing),
    afterRender,
    destroy,
    getEditing: () => editing,
  };
}
