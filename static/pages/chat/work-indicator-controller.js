// ── Chat Background Task Poller ──
// Polls the running tasks for the selected Anima so the chat header can append
// the background count and list task titles in its tooltip. The old chip strip
// above the composer is gone; live tool/thinking details stay in the bubble.
import { CONSTANTS } from "./ctx.js";
import { normalizeRunningTasks } from "../../shared/activity-context.js";

/**
 * @param {ReturnType<import("./ctx.js").createChatContext>} ctx
 */
export function createWorkIndicatorController(ctx) {
  const { state, deps } = ctx;
  const { api } = deps;

  /** @type {Array<Record<string, unknown>>} */
  let _bgTasks = [];
  let _pollTimer = null;
  let _pollInFlight = false;
  let _pollAgain = false;
  let _destroyed = false;

  function _refreshHead() {
    ctx.controllers?.head?.refresh?.();
  }

  async function _pollRunningTasks() {
    if (_destroyed) return;
    if (_pollInFlight) {
      _pollAgain = true;
      return;
    }
    const anima = state.selectedAnima;
    if (!anima) {
      if (_bgTasks.length) {
        _bgTasks = [];
        _refreshHead();
      }
      return;
    }
    _pollInFlight = true;
    try {
      const data = await api(
        `/api/activity/running-tasks?anima=${encodeURIComponent(anima)}`,
      );
      if (_destroyed || state.selectedAnima !== anima) return;
      // Keep only the selected anima's tasks (the API filters too; defensive).
      _bgTasks = normalizeRunningTasks(data).filter(
        (task) => !task.anima || task.anima === anima,
      );
      _refreshHead();
    } catch (err) {
      console.error("Failed to load running activity tasks:", err);
      if (_destroyed || state.selectedAnima !== anima) return;
      if (_bgTasks.length) {
        _bgTasks = [];
        _refreshHead();
      }
    } finally {
      _pollInFlight = false;
      if (_pollAgain && !_destroyed) {
        _pollAgain = false;
        void _pollRunningTasks();
      }
    }
  }

  function onAnimaChange() {
    if (_destroyed) return;
    _bgTasks = [];
    _refreshHead();
    void _pollRunningTasks();
  }

  function destroy() {
    _destroyed = true;
    if (_pollTimer) {
      clearInterval(_pollTimer);
      _pollTimer = null;
    }
    _pollAgain = false;
    _bgTasks = [];
    _refreshHead();
  }

  _pollTimer = setInterval(() => {
    void _pollRunningTasks();
  }, CONSTANTS.CHAT_POLL_INTERVAL_MS);
  if (state.selectedAnima) void _pollRunningTasks();

  return {
    onAnimaChange,
    destroy,
    /** Snapshot of the currently selected Anima's background tasks. */
    getTasks() {
      return _bgTasks.slice();
    },
  };
}
