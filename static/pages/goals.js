// ── Goals Page (thin entry) ───────────────────
// The goals screen lives in ./goals/. This file wires the router's
// render/destroy lifecycle to a goals page instance.
import { createGoalsPage } from "./goals/index.js";

let _page = null;

export async function render(container, options = {}) {
  if (_page) _page.destroy();
  _page = createGoalsPage(container, options);
  await _page.render();
}

export function destroy() {
  if (!_page) return;
  _page.destroy();
  _page = null;
}
