// ── Thread CRUD / Tab Controller ──────────────
import {
  isTabOpen, refreshAnimaUnread, clearUnreadForActiveThread,
  setThreadUnread, threadTimeValue, scheduleSaveChatUiState,
  saveDraft, loadDraft, chatInputMaxHeight,
  CONSTANTS, syncModelSelect,
} from "./ctx.js";
import {
  renderThreadTabsHtml,
  createThread as sharedCreateThread,
  closeThread as sharedCloseThread,
  restoreThread as sharedRestoreThread,
  applyThreadTitles,
} from "../../shared/chat/thread-logic.js";
import { hasHistoryContent } from "../../shared/chat/history-loader.js";

const TITLES_REFRESH_MS = 60_000;
const TITLE_EVENT = "aw:thread-title";

export function createThreadController(ctx) {
  const $ = ctx.$;
  const { state, deps } = ctx;
  const { escapeHtml, t, api, smartTimestamp } = deps;

  /** anima -> when its titles were last read */
  const _titlesReadAt = new Map();
  /** "anima|thread" of the threads the server holds a title for, or is asked to name */
  const _titled = new Set();
  let _documentBound = false;

  const _titlesPath = (name, threadId) => `/api/animas/${encodeURIComponent(name)}/thread-titles`
    + (threadId ? `/${encodeURIComponent(threadId)}` : "");

  function _bindDocument() {
    if (_documentBound) return;
    _documentBound = true;
    const handlers = {
      // Close the archive menu on an outside click
      click(e) {
        const wrap = $("chatThreadTabs")?.querySelector(".thread-archive-wrap.open");
        if (wrap && !wrap.contains(e.target)) wrap.classList.remove("open");
      },
      // Another pane named a thread this one may also list
      [TITLE_EVENT](e) {
        const { anima, threadId, title } = e.detail;
        _applyTitles(anima, { [threadId]: { title } });
      },
    };
    for (const [event, handler] of Object.entries(handlers)) {
      document.addEventListener(event, handler);
      state.boundListeners.push({ el: document, event, handler });
    }
  }

  function _applyTitles(name, titles) {
    for (const [id, entry] of Object.entries(titles)) if (entry.title) _titled.add(`${name}|${id}`);
    const { list, changed } = applyThreadTitles(state.threads[name] || [], titles, smartTimestamp);
    if (!changed) return;
    state.threads[name] = list;
    if (name === state.selectedAnima) renderThreadTabs();
    scheduleSaveChatUiState(ctx);
  }

  function _announceTitle(anima, threadId, title) {
    document.dispatchEvent(new CustomEvent(TITLE_EVENT, { detail: { anima, threadId, title } }));
  }

  /** Read the stored titles. Without them (an older server) the labels stay as they are. */
  async function refreshTitles(name) {
    if (Date.now() - (_titlesReadAt.get(name) || 0) < TITLES_REFRESH_MS) return;
    _titlesReadAt.set(name, Date.now());
    try {
      const data = await api(_titlesPath(name), { logErrors: false });
      _applyTitles(name, data?.threads || {});
    } catch { /* tried again on a later refresh */ }
  }

  /** Have the server name a thread once it holds an exchange. */
  async function nameThread(name, threadId) {
    const key = `${name}|${threadId}`;
    if (threadId === "default" || _titled.has(key)) return;
    _titled.add(key);
    try {
      const { title } = await api(`${_titlesPath(name, threadId)}/generate`, { method: "POST", logErrors: false });
      _announceTitle(name, threadId, title);
    } catch {
      _titled.delete(key); // the next reply tries again
    }
  }

  async function _renameThread(name, threadId, title) {
    const before = (state.threads[name] || []).find(th => th.id === threadId)?.label;
    if (!title || title === before) return;
    _announceTitle(name, threadId, title);
    try {
      await api(_titlesPath(name, threadId), {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ title }),
      });
    } catch (err) {
      // An older server cannot store it; the name then lives in the saved UI state only.
      if (err.status === 404) return;
      _announceTitle(name, threadId, before);
      window.alert(t("thread.rename_failed"));
    }
  }

  /** Swap a thread's label for a text box. `done` redraws the list it sits in. */
  function _editLabel(labelEl, threadId, done) {
    const name = state.selectedAnima;
    const input = document.createElement("input");
    input.type = "text";
    input.className = "thread-rename-input";
    input.maxLength = 60;
    input.value = (state.threads[name] || []).find(th => th.id === threadId)?.label || "";
    input.setAttribute("aria-label", t("thread.rename"));
    labelEl.replaceWith(input);
    let closed = false;
    const finish = (save) => {
      if (closed) return;
      closed = true;
      const title = input.value.replace(/\s+/g, " ").trim();
      input.remove();
      if (save) void _renameThread(name, threadId, title);
      done();
    };
    input.addEventListener("click", e => e.stopPropagation());
    input.addEventListener("keydown", e => {
      e.stopPropagation();
      if (e.isComposing) return;
      if (e.key === "Enter") finish(true);
      else if (e.key === "Escape") finish(false);
    });
    input.addEventListener("blur", () => finish(true));
    input.focus();
    input.select();
  }

  function renderThreadTabs() {
    const container = $("chatThreadTabs");
    if (!container || !state.selectedAnima) return;

    _bindDocument();
    _updateThreadDropdownLabel();
    // A redraw would throw away a name being typed or close the list being read;
    // the edit redraws when it ends.
    if (container.querySelector(".thread-rename-input")) return;
    const archiveOpen = Boolean(container.querySelector(".thread-archive-wrap.open"));
    const archiveScroll = $("chatArchiveMenu")?.scrollTop || 0;

    const list = state.threads[state.selectedAnima] || [{ id: "default", label: t("thread.default_label"), unread: false }];
    const streamCtx = state.manager.getStreamingContext(state.selectedAnima);
    container.innerHTML = renderThreadTabsHtml(list, state.selectedThreadId, {
      escapeHtml,
      maxVisible: CONSTANTS.THREAD_VISIBLE_NON_DEFAULT,
      streamingThreadId: streamCtx?.thread || null,
      timeStr: smartTimestamp,
    });

    container.querySelectorAll(".thread-tab").forEach(btn => {
      const tid = btn.dataset.thread;
      btn.addEventListener("click", () => selectThread(tid));
      if (tid !== "default") btn.addEventListener("dblclick", () => _editLabel(btn, tid, renderThreadTabs));
    });
    container.querySelectorAll(".thread-tab-rename").forEach(btn => {
      btn.addEventListener("click", () => {
        const tab = btn.closest(".thread-tab-wrap").querySelector(".thread-tab");
        _editLabel(tab, btn.dataset.thread, renderThreadTabs);
      });
    });
    container.querySelectorAll(".thread-tab-close").forEach(btn => {
      btn.addEventListener("click", e => {
        e.stopPropagation();
        const tid = e.target.dataset.thread;
        if (tid) closeThread(tid);
      });
    });
    const newBtn = $("chatNewThreadBtn");
    if (newBtn) newBtn.addEventListener("click", () => createNewThread());

    const moreSelect = $("chatThreadMoreSelect");
    if (moreSelect) {
      moreSelect.addEventListener("change", e => {
        const tid = e.target.value;
        if (tid) selectThread(tid);
        e.target.value = "";
      });
    }

    const archiveBtn = $("chatArchiveBtn");
    if (archiveBtn) {
      archiveBtn.addEventListener("click", e => {
        e.stopPropagation();
        const wrap = archiveBtn.closest(".thread-archive-wrap");
        if (wrap?.classList.toggle("open")) _placeArchiveMenu();
      });
      if (archiveOpen) {
        archiveBtn.closest(".thread-archive-wrap").classList.add("open");
        _placeArchiveMenu();
        $("chatArchiveMenu").scrollTop = archiveScroll;
      }
    }

    const archiveMenu = $("chatArchiveMenu");
    if (archiveMenu) {
      archiveMenu.querySelectorAll(".thread-archive-item").forEach(btn => {
        btn.addEventListener("click", e => {
          e.stopPropagation();
          const tid = e.currentTarget.dataset.thread;
          if (tid) restoreThread(tid);
          const wrap = archiveMenu.closest(".thread-archive-wrap");
          if (wrap) wrap.classList.remove("open");
        });
      });
    }
  }

  /** The tab row scrolls sideways and would clip the menu, so it is laid over the page. */
  function _placeArchiveMenu() {
    const menu = $("chatArchiveMenu");
    const anchor = $("chatArchiveBtn").getBoundingClientRect();
    menu.style.left = "0px";
    menu.style.top = "0px";
    // Where 0,0 is depends on the containing block, so measure it.
    const origin = menu.getBoundingClientRect();
    const left = Math.max(8, Math.min(anchor.right - origin.width, window.innerWidth - origin.width - 8));
    menu.style.left = `${left - origin.left}px`;
    menu.style.top = `${anchor.bottom + 4 - origin.top}px`;
    menu.style.maxHeight = `${Math.max(160, Math.min(420, window.innerHeight - anchor.bottom - 16))}px`;
  }

  async function selectThread(threadId) {
    if (threadId === state.selectedThreadId) return;
    const prevThread = state.selectedThreadId;
    const name = state.selectedAnima;
    const input = $("chatPageInput");
    if (name && input) {
      saveDraft(name, input.value || "", prevThread);
    }

    state.selectedThreadId = threadId;
    state.activeThreadByAnima[state.selectedAnima] = threadId;
    clearUnreadForActiveThread(ctx, state.selectedAnima, threadId);
    refreshAnimaUnread(ctx, state.selectedAnima);
    ctx.controllers.anima.renderAnimaTabs();
    renderThreadTabs();
    syncModelSelect(ctx);

    if (!name) return;
    void ctx.controllers.anima.refreshSessions(name);

    if (input) {
      input.value = loadDraft(name, threadId);
      input.style.height = "auto";
      input.style.height = Math.min(input.scrollHeight, chatInputMaxHeight()) + "px";
    }
    ctx.controllers.streaming.showPendingIndicator();
    ctx.controllers.streaming.updateSendButton();

    const mgr = state.manager;
    const hs = mgr.getHistoryState(name, threadId);
    const needLoad = !hs || (hs.isFeed ? (hs.feedItems || []).length === 0 : hs.sessions.length === 0);
    // Start the load before rendering so the wait shows a spinner, not "no messages".
    const loading = needLoad
      ? mgr.loadHistory(name, threadId, CONSTANTS.HISTORY_PAGE_SIZE, state.fetchChatFeedHistory)
      : null;
    ctx.controllers.renderer.renderChat();

    if (loading) await loading;
    ctx.controllers.renderer.renderChat();
    scheduleSaveChatUiState(ctx);
    state.paneHost?.savePaneStates?.();
  }

  function _isUnused(thread) {
    return thread.label === t("thread.new")
      && state.manager.getMessages(state.selectedAnima, thread.id).length === 0
      && !hasHistoryContent(state.manager.getHistoryState(state.selectedAnima, thread.id));
  }

  function createNewThread() {
    if (!state.selectedAnima) return;
    const list = state.threads[state.selectedAnima] || [{ id: "default", label: t("thread.default_label"), unread: false }];
    // One unused thread is enough: go back to it instead of adding another.
    const unused = list.find(th => !th.archived && _isUnused(th));
    if (unused) {
      void selectThread(unused.id);
      $("chatPageInput")?.focus();
      return;
    }
    const { updatedList, newThreadId } = sharedCreateThread(list, state.selectedAnima);
    state.threads[state.selectedAnima] = updatedList;

    state.manager.setMessages(state.selectedAnima, newThreadId, []);

    renderThreadTabs();
    selectThread(newThreadId);
    $("chatPageInput")?.focus();
    scheduleSaveChatUiState(ctx);
  }

  function closeThread(threadId) {
    if (threadId === "default" || !state.selectedAnima) return;
    const list = state.threads[state.selectedAnima];
    if (!list) return;
    const closing = list.find(th => th.id === threadId);
    if (!closing) return;

    // An unused thread is dropped: the archive is for conversations.
    state.threads[state.selectedAnima] = _isUnused(closing)
      ? list.filter(th => th !== closing)
      : sharedCloseThread(list, threadId);
    // Don't destroy session — archived threads can be restored

    if (state.selectedThreadId === threadId) {
      state.selectedThreadId = "default";
      state.activeThreadByAnima[state.selectedAnima] = "default";
    }
    refreshAnimaUnread(ctx, state.selectedAnima);
    ctx.controllers.anima.renderAnimaTabs();
    renderThreadTabs();
    ctx.controllers.renderer.renderChat();
    scheduleSaveChatUiState(ctx);
    // Pane state is what a reload reopens; left as is, it reopens the closed thread.
    state.paneHost?.savePaneStates?.();
    void ctx.controllers.anima.refreshSessions(state.selectedAnima);
  }

  function restoreThread(threadId) {
    if (!state.selectedAnima) return;
    const list = state.threads[state.selectedAnima];
    if (!list) return;

    state.threads[state.selectedAnima] = sharedRestoreThread(list, threadId);
    renderThreadTabs();
    selectThread(threadId);
    scheduleSaveChatUiState(ctx);
  }

  function renderThreadDropdownMenu() {
    const menu = $("chatThreadDropdownMenu");
    const label = $("chatThreadDropdownLabel");
    if (!menu || !state.selectedAnima) return;

    const list = state.threads[state.selectedAnima] || [{ id: "default", label: t("thread.default_label"), unread: false }];
    const active = list.find(th => th.id === state.selectedThreadId);
    if (label) label.textContent = active?.label || t("thread.default_label");

    const defaultThread = list.filter(th => th.id === "default" && !th.archived);
    const nonDefault = list
      .filter(th => th.id !== "default" && !th.archived)
      .sort((a, b) => threadTimeValue(b.lastTs || "") - threadTimeValue(a.lastTs || ""));
    const visible = [...defaultThread, ...nonDefault];
    const archived = list.filter(th => th.archived)
      .sort((a, b) => threadTimeValue(b.lastTs || "") - threadTimeValue(a.lastTs || ""));
    const streamCtx = state.manager.getStreamingContext(state.selectedAnima);

    // New-thread action first: with many threads the menu grows long and a
    // bottom placement makes starting a conversation hard to reach.
    let html = `<div class="chat-thread-dd-new" data-chat-id="chatThreadDdNew">${t("thread.new_button")}</div>`
      + `<div class="chat-thread-dd-sep"></div>`;

    html += visible.map(th => {
      const isCurrent = th.id === state.selectedThreadId;
      const streaming = streamCtx?.thread === th.id;
      let cls = "chat-thread-dd-item";
      if (isCurrent) cls += " active";
      if (streaming) cls += " is-streaming";
      if (th.unread) cls += " has-unread";
      const closeBtn = th.id !== "default"
        ? ` <button class="chat-thread-dd-rename" data-thread="${escapeHtml(th.id)}" aria-label="${escapeHtml(t("thread.rename"))}">✎</button>`
          + `<button class="chat-thread-dd-close" data-thread="${escapeHtml(th.id)}" aria-label="${escapeHtml(t("thread.close_short"))}">&times;</button>`
        : "";
      return `<div class="${cls}" data-thread="${escapeHtml(th.id)}">`
        + `<span class="chat-thread-dd-label">${escapeHtml(th.label || th.id)}</span>`
        + closeBtn + `</div>`;
    }).join("");

    if (archived.length > 0) {
      html += `<div class="chat-thread-dd-sep"></div>`
        + `<div class="chat-thread-dd-heading">${escapeHtml(t("thread.archive_count", { count: archived.length }))}</div>`;
      archived.forEach(th => {
        html += `<div class="chat-thread-dd-item archived" data-thread="${escapeHtml(th.id)}">`
          + `<span class="chat-thread-dd-label">${escapeHtml(th.label || th.id)}</span>`
          + `<span class="chat-thread-dd-time">${escapeHtml(th.lastTs ? smartTimestamp(th.lastTs) : "")}</span>`
          + `<span class="chat-thread-dd-restore">↩</span></div>`;
      });
    }

    menu.innerHTML = html;

    menu.querySelectorAll(".chat-thread-dd-item:not(.archived)").forEach(el => {
      el.addEventListener("click", e => {
        if (e.target.closest("button, input")) return;
        const tid = el.dataset.thread;
        if (tid) selectThread(tid);
        $("chatThreadDropdown")?.classList.remove("open");
      });
    });
    menu.querySelectorAll(".chat-thread-dd-rename").forEach(btn => {
      btn.addEventListener("click", e => {
        e.stopPropagation();
        const label = btn.closest(".chat-thread-dd-item").querySelector(".chat-thread-dd-label");
        _editLabel(label, btn.dataset.thread, renderThreadDropdownMenu);
      });
    });
    menu.querySelectorAll(".chat-thread-dd-close").forEach(btn => {
      btn.addEventListener("click", e => {
        e.stopPropagation();
        const tid = btn.dataset.thread;
        if (tid) closeThread(tid);
        renderThreadDropdownMenu();
      });
    });
    menu.querySelectorAll(".chat-thread-dd-item.archived").forEach(el => {
      el.addEventListener("click", () => {
        const tid = el.dataset.thread;
        if (tid) restoreThread(tid);
        $("chatThreadDropdown")?.classList.remove("open");
      });
    });
    const newBtn = $("chatThreadDdNew");
    if (newBtn) {
      newBtn.addEventListener("click", () => {
        createNewThread();
        $("chatThreadDropdown")?.classList.remove("open");
      });
    }
  }

  function _updateThreadDropdownLabel() {
    const label = $("chatThreadDropdownLabel");
    if (!label || !state.selectedAnima) return;
    const list = state.threads[state.selectedAnima] || [{ id: "default", label: t("thread.default_label") }];
    const active = list.find(th => th.id === state.selectedThreadId);
    label.textContent = active?.label || t("thread.default_label");
  }

  return {
    renderThreadTabs, selectThread, createNewThread, closeThread, restoreThread, renderThreadDropdownMenu,
    refreshTitles, nameThread,
  };
}
