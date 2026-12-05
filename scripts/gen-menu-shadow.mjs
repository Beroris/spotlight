// Makes assets/menu-shadow.png: the soft shadow around a popup menu, drawn as a nine-slice
// image. Run with `node scripts/gen-menu-shadow.mjs`.
//
// The shadow is hollow: clear wherever the menu itself sits. The menus are see-through, so a
// shadow under them would darken the art that shows through. Its colour is baked in, black,
// as Slint's `colorize` leaves holes in what it makes on some graphics drivers.
//
// Layout, in image pixels, which Slint draws at one logical pixel each: the menu's rounded box
// is at x 20..46, y 16..42 with a 12px radius, and the shadow's box is the same box 4px lower.
// The menu places the image 20px left of itself and 16px above, 40px wider and taller, and
// slices it 28 32 36 32 (top right bottom left), so only straight parts get stretched.
import { deflateSync, crc32 } from "node:zlib";
import { writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const W = 66;
const H = 66;
const RADIUS = 12;
const MENU = { x0: 20, y0: 16, x1: 46, y1: 42 };
const SHADOW = { x0: 20, y0: 20, x1: 46, y1: 46 };
// How quickly the shadow fades out (a Gaussian's sigma, in pixels).
const SOFTNESS = 6.5;
// The menu draws the image at 35% opacity on top of this.
const PEAK = 1.0;
const SUBSAMPLES = 4;

// Signed distance from a point to a rounded box: negative inside.
function distance(px, py, box) {
  const cx = (box.x0 + box.x1) / 2;
  const cy = (box.y0 + box.y1) / 2;
  const qx = Math.abs(px - cx) - ((box.x1 - box.x0) / 2 - RADIUS);
  const qy = Math.abs(py - cy) - ((box.y1 - box.y0) / 2 - RADIUS);
  const outside = Math.hypot(Math.max(qx, 0), Math.max(qy, 0));
  return outside + Math.min(Math.max(qx, qy), 0) - RADIUS;
}

// The complementary error function, to within 1.2e-7 (Numerical Recipes' erfcc).
function erfc(x) {
  const z = Math.abs(x);
  const t = 1 / (1 + 0.5 * z);
  const r = t * Math.exp(-z * z - 1.26551223 + t * (1.00002368 + t * (0.37409196 + t * (0.09678418
    + t * (-0.18628806 + t * (0.27886807 + t * (-1.13520398 + t * (1.48851587
    + t * (-0.82215223 + t * 0.17087277)))))))));
  return x >= 0 ? r : 2 - r;
}

// A box blurred by a Gaussian is about half dark at its edge, fading out beyond it.
const shade = (d) => PEAK * 0.5 * erfc(d / (SOFTNESS * Math.SQRT2));

const rows = [];
for (let y = 0; y < H; y++) {
  const row = Buffer.alloc(1 + W * 4); // filter byte 0, then RGBA
  for (let x = 0; x < W; x++) {
    let alpha = 0;
    for (let sy = 0; sy < SUBSAMPLES; sy++) {
      for (let sx = 0; sx < SUBSAMPLES; sx++) {
        const px = x + (sx + 0.5) / SUBSAMPLES;
        const py = y + (sy + 0.5) / SUBSAMPLES;
        if (distance(px, py, MENU) >= 0) alpha += shade(distance(px, py, SHADOW));
      }
    }
    alpha /= SUBSAMPLES * SUBSAMPLES;
    row[1 + x * 4 + 3] = Math.round(Math.min(1, alpha) * 255);
  }
  rows.push(row);
}

function chunk(type, data) {
  const head = Buffer.alloc(8);
  head.writeUInt32BE(data.length, 0);
  head.write(type, 4, "ascii");
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(Buffer.concat([head.subarray(4), data])) >>> 0, 0);
  return Buffer.concat([head, data, crc]);
}

const ihdr = Buffer.alloc(13);
ihdr.writeUInt32BE(W, 0);
ihdr.writeUInt32BE(H, 4);
ihdr[8] = 8; // bit depth
ihdr[9] = 6; // RGBA
const png = Buffer.concat([
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
  chunk("IHDR", ihdr),
  chunk("IDAT", deflateSync(Buffer.concat(rows), { level: 9 })),
  chunk("IEND", Buffer.alloc(0)),
]);
const out = fileURLToPath(new URL("../assets/menu-shadow.png", import.meta.url));
writeFileSync(out, png);
console.log(`wrote ${out} (${png.length} bytes)`);
