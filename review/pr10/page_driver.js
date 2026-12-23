// Review harness for PR 10 (not part of the PR): the page's own tile and motion
// code, cut out of src/session.html at run time, driven over stdin/stdout by
// tiles_sim2.rs so the server reacts to the page's real acknowledgements
// (including "bad" repair requests).
// Usage: node page_driver.js <session.html> <failEvery> <seed>
// stdin records: [kind u8][len u32 LE][payload]
//   1 tile batch (images as raw [w u16][h u16][rgb]), 2 sync, 3 vstart (6 x u16:
//   b, g, x, y, w, h), 4 video packet (page format, payload raw RGB), 5 vstop (u16 b),
//   6 size (u16 w, u16 h)
// stdout: one JSON per line: page messages ({"t":"ack",...}) and {"t":"sync",...}.
"use strict";
const fs = require("fs");
const crypto = require("crypto");
const html = fs.readFileSync(process.argv[2], "utf8");
const WATCH = process.env.WATCH ? process.env.WATCH.split(",").map(Number) : null;
const WATCH2 = false;
// extra image decode time (ms), to keep the page's draw chain busy
const DECODE_MS = +(process.env.DECODE_MS || 0);
const failEvery = +(process.argv[3] || 0);
let seed = +(process.argv[4] || 1) >>> 0 || 1;
function rnd() { seed ^= seed << 13; seed >>>= 0; seed ^= seed >>> 17; seed ^= seed << 5; seed >>>= 0; return seed / 4294967296; }
function cut(from, to) {
  const a = html.indexOf(from), b = html.indexOf(to, a);
  if (a < 0 || b < 0) throw new Error("marker not found: " + from);
  return html.slice(a, b);
}
const pageCode = cut("  var tileSurf = null", "  // ---- Windows' graphics pipeline") +
  cut("  var CELL = 256, cellSeq = {};", "  // When the link drops");

// ---- canvas stand-in (RGB, integer positions, 9-argument drawImage, fillRect) ----
function Ctx(c) { this.c = c; this.fillStyle = "rgb(0,0,0)"; }
Ctx.prototype.drawImage = function (src, a, b, cw, ch, dx, dy, dw, dh) {
  if (src.closed) throw new Error("drawing a closed bitmap");
  const c = this.c, sw = src.width, sd = src.data || src.ctx.c.data;
  let sx = 0, sy = 0, w = src.width, h = src.height, x = a, y = b;
  if (dx !== undefined) { sx = a; sy = b; w = cw; h = ch; x = dx; y = dy; if (dw !== w || dh !== h) throw new Error("scaled draw"); }
  // Same-canvas copies behave as if the source was copied first (canvas spec).
  const snap = sd === c.data ? Uint8Array.from(sd) : sd;
  if (WATCH && c !== canvas && !(sd === c.data) && !src.ctx && !src.video && sw >= 64 && WATCH2) {
    // log tile writes in the watched tile column for context
  }
  if (WATCH && c !== canvas && WATCH[0] >= x && WATCH[0] < x + w && WATCH[1] >= y && WATCH[1] < y + h) {
    const s = ((WATCH[1] - y + sy) * sw + (WATCH[0] - x + sx)) * 3;
    process.stderr.write("watch " + Date.now() % 100000 + " " + (src.video ? "VIDEO" : sd === c.data ? "COPY-same" : src.ctx ? "COPY-via-tmp/surf" : "TILE") +
      " dst " + [x, y, w, h] + " src " + [sx, sy] + " from " + (sx + WATCH[0] - x) + "," + (sy + WATCH[1] - y) + " val " + [snap[s], snap[s + 1], snap[s + 2]] + "\n");
  }
  const srcWho = src.ctx ? (sd === c.data ? Int32Array.from(src.ctx.c.who) : src.ctx.c.who) : null;
  const label = src.video ? -(1000000 + (src.block || 0) * 1000 + ((curVideoSeq.get(src) || 0) % 1000)) : (src.batch || curBatch);
  for (let r = 0; r < h; r++) {
    const yy = y + r, ys = sy + r; if (yy < 0 || yy >= c.height || ys < 0 || ys >= src.height) continue;
    for (let k = 0; k < w; k++) {
      const xx = x + k, xs = sx + k; if (xx < 0 || xx >= c.width || xs < 0 || xs >= sw) continue;
      const s = (ys * sw + xs) * 3, d = (yy * c.width + xx) * 3;
      c.data[d] = snap[s]; c.data[d + 1] = snap[s + 1]; c.data[d + 2] = snap[s + 2];
      c.who[yy * c.width + xx] = srcWho ? srcWho[ys * sw + xs] : label;
    }
  }
};
Ctx.prototype.fillRect = function (x, y, w, h) {
  const m = /rgb\((\d+),(\d+),(\d+)\)/.exec(this.fillStyle), c = this.c;
  for (let r = Math.max(0, y); r < Math.min(y + h, c.height); r++)
    for (let k = Math.max(0, x); k < Math.min(x + w, c.width); k++) { const d = (r * c.width + k) * 3; c.data[d] = +m[1]; c.data[d + 1] = +m[2]; c.data[d + 2] = +m[3]; c.who[r * c.width + k] = curBatch; }
};
function Canvas() { this._w = 0; this._h = 0; this.data = new Uint8Array(0); this.who = new Int32Array(0); this.ctx = new Ctx(this); this.style = {}; }
Object.defineProperty(Canvas.prototype, "width", { get() { return this._w; }, set(v) { this._w = v; this.data = new Uint8Array(this._w * this._h * 3); this.who = new Int32Array(this._w * this._h); } });
Object.defineProperty(Canvas.prototype, "height", { get() { return this._h; }, set(v) { this._h = v; this.data = new Uint8Array(this._w * this._h * 3); this.who = new Int32Array(this._w * this._h); } });
let curBatch = 0;
const curVideoSeq = new WeakMap();
const events = [];
function ev(s) { events.push(Date.now() % 100000 + " " + s); if (events.length > 60) events.shift(); }
Canvas.prototype.getContext = function () { return this.ctx; };
Canvas.prototype.focus = function () {};

