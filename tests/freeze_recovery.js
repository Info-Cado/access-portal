#!/usr/bin/env node
// Permanent test for tile freeze recovery in src/session.html:
// 1. After a decode failure (bad: 1), normal batches still in flight on a slow
//    link do NOT trigger repeated bad: 1 storms, and the page recovers cleanly
//    once the server's repair batch arrives.
// 2. When ZERO batches arrive after bad: 1, the silence timer retries bad: 1
//    with backoff and stops cleanly once repaired.
// 3. A synchronous main-thread freeze during continuous drag (default 500 ms,
//    or FREEZE_MS=15000 for the full 15 s proof) recovers and paints the newest
//    frame within 2 s of unblocking.
"use strict";
const assert = require("assert");
const fs = require("fs");
const path = require("path");

const htmlPath = process.argv[2] || path.join(__dirname, "..", "src", "session.html");
const html = fs.readFileSync(htmlPath, "utf8");

function cut(from, to) {
  const a = html.indexOf(from);
  const b = html.indexOf(to, a);
  if (a < 0 || b < 0) throw new Error("marker not found: " + from);
  return html.slice(a, b);
}

const pageCode =
  cut("  var tileSurf = null", "  // ---- Windows' graphics pipeline") +
  cut("  var CELL = 256, cellSeq = {};", "  // When the link drops");

function Ctx(c) { this.c = c; this.fillStyle = "rgb(0,0,0)"; }
Ctx.prototype.drawImage = function (src, a, b, cw, ch, dx, dy) {
  if (src.closed) throw new Error("drawing a closed bitmap");
  const c = this.c, sw = src.width, sd = src.data || src.ctx.c.data;
  let sx = 0, sy = 0, w = src.width, h = src.height, x = a, y = b;
  if (dx !== undefined) { sx = a; sy = b; w = cw; h = ch; x = dx; y = dy; }
  const snap = sd === c.data ? Uint8Array.from(sd) : sd;
  for (let r = 0; r < h; r++) {
    const yy = y + r, ys = sy + r;
    if (yy < 0 || yy >= c.height || ys < 0 || ys >= src.height) continue;
    for (let k = 0; k < w; k++) {
      const xx = x + k, xs = sx + k;
      if (xx < 0 || xx >= c.width || xs < 0 || xs >= sw) continue;
      const s = (ys * sw + xs) * 3, d = (yy * c.width + xx) * 3;
      c.data[d] = snap[s]; c.data[d + 1] = snap[s + 1]; c.data[d + 2] = snap[s + 2];
    }
  }
};
Ctx.prototype.fillRect = function (x, y, w, h) {
  const m = /rgb\((\d+),(\d+),(\d+)\)/.exec(this.fillStyle), c = this.c;
  for (let r = Math.max(0, y); r < Math.min(y + h, c.height); r++) {
    for (let k = Math.max(0, x); k < Math.min(x + w, c.width); k++) {
      const d = (r * c.width + k) * 3;
      c.data[d] = +m[1]; c.data[d + 1] = +m[2]; c.data[d + 2] = +m[3];
    }
  }
};
function Canvas() { this._w = 0; this._h = 0; this.data = new Uint8Array(0); this.ctx = new Ctx(this); this.style = {}; }
Object.defineProperty(Canvas.prototype, "width", { get() { return this._w; }, set(v) { this._w = v; this.data = new Uint8Array(this._w * this._h * 3); } });
Object.defineProperty(Canvas.prototype, "height", { get() { return this._h; }, set(v) { this._h = v; this.data = new Uint8Array(this._w * this._h * 3); } });
Canvas.prototype.getContext = function () { return this.ctx; };
Canvas.prototype.focus = function () {};

function makeEnv() {
  const canvas = new Canvas();
  canvas.width = 64;
  canvas.height = 64;
  const acks = [];
  let paints = 0;
  let failNextDecode = false;
  const env = {
    canvas, ctx: canvas.ctx,
    document: { createElement: () => new Canvas() },
    Blob: function (parts) { this.bytes = Uint8Array.from(parts[0]); },
    createImageBitmap: function (blob) {
      return new Promise((res, rej) => setTimeout(() => {
        if (failNextDecode) { failNextDecode = false; return rej(new Error("forced decode failure")); }
        const b = blob.bytes;
        const w = b[0] | (b[1] << 8), h = b[2] | (b[3] << 8);
        res({ width: w, height: h, data: b.subarray(4), close() { this.closed = true; } });
      }, 2));
    },
    VideoDecoder: undefined,
    EncodedVideoChunk: undefined,
    performance: { now: () => Number(process.hrtime.bigint() / 1000000n) },
    setTimeout, clearTimeout, Promise, DataView, Uint8Array, Array, Object, Math, Number,
    overlay: { classList: { add() {} } },
    gotFrame: true,
    closed: false,
    link: { kind: "ws" },
    bytesIn: 0,
    draw: Promise.resolve(),
    sound() {},
    lat: { decodeMs: 0, batches: 0 },
    gstats: { frames: 0 },
    painted() { paints++; },
    send(m) { acks.push({ ts: Date.now(), m }); },
    window: {},
    console,
  };
  const page = new Function("env", `with(env){\n${pageCode}\nreturn { onBinary, draw: () => draw, state: () => ({ tileDamaged, tileRepairSent, tilePresented, hasTimer: tileRepairTimer !== null }) };\n}`)(env);
  return { canvas, acks, getPaints: () => paints, setFailNext: (v) => { failNextDecode = v; }, page };
}

