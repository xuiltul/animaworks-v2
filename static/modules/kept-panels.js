/* ── Panels as they looked last time ───────────
   A page that waits for the server shows what the same panels held when it was last
   open, until its own code fills them again. Only the picture is kept: buttons bound
   one by one work once the fresh content is in. */

import { recall, remember, storeGeneration } from "./local-store.js";

const SETTLE_MS = 1200;

/**
 * @param {HTMLElement} container
 * @param {string} page - Key of the page
 * @param {string[]} ids - Elements whose content is kept
 * @param {{ inert?: boolean }} [opts] - inert: for forms. Kept content cannot be used, so
 *   nobody saves an old value
 */
export function keepPanels(container, page, ids, { inert = false } = {}) {
  const key = `panels:${page}:${document.documentElement.lang}`;
  const panels = ids.map((id) => container.querySelector(`#${id}`)).filter(Boolean);
  if (!panels.length) return;
  const generation = storeGeneration();
  const filled = new Set();
  const save = new Map();
  let online = true;
  let timer = null;

  const store = async () => {
    timer = null;
    if (!online || !save.size) return;
    const content = { ...await recall(key), ...Object.fromEntries(save) };
    if (generation === storeGeneration()) await remember(key, content); // else signed out meanwhile
  };
  const observer = new MutationObserver((records) => {
    if (!container.isConnected || !panels.some((el) => container.contains(el))) { stop(); return; }
    for (const el of panels) {
      if (!records.some((r) => el === r.target || el.contains(r.target))) continue;
      filled.add(el);
      if (inert) el.inert = false;
      if (!el.querySelector(".loading-placeholder, .usage-loading, .taskboard-loading")) save.set(el.id, el.innerHTML);
    }
    clearTimeout(timer);
    timer = setTimeout(store, SETTLE_MS);
  });
  // An error drawn because the line is down is not worth keeping.
  const onNet = ({ detail }) => { online = detail.ok; if (!online) save.clear(); };
  const stop = () => { observer.disconnect(); document.removeEventListener("aw:net", onNet); };
  document.addEventListener("aw:net", onNet);
  const watch = () => { for (const el of panels) observer.observe(el, { childList: true, subtree: true, characterData: true }); };
  watch();

  void recall(key).then((kept) => {
    if (!kept || !container.isConnected) return;
    observer.takeRecords();
    observer.disconnect(); // our own drawing is not news
    for (const el of panels) {
      if (filled.has(el) || typeof kept[el.id] !== "string") continue;
      el.innerHTML = kept[el.id];
      if (inert) el.inert = true;
    }
    watch();
  });
}