function rawImage(bytes) {
  const w = bytes[0] | bytes[1] << 8, h = bytes[2] | bytes[3] << 8;
  return { width: w, height: h, data: bytes.subarray(4), close() { this.closed = true; } };
}
const stats = { decodes: 0, failed: 0 };
let lastBlock = -1;
const canvas = new Canvas();
const env = {
  canvas, ctx: canvas.ctx,
  document: { createElement: () => new Canvas() },
  Blob: function (parts) { this.bytes = Uint8Array.from(parts[0]); },
  createImageBitmap: function (blob) {
    stats.decodes++;
    const tag = curBatch;
    const fail = failEvery > 0 && rnd() < 1 / failEvery;
    return new Promise((res, rej) => setTimeout(() => {
      if (fail) { stats.failed++; return rej(new Error("decode failed")); }
      const im = rawImage(blob.bytes); im.batch = tag; res(im);
    }, Math.floor(rnd() * 4) + DECODE_MS));
  },
  VideoDecoder: function (o) {
    this.state = "configured"; this.block = lastBlock;
    this.configure = function () {};
    this.close = function () { this.state = "closed"; };
    const self = this;
    let q = Promise.resolve();   // real decoders output in decode order
    this.decode = function (chunk) {
      const vseq = chunk.timestamp / 33000, blk = self.block;
      q = q.then(() => sleep(Math.floor(rnd() * 6))).then(() => { if (self.state !== "closed") { const f = rawImage(chunk.data); f.video = true; f.block = blk; curVideoSeq.set(f, vseq); ev("video out block " + blk + " seq " + vseq); o.output(f); } });
    };
  },
  EncodedVideoChunk: function (o) { this.type = o.type; this.data = o.data; this.timestamp = o.timestamp; },
  requestAnimationFrame: (f) => setTimeout(f, 1 + Math.floor(rnd() * 8)),
  out: (m) => process.stdout.write(JSON.stringify(m) + "\n"),
};
process.on("unhandledRejection", () => {});
const factory = new Function("env", `
  var canvas = env.canvas, ctx = env.ctx, document = env.document, Blob = env.Blob, createImageBitmap = env.createImageBitmap;
  var VideoDecoder = env.VideoDecoder, EncodedVideoChunk = env.EncodedVideoChunk, requestAnimationFrame = env.requestAnimationFrame;
  var rtt = null, window = {}, bytesIn = 0, draw = Promise.resolve(), gotFrame = true, retries = 0, overlay = { classList: { add() {} } };
  var lat = { decodeMs: 0, batches: 0 }, gstats = { frames: 0 };
  function painted() {}
  function send(m) { env.out(m); }
  ${pageCode}
  return {
    onBinary: onBinary, vstart: vstart, vstop: vstop,
    size: function (w, h) { draw = draw.then(function () { canvas.width = w; canvas.height = h; tileSurf = null; copySurf = null; tileDamaged = false; tileRepairSent = false; tilePresented = false; clearTileCache(); cellSeq = {}; }); },
    idle: function () { return draw; },
    decoders: function () { return window.__video ? window.__video() : Object.keys(decoders).map(function (b) { return { b: +b }; }); },
    surf: function () { return tileSurf ? tileSurf.canvas.data : new Uint8Array(0); },
  };`);
