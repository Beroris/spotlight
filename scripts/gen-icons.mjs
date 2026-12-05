// Writes Spotlight's interface icons to assets/icons, from one set of shapes on a 24-unit grid.
//
//   node scripts/gen-icons.mjs
//
// Every icon is white, so the app can colour it. The style is duotone: a 1.7 line, and the
// icon's main shape filled at 20% under it. Play, pause and the liked heart are solid.
//
// The parts of an icon:
//   body  - its main closed shape: filled at 20% and outlined
//   cut   - a hole in the body, left out of the fill and outlined
//   tint  - a shape that is only filled at 20%
//   line  - a stroke
//   dot   - a small solid shape
//   fill  - a solid shape
import { writeFileSync } from "node:fs";

const STROKE = 1.7;
const TINT = 0.2;
const OUT = new URL("../assets/icons/", import.meta.url);

const round2 = (n) => Number(n.toFixed(2));
// Every number written to two places at most.
function rrect(x0, y0, x1, y1, r) {
  const [L, T, R, B, a, b, c, d, k] = [x0, y0, x1, y1, x0 + r, x1 - r, y0 + r, y1 - r, r].map(round2);
  return `M${a} ${T} H${b} A${k} ${k} 0 0 1 ${R} ${c} V${d} A${k} ${k} 0 0 1 ${b} ${B} H${a} A${k} ${k} 0 0 1 ${L} ${d} V${c} A${k} ${k} 0 0 1 ${a} ${T} Z`;
}
function circle(cx, cy, r) {
  const [left, right, y, k] = [cx - r, cx + r, cy, r].map(round2);
  return `M${left} ${y} A${k} ${k} 0 1 0 ${right} ${y} A${k} ${k} 0 1 0 ${left} ${y} Z`;
}

// Eight soft teeth around a ring.
function gear() {
  const cx = 12, cy = 12, outer = 9.7, inner = 7.5, teeth = 8, topHalf = 8.5, baseHalf = 14.5;
  const at = (r, deg) => {
    const a = (deg * Math.PI) / 180;
    return `${round2(cx + r * Math.cos(a))} ${round2(cy + r * Math.sin(a))}`;
  };
  let d = "";
  for (let k = 0; k < teeth; k++) {
    const c = k * (360 / teeth) - 90;
    d += k === 0 ? `M${at(inner, c - baseHalf)} ` : `A${inner} ${inner} 0 0 1 ${at(inner, c - baseHalf)} `;
    d += `L${at(outer, c - topHalf)} A${outer} ${outer} 0 0 1 ${at(outer, c + topHalf)} L${at(inner, c + baseHalf)} `;
  }
  return d + `A${inner} ${inner} 0 0 1 ${at(inner, -90 - baseHalf)} Z`;
}

const HEART = "M12 19.8 C9.6 18.3 3.6 14.4 3.6 9.4 C3.6 6.8 5.6 4.8 8.1 4.8 C9.7 4.8 11.2 5.7 12 7 C12.8 5.7 14.3 4.8 15.9 4.8 C18.4 4.8 20.4 6.8 20.4 9.4 C20.4 14.4 14.4 18.3 12 19.8 Z";
const COMPUTER = [{ body: rrect(3, 4.5, 21, 16.5, 2) }, { line: "M8.5 20 H15.5 M12 16.5 V20" }];
const SPEAKER_CONE = "M3.5 9.4 H6.8 L11.5 5.4 V18.6 L6.8 14.6 H3.5 Z";
const REPEAT = [
  { line: "M17 3.8 L19.9 6.7 L17 9.6" },
  { line: "M4.1 11.5 V10.5 A3.8 3.8 0 0 1 7.9 6.7 H19.9" },
  { line: "M7 20.2 L4.1 17.3 L7 14.4" },
  { line: "M19.9 12.5 V13.5 A3.8 3.8 0 0 1 16.1 17.3 H4.1" },
];

