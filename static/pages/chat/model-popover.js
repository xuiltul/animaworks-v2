// ── Model button in the composer: a popover to pick the thread's model and effort ──
import { modelKey, syncModelSelect, scheduleSaveChatUiState } from "./ctx.js";
import { fetchModelCatalog, populateModelSelect } from "../../shared/chat/model-picker.js";

export function createModelPopover(ctx) {
  const { state } = ctx;
  const { t } = ctx.deps;
  const btn = ctx.$("chatModelBtn");
  const pop = ctx.$("chatModelPopover");
  const model = ctx.$("chatPageModel");
  const effort = ctx.$("chatPageEffort");
  const note = ctx.$("chatModelNote");
  let loaded = false;
  let loading = false;

  // The first list after a server start takes a while, so say so and retry a failure on open.
  async function loadCatalog() {
    if (loaded || loading) return;
    loading = true;
    note.textContent = t("chat.model_loading");
    note.hidden = false;
    const catalog = await fetchModelCatalog();
    loading = false;
    loaded = catalog.ok;
    note.textContent = loaded ? "" : t("chat.model_load_error");
    note.hidden = loaded;
    if (!loaded) return;
    populateModelSelect(model, catalog, "", {
      defaultLabel: t("chat.model_default"),
      otherLabel: t("chat.model_group_other"),
    });
    syncModelSelect(ctx);
  }

  function setOpen(open) {
    pop.hidden = !open;
    btn.setAttribute("aria-expanded", String(open));
    if (!open) return;
    syncModelSelect(ctx);
    void loadCatalog();
  }

  function store(map, value) {
    if (!state.selectedAnima) return;
    map[modelKey(state.selectedAnima, state.selectedThreadId)] = value;
    syncModelSelect(ctx);
    scheduleSaveChatUiState(ctx);
  }

  btn.addEventListener("click", () => setOpen(pop.hidden));
  model.addEventListener("change", () => store(state.modelByThread, model.value));
  effort.addEventListener("change", () => store(state.effortByThread, effort.value));
  pop.addEventListener("keydown", (e) => {
    if (e.key !== "Escape") return;
    e.stopPropagation();
    setOpen(false);
    btn.focus();
  });
  const onOutside = (e) => {
    if (!pop.hidden && !pop.contains(e.target) && !btn.contains(e.target)) setOpen(false);
  };
  document.addEventListener("pointerdown", onOutside);
  void loadCatalog();

  return { destroy: () => document.removeEventListener("pointerdown", onOutside) };
}
