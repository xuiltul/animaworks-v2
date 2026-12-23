// ── Files linked in anima replies ──────────────────────
// Animas hand over a file as a Markdown link to its path on the server, such as
// [Report](sandbox:/home/user/work/report.pdf). No browser can open that by itself.

/**
 * The server path a link points at, or "" for any other link.
 * @param {string} href
 */
export function linkedFilePath(href) {
  const match = /^(?:sandbox:|file:\/\/)?(\/(?:home|Users|tmp|mnt|srv|opt|var)\/[^?#]+)/i.exec(String(href || ""));
  if (!match) return "";
  try {
    return decodeURIComponent(match[1]);
  } catch {
    return match[1]; // a literal "%" in the name
  }
}

const KINDS = {
  image: "png jpg jpeg gif webp",
  audio: "mp3 wav m4a aac ogg opus flac",
  video: "mp4 m4v mov webm",
  pdf: "pdf",
  html: "html htm",
  markdown: "md markdown",
  csv: "csv",
  text: "txt log json yaml yml toml ini py js ts sh sql xml",
  xlsx: "xlsx xlsm",
  docx: "docx",
  pptx: "pptx",
};
const KIND_BY_EXTENSION = Object.fromEntries(
  Object.entries(KINDS).flatMap(([kind, extensions]) => extensions.split(" ").map((ext) => [ext, kind])),
);

/** How the file viewer shows a file, or "other" when it can only be downloaded. */
export function linkedFileKind(name) {
  return KIND_BY_EXTENSION[/\.([^./]+)$/.exec(name)?.[1].toLowerCase()] || "other";
}

/** URL path (without the base path) the server offers the file under. */
export function linkedFileUrl(anima, path, { preview = false } = {}) {
  const encoded = path.slice(1).split("/").map(encodeURIComponent).join("/");
  return `/api/animas/${encodeURIComponent(anima)}/${preview ? "file-previews" : "files"}/${encoded}`;
}

/** Markdown ends a link target at a space, so targets with spaces need angle brackets. */
export function bracketLinkedPaths(text) {
  if (typeof text !== "string" || !/\]\((?:sandbox:|file:)/.test(text)) return text;
  return text.replace(
    /\]\(((?:sandbox:|file:\/\/)\/(?:[^()<>\n"]|\([^()<>\n"]*\))* (?:[^()<>\n"]|\([^()<>\n"]*\))*)\)/g,
    (_, target) => `](<${target.trim()}>)`,
  );
}