const ICONS = {
  home: [
    { body: "M4.5 10.4 L12 4.3 L19.5 10.4 V18.3 A2.2 2.2 0 0 1 17.3 20.5 H6.7 A2.2 2.2 0 0 1 4.5 18.3 Z" },
    { line: "M9.8 20.5 V16.3 A2.2 2.2 0 0 1 14.2 16.3 V20.5" },
  ],
  search: [{ body: circle(10.8, 10.8, 6.6) }, { line: "M15.7 15.7 L20 20" }],
  settings: [{ body: gear(), cut: circle(12, 12, 3) }],
  plus: [{ line: "M12 5 V19 M5 12 H19" }],
  // Add to a playlist.
  add: [{ body: circle(12, 12, 8.6) }, { line: "M12 8.3 V15.7 M8.3 12 H15.7" }],
  refresh: [
    { line: "M20.5 11 A8.5 8.5 0 0 0 5.7 6.4 L3.5 8.5" },
    { line: "M3.5 4 V8.5 H8" },
    { line: "M3.5 13 A8.5 8.5 0 0 0 18.3 17.6 L20.5 15.5" },
    { line: "M20.5 20 V15.5 H16" },
  ],
  // The library's narrow and wide sizes: a window with its side column filled in.
  sidebar: [
    { tint: "M5.5 4.5 H9.5 V19.5 H5.5 A2.5 2.5 0 0 1 3 17 V7 A2.5 2.5 0 0 1 5.5 4.5 Z" },
    { line: rrect(3, 4.5, 21, 19.5, 2.5) },
    { line: "M9.5 4.5 V19.5" },
  ],
  heart: [{ body: HEART }],
  "heart-filled": [{ fill: HEART }, { line: HEART }],
  shuffle: [
    { line: "M3.5 17 H6.5 C8.5 17 9.8 16.1 10.8 14.4 L13.2 9.6 C14.2 7.9 15.5 7 17.5 7 H20.5" },
    { line: "M3.5 7 H6.5 C8.5 7 9.8 7.9 10.8 9.6 L11.2 10.4" },
    { line: "M12.8 13.6 L13.2 14.4 C14.2 16.1 15.5 17 17.5 17 H20.5" },
    { line: "M17.8 4.3 L20.5 7 L17.8 9.7" },
    { line: "M17.8 14.3 L20.5 17 L17.8 19.7" },
  ],
  // Skip back and on: a triangle and a bar.
  previous: [
    { line: "M5.75 6 V18" },
    { body: "M18.25 6.6 C18.25 5.6 17.15 5 16.35 5.6 L8.85 11.1 C8.25 11.6 8.25 12.4 8.85 12.9 L16.35 18.4 C17.15 19 18.25 18.4 18.25 17.4 Z" },
  ],
  next: [
    { body: "M5.75 6.6 C5.75 5.6 6.85 5 7.65 5.6 L15.15 11.1 C15.75 11.6 15.75 12.4 15.15 12.9 L7.65 18.4 C6.85 19 5.75 18.4 5.75 17.4 Z" },
    { line: "M18.25 6 V18" },
  ],
  play: [{ fill: "M8 5.7 C8 4.9 8.9 4.4 9.6 4.9 L19.1 11.2 C19.7 11.6 19.7 12.4 19.1 12.8 L9.6 19.1 C8.9 19.6 8 19.1 8 18.3 Z" }],
  pause: [{ fill: rrect(6.4, 5, 10.2, 19, 1.4) + " " + rrect(13.8, 5, 17.6, 19, 1.4) }],
  repeat: REPEAT,
  "repeat-one": [...REPEAT, { line: "M11.2 10.8 L12.5 9.9 V14.3" }],
  computer: COMPUTER,
  device: COMPUTER,
  phone: [{ body: rrect(6.5, 2.8, 17.5, 21.2, 2.5) }, { line: "M10.8 18.2 H13.2" }],
  speaker: [{ body: rrect(6, 2.8, 18, 21.2, 2.6) }, { line: circle(12, 14.3, 2.9) }, { dot: circle(12, 7.4, 1.1) }],
  tv: [{ body: rrect(3, 4.5, 21, 16.5, 2) }, { line: "M8 20 H16" }],
  lyrics: [
    { body: "M5.4 4.5 H18.6 A1.9 1.9 0 0 1 20.5 6.4 V14.6 A1.9 1.9 0 0 1 18.6 16.5 H11 L6.8 20.1 V16.5 H5.4 A1.9 1.9 0 0 1 3.5 14.6 V6.4 A1.9 1.9 0 0 1 5.4 4.5 Z" },
    { line: "M8 9 H16 M8 12.3 H13" },
  ],
  queue: [
    { line: "M9 6.5 H20 M9 12 H20 M9 17.5 H20" },
    { dot: circle(4.7, 6.5, 1.3) + " " + circle(4.7, 12, 1.3) + " " + circle(4.7, 17.5, 1.3) },
  ],
  "mini-player": [{ body: rrect(3, 4.5, 21, 19.5, 2.4) }, { dot: rrect(12.6, 12, 18, 16.8, 1) }],
  volume: [{ body: SPEAKER_CONE }, { line: "M15 9.2 A4 4 0 0 1 15 14.8" }, { line: "M17.8 6.6 A7.6 7.6 0 0 1 17.8 17.4" }],
  "volume-low": [{ body: SPEAKER_CONE }, { line: "M15 9.2 A4 4 0 0 1 15 14.8" }],
  "volume-mute": [{ body: SPEAKER_CONE }, { line: "M15.5 9.5 L20.5 14.5 M20.5 9.5 L15.5 14.5" }],
  playlist: [{ body: circle(8.4, 17.6, 2.9) }, { line: "M11.3 17.6 V4.9 L18.3 3.2 V7.5 L11.3 9.2" }],
  close: [{ line: "M6.5 6.5 L17.5 17.5 M17.5 6.5 L6.5 17.5" }],
  back: [{ line: "M14.5 5.5 L8 12 L14.5 18.5" }],
  clock: [{ body: circle(12, 12, 8.5) }, { line: "M12 7.5 V12 L15 14" }],
  fullscreen: [{ line: "M8.5 3.5 H3.5 V8.5 M15.5 3.5 H20.5 V8.5 M8.5 20.5 H3.5 V15.5 M15.5 20.5 H20.5 V15.5" }],
  spinner: [{ line: "M12 3 A9 9 0 1 1 3 12" }],
  // The pages of Settings.
  "page-general": [{ line: "M4 8 H13 M17 8 H20 M4 16 H7 M11 16 H20" }, { body: circle(15, 8, 2) }, { body: circle(9, 16, 2) }],
  "page-playback": [{ body: "M7.5 6.1 C7.5 5.3 8.4 4.8 9.1 5.3 L18.1 11.2 C18.7 11.6 18.7 12.4 18.1 12.8 L9.1 18.7 C8.4 19.2 7.5 18.7 7.5 17.9 Z" }],
  "page-appearance": [{ body: circle(12, 12, 8.5) }, { fill: "M12 3.5 A8.5 8.5 0 0 1 12 20.5 Z" }],
  "page-shortcuts": [{ body: rrect(3, 6.5, 21, 17.5, 2) }, { line: "M6.5 10.5 H7.5 M9.8 10.5 H10.8 M13.2 10.5 H14.2 M16.5 10.5 H17.5 M8 14 H16" }],
  "page-account": [{ body: circle(12, 8, 3.5) }, { line: "M5 19.5 A7 7 0 0 1 19 19.5" }],
  "page-developer": [{ line: "M9 7.5 L4.5 12 L9 16.5 M15 7.5 L19.5 12 L15 16.5" }],
};

function draw(parts) {
  const out = [];
  const path = (d, attrs) => out.push(`<path d="${d}" ${attrs}/>`);
  const stroke = `fill="none" stroke="#fff" stroke-width="${STROKE}"`;
  for (const p of parts) {
    if (p.tint) path(p.tint, `fill="#fff" fill-opacity="${TINT}"`);
    if (p.body) {
      path(p.cut ? `${p.body} ${p.cut}` : p.body, `fill="#fff" fill-opacity="${TINT}"${p.cut ? ' fill-rule="evenodd"' : ""}`);
      path(p.body, stroke);
      if (p.cut) path(p.cut, stroke);
    }
    if (p.fill) path(p.fill, `fill="#fff"`);
    if (p.dot) path(p.dot, `fill="#fff"`);
    if (p.line) path(p.line, stroke);
  }
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><g stroke-linecap="round" stroke-linejoin="round">${out.join("")}</g></svg>\n`;
}

for (const [name, parts] of Object.entries(ICONS)) {
  writeFileSync(new URL(`${name}.svg`, OUT), draw(parts));
}
console.log(`Wrote ${Object.keys(ICONS).length} icons.`);
