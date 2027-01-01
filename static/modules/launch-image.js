/* ── iPhone launch picture ──
   iOS shows black, then white, for a second or two while it starts a home-screen app,
   unless the page named a picture when it was added to the home screen. The picture must
   match the screen to the pixel, so it is drawn here: the same skeleton as #bootShell. */

export function addLaunchImage() {
  if (navigator.standalone !== false) return; // only Safari on iOS, before it is added
  const w = Math.min(screen.width, screen.height);
  const h = Math.max(screen.width, screen.height);
  const scale = window.devicePixelRatio || 1;
  const canvas = document.createElement("canvas");
  canvas.width = Math.round(w * scale);
  canvas.height = Math.round(h * scale);
  const g = canvas.getContext("2d");
  if (!g) return;
  g.scale(scale, scale);

  const colors = getComputedStyle(document.documentElement);
  const color = (name, fallback) => colors.getPropertyValue(name).trim() || fallback;
  const fill = color("--boot-fill", "#f0f0f0");
  const box = (x, y, width, height, r) => { g.beginPath(); g.roundRect(x, y, width, height, r); g.fill(); };
  const notch = h / w > 2; // screens without a home button
  const top = notch ? 62 : 20;
  const bottom = notch ? 34 : 0;

  g.fillStyle = color("--boot-bg", "#fff");
  g.fillRect(0, 0, w, h);
  g.fillStyle = color("--boot-line", "#e5e5e5");
  g.fillRect(0, top + 51, w, 1);
  g.fillStyle = fill;
  box(44, top + 8, 36, 36, 18);
  box(90, top + 19, 110, 14, 7);
  let y = h - bottom - 92;
  box(8, y + 6, w - 16, 76, 20);
  y -= 14;
  for (const [i, height] of [88, 40, 120, 40, 64].entries()) {
    const width = (w - 28) * (i % 2 ? 0.48 : 0.72);
    y -= height;
    box(i % 2 ? w - 14 - width : 14, y, width, height, 16);
    y -= 14;
  }

  const link = document.createElement("link");
  link.rel = "apple-touch-startup-image";
  link.href = canvas.toDataURL("image/png");
  document.head.appendChild(link);
}