const page = factory(env);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const vstats = { packets: 0, orphan: 0 };
let buf = Buffer.alloc(0), queue = Promise.resolve();
process.stdin.on("data", (d) => {
  buf = Buffer.concat([buf, d]);
  while (buf.length >= 5) {
    const n = buf.readUInt32LE(1);
    if (buf.length < 5 + n) break;
    const kind = buf[0], body = Buffer.from(buf.subarray(5, 5 + n));
    buf = buf.subarray(5 + n);
    handle(kind, body);
  }
});
process.stdin.on("end", () => { queue.then(() => { env.out({ t: "end", stats }); process.exit(0); }); });
function ab(b) { return b.buffer.slice(b.byteOffset, b.byteOffset + b.length); }
function handle(kind, body) {
  if (kind === 4) {
    vstats.packets++;
    if (!page.decoders().some((d) => d.b === body[1])) vstats.orphan++;
  }
  if (kind === 1) { const sq = body.readUInt32LE(1); ev("batch in " + sq + " flags " + body[7]); curBatch = sq; page.onBinary(ab(body)); return; }
  if (kind === 4) { ev("vpkt block " + body[1] + " seq " + body.readUInt32LE(4)); page.onBinary(ab(body)); return; }
  if (kind === 3) { const u = (i) => body.readUInt16LE(i * 2); ev("vstart " + u(0) + " at " + u(2) + "," + u(3)); lastBlock = u(0); page.vstart(u(0), u(1), u(2), u(3), u(4), u(5)); return; }
  if (kind === 5) { ev("vstop " + body.readUInt16LE(0)); page.vstop(body.readUInt16LE(0)); return; }
  if (kind === 6) { page.size(body.readUInt16LE(0), body.readUInt16LE(2)); return; }
  if (kind === 2) {
    queue = queue.then(async () => {
      for (let i = 0; i < 3; i++) { await page.idle(); await sleep(12); }
      let diff = null;
      if (body.length === canvas.data.length) {
        const sd = page.surf();
        let n = 0, first = -1, ns = 0;
        for (let i = 0; i < body.length; i += 3) {
          if (body[i] !== canvas.data[i] || body[i + 1] !== canvas.data[i + 1] || body[i + 2] !== canvas.data[i + 2]) { n++; if (first < 0) first = i / 3; }
          if (sd.length && (body[i] !== sd[i] || body[i + 1] !== sd[i + 1] || body[i + 2] !== sd[i + 2])) ns++;
        }
        if (n) diff = { px: n, surfPx: ns, x: first % canvas.width, y: Math.floor(first / canvas.width), who: canvas.who[first], events: events.slice(-40),
          page: Array.from(canvas.data.subarray(first * 3, first * 3 + 3)), want: Array.from(body.subarray(first * 3, first * 3 + 3)) };
      }
      process.stderr.write("video packets " + vstats.packets + " dropped (no decoder on the page while the server streams) " + vstats.orphan + "\n");
      env.out({
        t: "sync", diff,
        vis: crypto.createHash("sha256").update(canvas.data).digest("hex"),
        surf: crypto.createHash("sha256").update(page.surf()).digest("hex"),
      });
    });
  }
}
