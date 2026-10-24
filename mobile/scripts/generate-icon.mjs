// Deterministic raster counterpart of our code-native SVG mark, no remote assets.
import { writeFile } from "node:fs/promises";
import { deflateSync } from "node:zlib";
const size = 1024;
const paper = [245, 247, 248],
  accent = [59, 98, 121];
const rows = Buffer.alloc((size * 4 + 1) * size);
function ink(x, y) {
  const ring = Math.abs(Math.abs(x) + Math.abs(y) - 250) <= 9;
  let solid = x * x + y * y < 2500;
  for (const [cx, cy] of [
    [0, -250],
    [250, 0],
    [0, 250],
    [-250, 0],
  ]) {
    const u = Math.abs((x - cx + y - cy) / Math.SQRT2),
      v = Math.abs((y - cy - x + cx) / Math.SQRT2);
    if (Math.hypot(Math.max(u - 47, 0), Math.max(v - 47, 0)) < 25) solid = true;
  }
  return solid ? 1 : ring ? 0.3 : 0;
}
for (let y = 0; y < size; y++)
  for (let x = 0; x < size; x++) {
    const coverage =
      [0.25, 0.75].reduce(
        (sum, dx) =>
          sum +
          [0.25, 0.75].reduce(
            (row, dy) => row + ink(x + dx - 512, y + dy - 512),
            0,
          ),
        0,
      ) / 4;
    const i = y * (size * 4 + 1) + 1 + x * 4;
    for (let c = 0; c < 3; c++)
      rows[i + c] = Math.round(paper[c] + (accent[c] - paper[c]) * coverage);
    rows[i + 3] = 255;
  }
function chunk(type, value) {
  const tag = Buffer.from(type),
    data = Buffer.concat([tag, value]);
  let crc = 0xffffffff;
  for (const byte of data) {
    crc ^= byte;
    for (let bit = 0; bit < 8; bit++)
      crc = (crc >>> 1) ^ (crc & 1 ? 0xedb88320 : 0);
  }
  const header = Buffer.alloc(4),
    footer = Buffer.alloc(4);
  header.writeUInt32BE(value.length);
  footer.writeUInt32BE((crc ^ 0xffffffff) >>> 0);
  return Buffer.concat([header, data, footer]);
}
const header = Buffer.alloc(13);
header.writeUInt32BE(size, 0);
header.writeUInt32BE(size, 4);
header[8] = 8;
header[9] = 6;
await writeFile(
  "assets/kordlet-icon.png",
  Buffer.concat([
    Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
    chunk("IHDR", header),
    chunk("IDAT", deflateSync(rows)),
    chunk("IEND", Buffer.alloc(0)),
  ]),
);