function makeBatch(seq, color, flags = 1, fmt = 0) {
  const payload = Buffer.alloc(4 + 64 * 64 * 3);
  payload.writeUInt16LE(64, 0); payload.writeUInt16LE(64, 2);
  payload.fill(color, 4);
  const buf = Buffer.alloc(8 + 9 + payload.length);
  buf[0] = 2;
  buf.writeUInt32LE(seq, 1);
  buf.writeUInt16LE(1, 5);
  buf[7] = flags;
  buf.writeUInt16LE(0, 8);
  buf.writeUInt16LE(0, 10);
  buf[12] = fmt;
  buf.writeUInt32LE(payload.length, 13);
  payload.copy(buf, 17);
  return buf.buffer.slice(buf.byteOffset, buf.byteOffset + buf.byteLength);
}

(async () => {
  // Test 1: Pre-repair batches arriving after bad:1 do NOT trigger a bad:1 storm.
  {
    const c = makeEnv();
    c.page.onBinary(makeBatch(1, 10, 1, 0));
    await c.page.draw();
    assert.strictEqual(c.canvas.data[0], 10);

    c.setFailNext(true);
    c.page.onBinary(makeBatch(2, 20, 1, 0));
    await c.page.draw();
    assert.strictEqual(c.page.state().tileDamaged, true);
    assert.strictEqual(c.acks.filter(a => a.m.bad).length, 1);

    // Subsequent pre-repair batches arrive over ~1.4 s while the repair batch is in flight.
    for (let s = 3; s <= 9; s++) {
      await new Promise(r => setTimeout(r, 200));
      c.page.onBinary(makeBatch(s, s * 10, 1, 0));
      await c.page.draw();
    }
    const badCount = c.acks.filter(a => a.m.bad).length;
    assert.strictEqual(badCount, 1, `expected exactly 1 bad:1 while batches keep arriving, got ${badCount}`);
    assert.strictEqual(c.page.state().hasTimer, false);

    // Repair batch arrives (BATCH_FLAG_PRESENT | BATCH_FLAG_REPAIR = 3).
    c.page.onBinary(makeBatch(10, 222, 3, 0));
    await c.page.draw();
    assert.strictEqual(c.page.state().tileDamaged, false);
    assert.strictEqual(c.page.state().hasTimer, false);
    assert.strictEqual(c.canvas.data[0], 222);
    console.log(`PASS test1_no_repair_storm_while_batches_flow (bad_acks=${badCount}, px0=222)`);
  }

  // Test 2: Missed bad:1 ack when screen goes completely still retries via timer.
  {
    const c = makeEnv();
    c.page.onBinary(makeBatch(1, 30, 1, 0));
    await c.page.draw();
    c.setFailNext(true);
    c.page.onBinary(makeBatch(2, 40, 1, 0));
    await c.page.draw();
    assert.strictEqual(c.acks.filter(a => a.m.bad).length, 1);

    // Wait 1.4 s with ZERO incoming batches -> timer must re-send bad:1.
    await new Promise(r => setTimeout(r, 1400));
    const retries = c.acks.filter(a => a.m.bad).length;
    assert(retries >= 2, `expected timer bad:1 retry when still, got ${retries}`);

    c.page.onBinary(makeBatch(3, 199, 3, 0));
    await c.page.draw();
    assert.strictEqual(c.page.state().tileDamaged, false);
    assert.strictEqual(c.page.state().hasTimer, false);
    assert.strictEqual(c.canvas.data[0], 199);
    console.log(`PASS test2_missed_repair_still_timer (bad_acks=${retries}, px0=199)`);
  }

  // Test 3: Synchronous main-thread freeze during drag recovers within 2 s.
  {
    const freezeMs = Number(process.env.FREEZE_MS || 500);
    const c = makeEnv();
    c.page.onBinary(makeBatch(1, 50, 1, 0));
    await c.page.draw();
    assert.strictEqual(c.canvas.data[0], 50);

    // Queue a burst of in-flight drag frames, then block JS main thread synchronously.
    for (let s = 2; s <= 5; s++) {
      c.page.onBinary(makeBatch(s, 50 + s * 10, 1, 0));
    }
    const blockStart = Date.now();
    while (Date.now() - blockStart < freezeMs) {
      // Intentional synchronous busy-wait simulating a frozen browser tab.
    }
    const unblockedAt = Date.now();
    // Server's StallWatchdog repair arrives right after unblock.
    c.page.onBinary(makeBatch(6, 240, 3, 0));
    await c.page.draw();
    const recoverMs = Date.now() - unblockedAt;
    assert.strictEqual(c.canvas.data[0], 240);
    assert(recoverMs < 2000, `recovery took ${recoverMs} ms (>= 2000 ms)`);
    console.log(`PASS test3_blocked_main_thread (freeze_ms=${freezeMs}, recover_ms=${recoverMs}, px0=240)`);
  }
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
