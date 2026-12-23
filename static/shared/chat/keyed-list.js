// ── Keyed list patching ──────────────────────
// Updates a long list by touching only the blocks that changed. Rewriting the whole
// message list on every poll re-parses every message, restarts images, closes opened
// details and drops the reader's text selection.

/** @type {WeakMap<Element, Map<string, { html: string, node: Element, live: boolean }>>} */
const _rendered = new WeakMap();

function _build(container, html) {
  const template = container.ownerDocument.createElement("template");
  template.innerHTML = html;
  if (template.content.childElementCount === 1) return template.content.firstElementChild;
  const wrap = container.ownerDocument.createElement("div");
  wrap.append(template.content);
  return wrap;
}

/**
 * Make `container` show exactly `blocks`, in order.
 *
 * @param {Element} container
 * @param {Array<{ id: string, html: string, live?: boolean, sticky?: boolean }>} blocks
 *   live: updated in place by the caller while it stays live, so its node is left alone.
 *   sticky: left alone while the reader has it expanded.
 * @returns {Element[]} Nodes created by this call
 */
export function patchKeyedList(container, blocks) {
  if (!container.ownerDocument) {
    container.innerHTML = blocks.map(block => block.html).join("");
    return [];
  }
  const previous = _rendered.get(container) || new Map();
  const next = new Map();
  const created = [];
  for (const block of blocks) {
    let id = block.id;
    for (let n = 2; next.has(id); n += 1) id = `${block.id}#${n}`;
    const old = previous.get(id);
    const usable = old && old.node.parentNode === container;
    const keep = usable && (old.html === block.html
      || (block.live && old.live)
      || (block.sticky && old.node.classList.contains("expanded"))
      || old.node.classList.contains("editing"));
    if (keep) {
      next.set(id, old);
      continue;
    }
    const node = _build(container, block.html);
    created.push(node);
    next.set(id, { html: block.html, node, live: Boolean(block.live) });
  }

  const wanted = new Set([...next.values()].map(entry => entry.node));
  for (const child of [...container.childNodes]) if (!wanted.has(child)) child.remove();
  let cursor = container.firstChild;
  for (const { node } of next.values()) {
    if (node === cursor) cursor = cursor.nextSibling;
    else container.insertBefore(node, cursor);
  }
  _rendered.set(container, next);
  return created;
}

/**
 * Remember what the reader is looking at, so content added or resized above it does
 * not move it.
 * @param {Element} container
 * @param {string} [selector] - Blocks that can serve as the reference
 * @returns {function(): boolean} Call after the change; false when the reference is gone
 */
export function holdScrollPosition(container, selector = "[data-message-row]") {
  if (!container.ownerDocument) return () => false;
  const top = container.getBoundingClientRect().top;
  const anchor = [...container.children].find(el => el.matches(selector) && el.getBoundingClientRect().bottom > top);
  const offset = anchor?.getBoundingClientRect().top;
  return () => {
    if (!anchor?.isConnected) return false;
    container.scrollTop += anchor.getBoundingClientRect().top - offset;
    return true;
  };
}
