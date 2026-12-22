// Review simulation for PR 10 (not part of the PR): runs the page's own tile code
// (copied out of src/session.html at run time) in Node, with a small canvas
// stand-in, and replays batches the real server code produced (trace from
// tiles_sim.rs). Decodes finish after random delays and batches arrive while
// earlier ones are still decoding. At every checkpoint the visible canvas is
// hashed and compared with the expected picture.
// Usage: node page_sim.js <session.html> <trace.bin> [failEvery]
"use strict";
const fs = require("fs");
const crypto = require("crypto");

const html = fs.readFileSync(process.argv[2], "utf8");
const trace = fs.readFileSync(process.argv[3]);
const failEvery = +(process.argv[4] || 0);
function cut(from, to) {
  const a = html.indexOf(from), b = html.indexOf(to, a);
  if (a < 0 || b < 0) throw new Error("marker not found: " + from);
  return html.slice(a, b);
}
const pageCode = cut("  var tileSurf = null, tileCache = {};", "  var VCODEC") +
  cut("  var CELL = 256, cellSeq = {};", "  // When the link drops");

let seed = 1;
function rnd() { seed ^= seed << 13; seed ^= seed >>> 17; seed ^= seed << 5; return (seed >>> 0) / 4294967296; }

// ---- canvas stand-in: RGB pixels, drawImage at integer positions, fillRect ----
function Ctx(c) { this.c = c; this.fillStyle = "rgb(0,0,0)"; }
Ctx.prototype.drawImage = function (src, x, y) {
  const c = this.c, sw = src.width, sh = src.height, sd = src.data || src.ctx.c.data;
  if (src.closed) throw new Error("drawing a closed bitmap");
  for (let r = 0; r < sh; r++) {
    const yy = y + r; if (yy < 0 || yy >= c.height) continue;
    for (let k = 0; k < sw; k++) {
      const xx = x + k; if (xx < 0 || xx >= c.width) continue;
      const s = (r * sw + k) * 3, d = (yy * c.width + xx) * 3;
      c.data[d] = sd[s]; c.data[d + 1] = sd[s + 1]; c.data[d + 2] = sd[s + 2];
    }
  }
};
Ctx.prototype.fillRect = function (x, y, w, h) {
  const m = /rgb\((\d+),(\d+),(\d+)\)/.exec(this.fillStyle), c = this.c;
  for (let r = y; r < Math.min(y + h, c.height); r++)
    for (let k = x; k < Math.min(x + w, c.width); k++) { const d = (r * c.width + k) * 3; c.data[d] = +m[1]; c.data[d + 1] = +m[2]; c.data[d + 2] = +m[3]; }
};
function Canvas() { this._w = 0; this._h = 0; this.data = new Uint8Array(0); this.ctx = new Ctx(this); }
Object.defineProperty(Canvas.prototype, "width", { get() { return this._w; }, set(v) { this._w = v; this.data = new Uint8Array(this._w * this._h * 3); } });
Object.defineProperty(Canvas.prototype, "height", { get() { return this._h; }, set(v) { this._h = v; this.data = new Uint8Array(this._w * this._h * 3); } });
Canvas.prototype.getContext = function () { return this.ctx; };

const canvas = new Canvas();
const env = {
  canvas, ctx: canvas.ctx,
  document: { createElement: () => new Canvas() },
  Blob: function (parts) { this.bytes = Uint8Array.from(parts[0]); },
  createImageBitmap: function (blob) {
    stats.decodes++;
    const fail = failEvery > 0 && stats.decodes % failEvery === 0;
    return new Promise((res, rej) => setTimeout(() => {
      if (fail) { stats.failed++; return rej(new Error("decode failed")); }
      const b = blob.bytes, w = b[0] | b[1] << 8, h = b[2] | b[3] << 8;
      res({ width: w, height: h, data: b.subarray(4), close() { this.closed = true; } });
    }, Math.floor(rnd() * 4)));
  },
  sent: [],
};
const stats = { decodes: 0, failed: 0 };
const factory = new Function("env", `
  var canvas = env.canvas, ctx = env.ctx, document = env.document, Blob = env.Blob, createImageBitmap = env.createImageBitmap;
  var window = {}, bytesIn = 0, draw = Promise.resolve(), gotFrame = true, overlay = { classList: { add() {} } };
  var lat = { decodeMs: 0, batches: 0 }, gstats = { frames: 0 };
  function painted() {}
  function tilePaintedAt() {}
  function send(m) { env.sent.push(m); }
  ${pageCode}
  return {
    onBinary: onBinary,
    // what the page does on {t: "size"}
    size: function (w, h) { draw = draw.then(function () { canvas.width = w; canvas.height = h; tileSurf = null; clearTileCache(); cellSeq = {}; }); },
    idle: function () { return draw; },
  };`);
const page = factory(env);

// The page attaches its .catch later (inside the draw chain), as browsers allow.
process.on("unhandledRejection", () => {});
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
(async function main() {
  let at = 0, part = 0, total = { checks: 0, model: 0, truth: 0, batches: 0 }, ackBad = 0;
  while (at < trace.length) {
    const len = Number(trace.readBigUInt64LE(at)); at += 8;
    const end = at + len;
    part++;
    env.sent = [];
    page.size(700, 520);
    let expectSeq = 1, lastSeq = 0;
    while (at < end) {
      const kind = trace[at], n = trace.readUInt32LE(at + 1), body = trace.subarray(at + 5, at + 5 + n); at += 5 + n;
      if (kind === 1) {
        total.batches++;
        lastSeq = body.readUInt32LE(1);
        const ab = body.buffer.slice(body.byteOffset, body.byteOffset + body.length);
        page.onBinary(ab);
        // batches arrive while earlier ones are still decoding
        if (rnd() < 0.3) await sleep(Math.floor(rnd() * 3));
      } else {
        // the screen is still: wait until the page has handled everything
        for (;;) { await page.idle(); await sleep(6); const p = page.idle(); await p; if (env.sent.filter((m) => m.t === "ack").length >= lastSeq) break; }
        const vis = crypto.createHash("sha256").update(canvas.data).digest();
        total.checks++;
        if (!vis.equals(body.subarray(32, 64))) total.model++;
        if (!vis.equals(body.subarray(0, 32))) total.truth++;
      }
    }
    for (;;) { await page.idle(); await sleep(6); if (env.sent.filter((m) => m.t === "ack").length >= lastSeq) break; }
    const acks = env.sent.filter((m) => m.t === "ack").map((m) => m.n);
    acks.forEach((n, i) => { if (n !== i + 1) ackBad++; });
    console.log(`part ${part}: ${acks.length} batches acked, last ${lastSeq}`);
  }
  console.log(JSON.stringify({ failEvery, decodes: stats.decodes, failedDecodes: stats.failed, ...total, acksOutOfOrder: ackBad }));
  console.log(`checkpoints where the page differs from the protocol model: ${total.model}; differs from the real screen: ${total.truth}`);
})();
