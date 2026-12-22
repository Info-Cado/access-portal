// Review harness for PR 10, round 5 (not part of the PR): bee2302 keeps one
// completed video group pending behind the draw chain. A newer completed group
// for OTHER blocks replaces it, and vstop() of one block drops it whole. The
// dropped group's blocks then keep their previous picture until their next
// frame, or until the server stops the block (STOP_IDLE 400 ms) and repaints it.
// Usage: node group_pending.js <session.html> [replace|vstop|control]
"use strict";
const { spawn } = require("child_process");
const path = require("path");
const mode = process.argv[3] || "replace";
const W = 1280, H = 256;
const drv = spawn("node", [path.join(__dirname, "page_driver.js"), process.argv[2], "0", "1"],
  { stdio: ["pipe", "pipe", "inherit"], env: Object.assign({}, process.env, { DECODE_MS: "150" }) });
let out = "";
drv.stdout.on("data", (d) => { out += d; });
function rec(kind, body) {
  const h = Buffer.alloc(5); h[0] = kind; h.writeUInt32LE(body.length, 1);
  drv.stdin.write(Buffer.concat([h, body]));
}
const u16 = (v) => { const b = Buffer.alloc(2); b.writeUInt16LE(v); return b; };
const u32 = (v) => { const b = Buffer.alloc(4); b.writeUInt32LE(v); return b; };
const raw = (w, h, rgb) => { const px = Buffer.alloc(w * h * 3); for (let i = 0; i < w * h; i++) px.set(rgb, i * 3); return Buffer.concat([u16(w), u16(h), px]); };
function solid(x, y, w, h, rgb) { const d = Buffer.concat([u16(w), u16(h), Buffer.from(rgb)]); return Buffer.concat([u16(x), u16(y), Buffer.from([2]), u32(d.length), d]); }
function png(x, y, w, h, rgb) { const d = raw(w, h, rgb); return Buffer.concat([u16(x), u16(y), Buffer.from([0]), u32(d.length), d]); }
function batch(seq, flags, tiles) { return Buffer.concat([Buffer.from([2]), u32(seq), u16(tiles.length), Buffer.from([flags]), ...tiles]); }
function grouped(b, seq, gid, count, rgb) { const d = raw(256, 256, rgb); return Buffer.concat([Buffer.from([10, b, 0, (seq === 0 ? 1 : 0) | (count << 1)]), u32(seq), u32(gid), u32(d.length), d]); }
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
(async () => {
  rec(6, Buffer.concat([u16(W), u16(H)]));
  rec(1, batch(1, 1, [solid(0, 0, W, H, [255, 255, 255])]));
  await sleep(100);
  for (let b = 0; b < 4; b++) rec(3, Buffer.concat([b, 0, b * 256, 0, 256, 256].map(u16)));
  await sleep(20);
  // keyframes for all four blocks, one group, so every decoder has started
  for (let b = 0; b < 4; b++) rec(4, grouped(b, 0, 1, 4, [255, 255, 255]));
  await sleep(100);
  // a tile batch outside the blocks keeps the draw chain busy (slow image decode)
  rec(1, batch(2, 1, [png(1024, 0, 256, 256, [128, 128, 128])]));
  await sleep(5);
  // group 2: blocks 0 and 1 turn blue (the motion's last frame for them)
  rec(4, grouped(0, 1, 2, 2, [0, 0, 255]));
  rec(4, grouped(1, 1, 2, 2, [0, 0, 255]));
  await sleep(40);
  if (mode === "replace") {
    // group 3: blocks 2 and 3 change, completed while group 2 still waits
    rec(4, grouped(2, 1, 3, 2, [0, 200, 0]));
    rec(4, grouped(3, 1, 3, 2, [0, 200, 0]));
  } else if (mode === "vstop") {
    // block 3 stops (its motion ended) while group 2 still waits
    rec(5, u16(3));
  }
  await sleep(600);
  const truth = Buffer.alloc(W * H * 3, 255);
  for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) {
    const i = (y * W + x) * 3;
    if (x < 512) truth.set([0, 0, 255], i);
    else if (x < 1024 && mode === "replace") truth.set([0, 200, 0], i);
    else if (x >= 1024) truth.set([128, 128, 128], i);
  }
  rec(2, truth);
  await sleep(300);
  drv.stdin.end();
  await sleep(200);
  const sync = out.split("\n").filter(Boolean).map((l) => JSON.parse(l)).find((m) => m.t === "sync");
  const d = sync && sync.diff;
  console.log(`${mode}: ` + (d ? `${d.px} pixels keep an old picture (first at ${d.x},${d.y}: ${d.page}, want ${d.want}), 600 ms after the frame arrived` : "no old pixels"));
  drv.kill();
  process.exit(0);
})();
