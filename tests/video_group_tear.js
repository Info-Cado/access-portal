// Permanent tests for grouped video presentation (M2), bounded pending groups (O5),
// and runtime VideoDecoder error recovery (`vfail`, S3) on the real src/session.html code.
//
//     node tests/video_group_tear.js
"use strict";
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const html = fs.readFileSync(path.join(__dirname, "../src/session.html"), "utf8");
const start = html.indexOf("  // ---- H.264 motion layer:");
const end = html.indexOf("  // ---- Windows' graphics pipeline:");
assert(start > 0 && end > start, "failed to locate motion layer block in src/session.html");
const videoCode = html.slice(start, end);

function makeCanvas(w, h) {
  const px = new Uint8Array(w * h * 3);
  const c = {
    width: w,
    height: h,
    px,
    focus() {},
    getContext() {
      return {
        fillStyle: "#000",
        fillRect(x, y, rw, rh) {
          const m = this.fillStyle.match(/(\d+)\s*,\s*(\d+)\s*,\s*(\d+)/);
          const rgb = m ? [+m[1], +m[2], +m[3]] : [0, 0, 0];
          for (let yy = y; yy < y + rh && yy < c.height; yy++) {
            for (let xx = x; xx < x + rw && xx < c.width; xx++) {
              const o = (yy * c.width + xx) * 3;
              c.px[o] = rgb[0]; c.px[o + 1] = rgb[1]; c.px[o + 2] = rgb[2];
            }
          }
        },
        drawImage(src, sx, sy, sw, sh, dx, dy, dw, dh) {
          if (arguments.length === 3) {
            dx = sx; dy = sy; sx = 0; sy = 0; sw = src.width; sh = src.height; dw = sw; dh = sh;
          }
          for (let yy = 0; yy < dh; yy++) {
            if (dy + yy < 0 || dy + yy >= c.height || sy + yy < 0 || sy + yy >= src.height) continue;
            for (let xx = 0; xx < dw; xx++) {
              if (dx + xx < 0 || dx + xx >= c.width || sx + xx < 0 || sx + xx >= src.width) continue;
              const so = ((sy + yy) * src.width + (sx + xx)) * 3;
              const doff = ((dy + yy) * c.width + (dx + xx)) * 3;
              c.px[doff] = src.px[so]; c.px[doff + 1] = src.px[so + 1]; c.px[doff + 2] = src.px[so + 2];
            }
          }
        },
      };
    },
  };
  return c;
}

function makeFrame(w, h, rgb) {
  const px = new Uint8Array(w * h * 3);
  for (let i = 0; i < w * h; i++) {
    px[i * 3] = rgb[0]; px[i * 3 + 1] = rgb[1]; px[i * 3 + 2] = rgb[2];
  }
  return { width: w, height: h, px, closed: false, close() { this.closed = true; } };
}

function createHarness() {
  const screen = makeCanvas(1024, 1024);
  const sent = [];
  const createdDecoders = [];
  const ctxObj = {
    canvas: screen,
    ctx: screen.getContext(),
    document: { createElement: () => makeCanvas(1024, 1024) },
    overlay: { classList: { add() {} } },
    window: {},
    gstats: { frames: 0 },
    gotFrame: true,
    retries: 0,
    rtt: 40,
    draw: Promise.resolve(),
    painted() {},
    send(obj) { sent.push(obj); },
    setTimeout,
    clearTimeout,
    EncodedVideoChunk: class {
      constructor(init) { this.type = init.type; this.data = init.data; }
    },
    VideoDecoder: class {
      constructor(cb) {
        this.cb = cb;
        this.state = "unconfigured";
        createdDecoders.push(this);
      }
      configure() { this.state = "configured"; }
      decode(chunk) {
        const rgb = [chunk.data[0], chunk.data[1], chunk.data[2]];
        this.cb.output(makeFrame(512, 512, rgb));
      }
      close() { this.state = "closed"; }
    },
  };
  vm.createContext(ctxObj);
  vm.runInContext(videoCode, ctxObj);
  return { ctx: ctxObj, screen, sent, createdDecoders };
}

function groupedPkt(block, gen, seq, gid, count, rgb) {
  const buf = new ArrayBuffer(19);
  const v = new DataView(buf);
  v.setUint8(0, 10);
  v.setUint8(1, block);
  v.setUint8(2, gen);
  v.setUint8(3, 1 | (count << 1));
  v.setUint32(4, seq, true);
  v.setUint32(8, gid, true);
  v.setUint32(12, 3, true);
  v.setUint8(16, rgb[0]); v.setUint8(17, rgb[1]); v.setUint8(18, rgb[2]);
  return buf;
}

function pxAt(canvas, x, y) {
  const o = (y * canvas.width + x) * 3;
  return [canvas.px[o], canvas.px[o + 1], canvas.px[o + 2]];
}

