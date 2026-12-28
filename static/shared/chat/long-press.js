// ── Long Press Reply ────────────────────────────
// Pressing a chat bubble for 450ms opens its menu (reply, copy, select text).
// Only where bubbles are not selectable: a mouse on a desktop holds the button
// to select text, and replies with the hover buttons.

export const LONG_PRESS_MS = 450;
export const MOVE_CANCEL_PX = 10;

const INTERACTIVE_SELECTOR =
  "a, button, input, textarea, select, label, summary, details, img, audio, video," +
  " [contenteditable]:not([contenteditable=\"false\"]), .chat-file-card, .chat-file-media";
// Same condition as the user-select rule in chat-line.css.
const TOUCH_SCREEN_QUERY = "(hover: none), (pointer: coarse)";
const FALLBACK_HOLD_VIBRATION_MS = 15;

/** True when the press landed on a link, image, button or editable control. */
export function isInteractiveTarget(target) {
  return Boolean(target && typeof target.closest === "function" && target.closest(INTERACTIVE_SELECTOR));
}

/** True when the page currently has a non-empty text selection. */
export function hasTextSelection(win) {
  try {
    const selection = win?.getSelection?.();
    return Boolean(selection && String(selection).length > 0);
  } catch {
    return false;
  }
}

function _pointerKey(event) {
  return event?.pointerId ?? 0;
}

function _distanceSquared(ax, ay, bx, by) {
  const dx = Number(ax || 0) - Number(bx || 0);
  const dy = Number(ay || 0) - Number(by || 0);
  return dx * dx + dy * dy;
}

/**
 * Bind one delegated long-press controller to the messages container.
 * Timers and the document/window can be injected so tests run synchronously.
 */
export function createLongPressController(container, options = {}) {
  if (!container) return { destroy() {} };
  const {
    onTrigger,
    delayMs = LONG_PRESS_MS,
    moveCancelPx = MOVE_CANCEL_PX,
    doc = typeof document !== "undefined" ? document : null,
    win = typeof window !== "undefined" ? window : null,
    nav = typeof navigator !== "undefined" ? navigator : null,
    setTimer = (fn, ms) => setTimeout(fn, ms),
    clearTimer = (id) => clearTimeout(id),
  } = options;

  const pointers = new Set();
  const listeners = [];
  let active = null;
  let timer = null;
  let suppressClick = false;
  let suppressContextMenu = false;
  let destroyed = false;

  function _listen(target, event, handler, opts) {
    if (!target || typeof target.addEventListener !== "function") return;
    target.addEventListener(event, handler, opts);
    listeners.push({ target, event, handler, opts });
  }

  function _setPressing(bubble, on) {
    bubble?.classList?.toggle?.("pressing", Boolean(on));
  }

  function _clearTimer() {
    if (timer != null) {
      clearTimer(timer);
      timer = null;
    }
  }

  function _cancel() {
    _clearTimer();
    if (active) _setPressing(active.bubble, false);
    active = null;
  }

  function _finish() {
    _clearTimer();
    if (active) _setPressing(active.bubble, false);
    active = null;
  }

  function _fire() {
    timer = null;
    if (destroyed || !active || active.triggered) return;
    if (pointers.size > 1 || hasTextSelection(win)) {
      _cancel();
      return;
    }
    const { row, bubble } = active;
    active.triggered = true;
    _finish();
    try {
      nav?.vibrate?.(FALLBACK_HOLD_VIBRATION_MS);
    } catch {
      // Vibration is best-effort on devices that expose it.
    }
    suppressClick = true;
    suppressContextMenu = true;
    const target = {
      type: row.dataset?.notificationId ? "notification" : "message",
      notificationId: row.dataset?.notificationId || "",
      callbackId: row.dataset?.callbackId || "",
      text: bubble.dataset?.replyText || bubble.dataset?.rawText || bubble.textContent || "",
      name: bubble.dataset?.replyName || "",
      messageTs: bubble.dataset?.messageTs || "",
    };
    onTrigger?.({ row, bubble, target });
  }

  function _onPointerDown(event) {
    if (destroyed) return;
    if (event?.pointerType === "mouse"
      && (event.button || !win?.matchMedia?.(TOUCH_SCREEN_QUERY)?.matches)) return;
    const key = _pointerKey(event);
    pointers.add(key);
    // A stale suppression must not swallow a later, unrelated tap.
    suppressClick = false;
    suppressContextMenu = false;
    if (pointers.size > 1) {
      _cancel();
      return;
    }
    const target = event?.target;
    const bubble = target?.closest?.(".chat-line-bubble");
    if (!bubble || bubble.classList?.contains("streaming")) return;
    if (isInteractiveTarget(target)) return;
    const row = bubble.closest?.(".chat-line");
    if (!row) return;
    if (hasTextSelection(win)) return;
    active = {
      key,
      row,
      bubble,
      startX: event.clientX,
      startY: event.clientY,
      triggered: false,
    };
    _setPressing(bubble, true);
    _clearTimer();
    timer = setTimer(_fire, delayMs);
  }

  /** A press outside the list, such as in the menu, must keep its own context menu. */
  function _onAnyPointerDown() {
    suppressContextMenu = false;
  }

  function _onPointerMove(event) {
    if (!active || active.triggered) return;
    if (_pointerKey(event) !== active.key) return;
    if (_distanceSquared(event.clientX, event.clientY, active.startX, active.startY) >= moveCancelPx * moveCancelPx) {
      _cancel();
    }
  }

  function _onPointerEnd(event) {
    const key = _pointerKey(event);
    pointers.delete(key);
    if (!active) return;
    if (active.key === key) _finish();
  }

  function _onScroll() {
    if (active && !active.triggered) _cancel();
  }

  function _onSelectionChange() {
    if (active && !active.triggered && hasTextSelection(win)) _cancel();
  }

  function _onContextMenu(event) {
    if (suppressContextMenu) {
      event?.preventDefault?.();
      event?.stopPropagation?.();
      suppressContextMenu = false;
      return;
    }
    if (active && !active.triggered) event?.preventDefault?.();
  }

  function _onClickCapture(event) {
    if (!suppressClick) return;
    suppressClick = false;
    event?.preventDefault?.();
    event?.stopPropagation?.();
    event?.stopImmediatePropagation?.();
  }

  _listen(container, "pointerdown", _onPointerDown);
  _listen(container, "scroll", _onScroll, { passive: true });
  _listen(container, "click", _onClickCapture, true);
  _listen(doc, "pointerdown", _onAnyPointerDown, true);
  _listen(doc, "pointermove", _onPointerMove);
  _listen(doc, "pointerup", _onPointerEnd);
  _listen(doc, "pointercancel", _onPointerEnd);
  _listen(doc, "scroll", _onScroll, { capture: true, passive: true });
  _listen(doc, "selectionchange", _onSelectionChange);
  _listen(doc, "contextmenu", _onContextMenu);

  return {
    destroy() {
      destroyed = true;
      _cancel();
      pointers.clear();
      for (const { target, event, handler, opts } of listeners) {
        target.removeEventListener?.(event, handler, opts);
      }
      listeners.length = 0;
    },
  };
}
