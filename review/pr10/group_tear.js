// Review harness for PR 10, round 4 (not part of the PR): a grouped H.264
// frame for two diagonal video blocks, while a multi-batch tile sweep is not
// presented yet. The page's real code (via page_driver.js) presents the
// bounding box of the group, which also covers the unfinished tiles.
// Usage: node group_tear.js <session.html> [control]   (control: no video frame)
"use strict";
const { spawn } = require("child_process");
const path = require("path");
const W = 1024, H = 1024;
const drv = spawn("node", [path.join(__dirname, "page_driver.js"), process.argv[2], "0", "1"], { stdio: ["pipe", "pipe", "inherit"] });
let out = "";
drv.stdout.on("data", (d) => { out += d; });
function rec(kind, body) {
  const h = Buffer.alloc(5); h[0] = kind; h.writeUInt32LE(body.length, 1);
  drv.stdin.write(Buffer.concat([h, body]));
}
const u16 = (v) => { const b = Buffer.alloc(2); b.writeUInt16LE(v); return b; };
const u32 = (v) => { const b = Buffer.alloc(4); b.writeUInt32LE(v); return b; };
function solid(x, y, w, h, rgb) {
  const data = Buffer.concat([u16(w), u16(h), Buffer.from(rgb)]);
  return Buffer.concat([u16(x), u16(y), Buffer.from([2]), u32(data.length), data]);
}
function batch(seq, flags, tiles) {
  return Buffer.concat([Buffer.from([2]), u32(seq), u16(tiles.length), Buffer.from([flags]), ...tiles]);
}
function raw(w, h, rgb) {
  const px = Buffer.alloc(w * h * 3);
  for (let i = 0; i < w * h; i++) px.set(rgb, i * 3);
  return Buffer.concat([u16(w), u16(h), px]);
}
function grouped(b, gid, count, rgb) {
  const data = raw(512, 512, rgb);
  return Buffer.concat([Buffer.from([10, b, 0, 1 | (count << 1)]), u32(0), u32(gid), u32(data.length), data]);
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
(async () => {
  rec(6, Buffer.concat([u16(W), u16(H)]));
  // 1. whole screen white, presented
  rec(1, batch(1, 1, [solid(0, 0, 1024, 1024, [255, 255, 255])]));
  await sleep(100);
  // 2. two video blocks on a diagonal
  rec(3, Buffer.concat([0, 0, 0, 0, 512, 512].map(u16)));
  rec(3, Buffer.concat([1, 0, 512, 512, 512, 512].map(u16)));
  await sleep(20);
  // 3. first batch of a two-batch tile sweep: not to be shown yet (no PRESENT)
  rec(1, batch(2, 0, [solid(512, 0, 256, 256, [200, 0, 0])]));
  await sleep(50);
  // 4. one grouped video frame for both blocks
  const control = process.argv[3] === "control";
  if (!control) {
    rec(4, grouped(0, 7, 2, [0, 0, 255]));
    rec(4, grouped(1, 7, 2, [0, 0, 255]));
  }
  await sleep(200);
  // expected on screen: white, blue in the two blocks, and NOT the red of the unfinished sweep
  const truth = Buffer.alloc(W * H * 3, 255);
  for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) {
    if (!control && ((x < 512 && y < 512) || (x >= 512 && y >= 512))) truth.set([0, 0, 255], (y * W + x) * 3);
  }
  rec(2, truth);
  await sleep(500);
  drv.stdin.end();
  await sleep(200);
  const sync = out.split("\n").filter(Boolean).map((l) => JSON.parse(l)).find((m) => m.t === "sync");
  const d = sync && sync.diff;
  console.log(d ? `group tear: ${d.px} pixels of an unpresented tile batch shown (first at ${d.x},${d.y}: ${d.page}, want ${d.want})` : "group tear: none");
  drv.kill();
  process.exit(d ? 1 : 0);
})();