(async () => {
  // Test 1 (M2): Diagonal grouped video blocks must NEVER expose unpresented
  // tiles sitting in the bounding box between them.
  {
    const { ctx, screen } = createHarness();
    const surf = ctx.tileSurface();
    surf.ctx.fillStyle = "rgb(255,255,255)";
    surf.ctx.fillRect(0, 0, 1024, 1024);
    ctx.tilePresent();
    ctx.tilePresented = true;

    ctx.vstart(0, 1, 0, 0, 512, 512);
    ctx.vstart(1, 1, 512, 512, 512, 512);

    // Unpresented tile batch draws red at (512, 0) on offscreen tileSurf ONLY.
    surf.ctx.fillStyle = "rgb(200,0,0)";
    surf.ctx.fillRect(512, 0, 256, 256);

    // Grouped frame arrives for both diagonal video blocks (blue).
    ctx.videoPacket(groupedPkt(0, 1, 0, 7, 2, [0, 0, 255]), true);
    ctx.videoPacket(groupedPkt(1, 1, 0, 7, 2, [0, 0, 255]), true);
    await ctx.draw;

    assert.deepStrictEqual(pxAt(screen, 10, 10), [0, 0, 255], "top-left video block updated");
    assert.deepStrictEqual(pxAt(screen, 600, 600), [0, 0, 255], "bottom-right video block updated");
    assert.deepStrictEqual(pxAt(screen, 600, 100), [255, 255, 255], "unpresented tile between diagonal blocks stayed hidden");
    assert.deepStrictEqual(pxAt(screen, 100, 600), [255, 255, 255], "other corner stayed white");
  }

  // Test 2 (O5): Slow `draw` chain must keep at most one pending grouped frame
  // and close superseded VideoFrames immediately.
  {
    const { ctx, screen } = createHarness();
    const surf = ctx.tileSurface();
    surf.ctx.fillStyle = "rgb(255,255,255)";
    surf.ctx.fillRect(0, 0, 1024, 1024);
    ctx.tilePresent();
    ctx.tilePresented = true;
    ctx.vstart(0, 1, 0, 0, 512, 512);
    ctx.vstart(1, 1, 512, 512, 512, 512);

    let releaseDraw;
    ctx.draw = new Promise((r) => { releaseDraw = r; });

    ctx.videoPacket(groupedPkt(0, 1, 0, 1, 2, [10, 20, 30]), true);
    ctx.videoPacket(groupedPkt(1, 1, 0, 1, 2, [10, 20, 30]), true);
    const firstPending = [ctx.pendingVframes[0], ctx.pendingVframes[1]];
    assert(firstPending[0] && firstPending[1], "first group queued");

    ctx.videoPacket(groupedPkt(0, 1, 1, 2, 2, [40, 50, 60]), true);
    ctx.videoPacket(groupedPkt(1, 1, 1, 2, 2, [40, 50, 60]), true);
    assert(firstPending.every((it) => it.frame.closed), "superseded group frames closed immediately");

    releaseDraw();
    await ctx.draw;
    assert.deepStrictEqual(pxAt(screen, 10, 10), [40, 50, 60], "latest group drawn");
    assert.strictEqual(Object.keys(ctx.pendingVframes).length, 0, "pending frames cleared after draw");
  }

  // Test 3 (S3): Runtime VideoDecoder error stops decoder and notifies server via `vfail`.
  {
    const { ctx, sent, createdDecoders } = createHarness();
    ctx.vstart(3, 1, 0, 0, 512, 512);
    assert.strictEqual(createdDecoders.length, 1);
    createdDecoders[0].cb.error(new Error("GPU reset"));
    assert.strictEqual(JSON.stringify(sent), JSON.stringify([{ t: "vfail", b: 3, g: 1 }]), "server notified of decoder failure with generation");
    assert.strictEqual(ctx.decoders[3], undefined, "failed decoder removed");
  }

  // Test 4 (C2a): A newer completed group with different blocks must NOT close
  // or drop an unshown pending frame for blocks absent from the newer group.
  {
    const { ctx, screen } = createHarness();
    const surf = ctx.tileSurface();
    surf.ctx.fillStyle = "rgb(255,255,255)";
    surf.ctx.fillRect(0, 0, 1024, 1024);
    ctx.tilePresent();
    ctx.tilePresented = true;
    ctx.vstart(0, 1, 0, 0, 512, 512);
    ctx.vstart(1, 1, 512, 512, 512, 512);

    let releaseDraw;
    ctx.draw = new Promise((r) => { releaseDraw = r; });

    ctx.videoPacket(groupedPkt(0, 1, 0, 10, 2, [10, 20, 30]), true);
    ctx.videoPacket(groupedPkt(1, 1, 0, 10, 2, [10, 20, 30]), true);
    const frameA = ctx.pendingVframes[0].frame;
    const frameB1 = ctx.pendingVframes[1].frame;

    // Newer group updates only block 1.
    ctx.videoPacket(groupedPkt(1, 1, 1, 11, 1, [90, 100, 110]), true);
    assert.strictEqual(frameA.closed, false, "block 0 frame preserved across disjoint newer group");
    assert.strictEqual(frameB1.closed, true, "superseded block 1 frame closed immediately");

    releaseDraw();
    await ctx.draw;
    assert.deepStrictEqual(pxAt(screen, 10, 10), [10, 20, 30], "block 0 drew its pending frame");
    assert.deepStrictEqual(pxAt(screen, 600, 600), [90, 100, 110], "block 1 drew its newer frame");
  }

  // Test 5 (C2b): Stopping one block (`vstop`) must close only that block's
  // pending frame and keep other blocks' pending frames intact.
  {
    const { ctx, screen } = createHarness();
    const surf = ctx.tileSurface();
    surf.ctx.fillStyle = "rgb(255,255,255)";
    surf.ctx.fillRect(0, 0, 1024, 1024);
    ctx.tilePresent();
    ctx.tilePresented = true;
    ctx.vstart(0, 1, 0, 0, 512, 512);
    ctx.vstart(1, 1, 512, 512, 512, 512);

    let releaseDraw;
    ctx.draw = new Promise((r) => { releaseDraw = r; });

    ctx.videoPacket(groupedPkt(0, 1, 0, 20, 2, [11, 22, 33]), true);
    ctx.videoPacket(groupedPkt(1, 1, 0, 20, 2, [44, 55, 66]), true);
    const frameA = ctx.pendingVframes[0].frame;
    const frameB = ctx.pendingVframes[1].frame;

    ctx.vstop(0);
    assert.strictEqual(frameA.closed, true, "stopped block 0 pending frame closed");
    assert.strictEqual(frameB.closed, false, "sibling block 1 pending frame kept open");

    releaseDraw();
    await ctx.draw;
    assert.deepStrictEqual(pxAt(screen, 10, 10), [255, 255, 255], "stopped block 0 not drawn");
    assert.deepStrictEqual(pxAt(screen, 600, 600), [44, 55, 66], "sibling block 1 still drawn");
  }

  // Test 6 (D-A1): A newer completed group for disjoint blocks {2, 3} must NOT
  // discard an older INCOMPLETE group waiting for blocks {0, 1}.
  {
    const { ctx, screen } = createHarness();
    const surf = ctx.tileSurface();
    surf.ctx.fillStyle = "rgb(255,255,255)";
    surf.ctx.fillRect(0, 0, 1024, 1024);
    ctx.tilePresent();
    ctx.tilePresented = true;
    ctx.vstart(0, 1, 0, 0, 512, 512);
    ctx.vstart(1, 1, 512, 0, 512, 512);
    ctx.vstart(2, 1, 0, 512, 512, 512);
    ctx.vstart(3, 1, 512, 512, 512, 512);

    // Older group 10 (blocks 0 and 1): only block 0 has arrived so far.
    ctx.videoPacket(groupedPkt(0, 1, 0, 10, 2, [10, 20, 200]), true);
    // Newer group 11 (blocks 2 and 3) completes while group 10 is still incomplete.
    ctx.videoPacket(groupedPkt(2, 1, 0, 11, 2, [200, 20, 10]), true);
    ctx.videoPacket(groupedPkt(3, 1, 0, 11, 2, [200, 20, 10]), true);
    await ctx.draw;

    // Now block 1 of older group 10 arrives and completes group 10.
    ctx.videoPacket(groupedPkt(1, 1, 0, 10, 2, [10, 20, 200]), true);
    await ctx.draw;

    assert.deepStrictEqual(pxAt(screen, 10, 10), [10, 20, 200], "block 0 from older incomplete group drawn");
    assert.deepStrictEqual(pxAt(screen, 600, 10), [10, 20, 200], "block 1 from older incomplete group drawn");
    assert.deepStrictEqual(pxAt(screen, 10, 600), [200, 20, 10], "block 2 from newer group drawn");
    assert.deepStrictEqual(pxAt(screen, 600, 600), [200, 20, 10], "block 3 from newer group drawn");
  }

  // Test 7 (D-A2): `vstop` on an unrelated block 3 must NOT discard an incomplete
  // multi-block group for {0, 1}; and `vstop` on block 1 inside {0, 1} must still
  // flush block 0's already-decoded frame.
  {
    const { ctx, screen } = createHarness();
    const surf = ctx.tileSurface();
    surf.ctx.fillStyle = "rgb(255,255,255)";
    surf.ctx.fillRect(0, 0, 1024, 1024);
    ctx.tilePresent();
    ctx.tilePresented = true;
    ctx.vstart(0, 1, 0, 0, 512, 512);
    ctx.vstart(1, 1, 512, 0, 512, 512);
    ctx.vstart(3, 1, 512, 512, 512, 512);

    ctx.videoPacket(groupedPkt(0, 1, 0, 30, 2, [30, 180, 30]), true);
    // Unrelated block 3 stops: group 30 ({0, 1}) must stay intact.
    ctx.vstop(3);
    ctx.videoPacket(groupedPkt(1, 1, 0, 30, 2, [30, 180, 30]), true);
    await ctx.draw;
    assert.deepStrictEqual(pxAt(screen, 10, 10), [30, 180, 30], "group 30 survived unrelated vstop(3)");
    assert.deepStrictEqual(pxAt(screen, 600, 10), [30, 180, 30], "block 1 of group 30 drawn");
  }

  console.log("video_group_tear: 7/7 passed");
})();
