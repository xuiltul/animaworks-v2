// Bundle the browser UI into static/dist/ for a release.
//   cd scripts/web && npm ci && npm run build
// The server uses dist/index.html when it is there and static/index.html when it is not.
import { build } from "esbuild";
import { createHash } from "node:crypto";
import { mkdir, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, "../../static");
const dist = path.join(root, "dist");
const require = createRequire(import.meta.url);

const html = await readFile(path.join(root, "index.html"), "utf8");
const styles = [...html.matchAll(/href="__AW_BASE__\/_v\/__AW_VERSION__\/(styles\/[^"]+\.css)"/g)].map((m) => m[1]);
if (styles.length < 10) throw new Error("stylesheet list not found in index.html");

// ── Icons: only the ones some source file names ──

async function sources(dir) {
  const out = [];
  for (const entry of await readdir(path.join(root, dir), { withFileTypes: true })) {
    const rel = `${dir}/${entry.name}`;
    if (entry.isDirectory()) out.push(...await sources(rel));
    else if (entry.name.endsWith(".js")) out.push(rel);
  }
  return out;
}

async function iconModule() {
  const { icons } = require(path.join(root, "vendor/lucide/lucide.min.js"));
  const used = {};
  const files = ["index.html"];
  for (const dir of ["modules", "pages", "shared", "meeting"]) files.push(...await sources(dir));
  for (const file of files) {
    const text = await readFile(path.join(root, file), "utf8");
    // Names reach the page through tables and variables, so take every quoted word that is an icon.
    for (const [, name] of text.matchAll(/["'`]([a-z][a-z0-9]*(?:-[a-z0-9]+)*)["'`]/g)) {
      const icon = icons[name.replace(/(^|-)([a-z0-9])/g, (_, __, c) => c.toUpperCase())];
      if (icon) used[name] = icon;
    }
  }
  if (!used.copy || !used.check) throw new Error("icon scan found too little");
  return `
    const ICONS = ${JSON.stringify(used)};
    const NS = "http://www.w3.org/2000/svg";
    function draw(el) {
      const name = el.getAttribute("data-lucide"), icon = ICONS[name], cls = "lucide-" + name;
      if (!icon) { console.warn("icon not bundled:", name); return; }
      if (el.tagName.toLowerCase() === "svg" && el.classList.contains(cls)) return;
      const svg = document.createElementNS(NS, "svg");
      const base = { xmlns: NS, width: 24, height: 24, viewBox: "0 0 24 24", fill: "none", stroke: "currentColor",
        "stroke-width": 2, "stroke-linecap": "round", "stroke-linejoin": "round" };
      for (const [k, v] of Object.entries(base)) svg.setAttribute(k, v);
      for (const { name: k, value } of el.attributes) svg.setAttribute(k, value);
      const own = [...el.classList].filter((c) => !c.startsWith("lucide"));
      svg.setAttribute("class", ["lucide", cls, ...own].join(" "));
      for (const [tag, attrs] of icon) {
        const node = document.createElementNS(NS, tag);
        for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, v);
        svg.appendChild(node);
      }
      el.replaceWith(svg);
    }
    window.lucide = { createIcons() { document.querySelectorAll("[data-lucide]").forEach(draw); } };
    window.lucide.createIcons();
  `;
}

const virtual = {
  main: `import "virtual:icons"; import "./modules/app.js";`,
  marked: `import * as marked from "marked"; window.marked = { ...marked };
    window.__awLoadMath = () => import("virtual:math");`,
  math: `import katex from "katex"; import markedKatex from "marked-katex-extension"; 
    window.katex = katex; window.markedKatex = markedKatex;`,
  icons: await iconModule(),
  styles: [`@import "katex/dist/katex.min.css";`, ...styles.map((file) => `@import "${root}/${file}";`)].join("\n"),
};

const plugin = {
  name: "animaworks",
  setup(b) {
    b.onResolve({ filter: /^virtual:/ }, ({ path: p }) => ({ path: p.slice(8), namespace: "virtual" }));
    b.onLoad({ filter: /.*/, namespace: "virtual" }, ({ path: name }) => ({
      contents: virtual[name], loader: name === "styles" ? "css" : "js", resolveDir: name === "main" ? root : here,
    }));
    b.onResolve({ filter: /^\/shared\// }, ({ path: p }) => ({ path: path.join(root, p) }));
    // Chunks live in dist/, one level below the folder these addresses are relative to.
    b.onLoad({ filter: /\.js$/ }, async ({ path: file }) => {
      if (!file.startsWith(root + path.sep)) return null;
      // It reads window.marked while it loads, and shared chunks run before the entry's own code.
      const needs = file === path.join(root, "modules/state.js") ? 'import "virtual:marked";\n' : "";
      const contents = needs + (await readFile(file, "utf8")).replace(
        /new URL\((['"])(\.[^'"]+)\1,\s*import\.meta\.url\)/g,
        (_, __, rel) => `new URL("../${path.relative(root, path.resolve(path.dirname(file), rel))}", import.meta.url)`,
      );
      return { contents, loader: "js" };
    });
  },
};

await rm(dist, { recursive: true, force: true });
const result = await build({
  entryPoints: { app: "virtual:main", styles: "virtual:styles" },
  outdir: dist, bundle: true, format: "esm", splitting: true, minify: true, metafile: true,
  target: ["es2022", "safari16"], entryNames: "[name]-[hash]", chunkNames: "c-[hash]", assetNames: "a-[hash]",
  loader: { ".woff2": "file", ".woff": "empty", ".ttf": "empty", ".png": "file", ".svg": "file", ".jpg": "file" },
  legalComments: "linked", plugins: [plugin], absWorkingDir: root, logLevel: "warning", charset: "utf8",
});

const outputs = Object.entries(result.metafile.outputs).map(([file, info]) => ({ file: path.relative(dist, path.resolve(root, file)), ...info }));
const entry = (name) => outputs.find((o) => o.entryPoint === `virtual:${name}`).file;
const closure = (file, seen = new Set()) => {
  if (seen.has(file)) return seen;
  seen.add(file);
  for (const { path: p, kind } of outputs.find((o) => o.file === file).imports) {
    if (kind === "import-statement") closure(path.relative(dist, path.resolve(root, p)), seen);
  }
  return seen;
};
const css = entry("styles");

// ── What the start needs, in one file ──
// The other pages stay apart: with them in it, the first visit on a slow line takes half as long again.

const chat = outputs.find((o) => o.entryPoint === "pages/chat.js").file;
const start = [...closure(chat, closure(entry("main")))];
const alias = (file, name) => `${file.replace(/\W/g, "_")}$${name}`;
const names = (file) => outputs.find((o) => o.file === file).exports;
const joined = await build({
  stdin: {
    contents: start.map((file) => [
      `import "./${file}";`,
      ...names(file).map((name) => `export { ${name} as ${alias(file, name)} } from "./${file}";`),
    ].join("\n")).join("\n"),
    resolveDir: dist,
  },
  outfile: path.join(dist, "app.js"), bundle: true, format: "esm", minify: true, write: false,
  target: ["es2022", "safari16"], legalComments: "none", logLevel: "warning", charset: "utf8",
  plugins: [{
    name: "other-pages-stay-apart",
    setup(b) {
      b.onResolve({ filter: /^\.\// }, ({ path: p }) => (start.includes(p.slice(2)) ? null : { path: p, external: true }));
    },
  }],
});
const code = joined.outputFiles[0].contents;
const js = `start-${createHash("sha256").update(code).digest("hex").slice(0, 8)}.js`;
await writeFile(path.join(dist, js), code);
// The other pages import the parts by their own names, so those now point into the one file.
for (const file of start) {
  const list = names(file).map((name) => `${alias(file, name)} as ${name}`).join(",");
  await writeFile(path.join(dist, file), `export{${list}}from"./${js}";`);
}
const url = (file) => `__AW_BASE__/_v/__AW_VERSION__/dist/${file}`;

const replace = (text, name, body) => {
  const re = new RegExp(`<!-- build:${name} -->[\\s\\S]*?<!-- /build:${name} -->`);
  if (!re.test(text)) throw new Error(`build:${name} missing in index.html`);
  return text.replace(re, () => body);
};
let page = replace(html, "head", [
  '<meta name="aw-bundled" content="1">',
  `<link rel="preload" as="style" href="${url(css)}">`,
  `<link rel="modulepreload" href="${url(js)}">`,
].join("\n  "));
// After the boot shell: a stylesheet blocks the painting of what follows it only.
page = replace(page, "style", `<link rel="stylesheet" href="${url(css)}">`);
page = replace(page, "scripts", `<script type="module" src="${url(js)}"></script>`);
await writeFile(path.join(dist, "index.html"), page);

// ── Files the service worker keeps ──

const keep = {};
const add = async (rel) => {
  keep[rel] = createHash("sha256").update(await readFile(path.join(root, rel))).digest("hex").slice(0, 16);
};
for (const file of [js, ...outputs.map((o) => o.file)]) if (!/LEGAL|\.map$/.test(file)) await add(`dist/${file}`);
for (const locale of ["ja", "en", "ko"]) await add(`i18n/${locale}.json`);
await add("modules/voice-worklet.js");
await add("vendor/d3.v7.min.js");
const worker = await readFile(path.join(root, "pwa/sw.js"), "utf8");
if (!worker.includes("{/*AW_FILES*/}")) throw new Error("file list marker missing in sw.js");
await writeFile(path.join(dist, "sw.js"), worker.replace("{/*AW_FILES*/}", JSON.stringify(keep)));

const kb = (n) => `${(n / 1024).toFixed(0)} KB`;
console.log(`start: 1 js ${kb(code.length)}, css ${kb(outputs.find((o) => o.file === css).bytes)}; kept files: ${Object.keys(keep).length}`);
