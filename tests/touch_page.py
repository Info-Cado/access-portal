#!/usr/bin/env python3
"""Builds the phone-view gesture tests from src/session.html.

    python3 tests/touch_page.py OUT_DIR
    python3 -m http.server 8999 --bind 127.0.0.1 -d OUT_DIR

Then open http://127.0.0.1:8999/run.html in any browser. Each test loads the
session page, with a stand-in for the session, in a phone-sized frame and sends
it real TouchEvents. The browser needs `new Touch()` (Chrome, Edge, Android).
"""
import pathlib
import sys

here = pathlib.Path(__file__).resolve().parent
out = pathlib.Path(sys.argv[1])
out.mkdir(parents=True, exist_ok=True)

stub = r'''<script>
(function () {
  var q = new URLSearchParams(location.search), mm = window.matchMedia.bind(window);
  window.matchMedia = function (s) { return /pointer:\s*coarse/.test(s) ? { matches: true, addEventListener: function () {} } : mm(s); };
  Object.defineProperty(screen, "width", { get: function () { return Math.min(innerWidth, innerHeight); } });
  Object.defineProperty(screen, "height", { get: function () { return Math.max(innerWidth, innerHeight); } });
  if (q.get("dpr")) Object.defineProperty(window, "devicePixelRatio", { get: function () { return +q.get("dpr"); } });
  Object.defineProperty(window.visualViewport, "height", { get: function () { return window.__vvh || innerHeight; } });
  window.RTCPeerConnection = undefined;
  window.__sent = [];
  function frame(ws, w, h) {
    var c = document.createElement("canvas"); c.width = w; c.height = h;
    var x = c.getContext("2d"); x.fillStyle = "#3a6ea5"; x.fillRect(0, 0, w, h); x.fillStyle = "#f0f0f0"; x.fillRect(12, 12, w - 24, h - 70);
    x.fillStyle = "#1f3f66"; x.fillRect(12, 12, w - 24, 30); x.fillStyle = "#fff"; x.font = "15px sans-serif"; x.fillText("Sample ledger", 22, 32);
    x.fillStyle = "#222"; for (var r = 0; 90 + r * 26 < h - 70; r++) { x.fillText("Item " + (r + 1), 32, 90 + r * 26); x.fillRect(22, 98 + r * 26, w - 44, 1); }
    x.fillStyle = "#101828"; x.fillRect(0, h - 44, w, 44);
    c.toBlob(function (bl) { bl.arrayBuffer().then(function (ab) {
      var m = new Uint8Array(17 + ab.byteLength), v = new DataView(m.buffer);
      v.setUint8(0, 2); v.setUint32(1, ++ws.seq, true); v.setUint16(5, 1, true); v.setUint8(7, 1); v.setUint32(13, ab.byteLength, true);
      m.set(new Uint8Array(ab), 17); ws.onmessage({ data: m.buffer });
    }); });
  }
  window.WebSocket = function (u) {
    var ws = this, p = new URL(u).searchParams;
    ws.readyState = 1; ws.seq = 0; window.__ws = ws;
    ws.size = function (w, h) { ws.onmessage({ data: JSON.stringify({ t: "size", w: w, h: h }) }); setTimeout(function () { frame(ws, w, h); }, 20); };
    ws.send = function (s) {
      var o = JSON.parse(s);
      if (o.t === "ping") return setTimeout(function () { ws.onmessage({ data: JSON.stringify({ t: "pong", n: o.n }) }); }, 20);
      if (o.t !== "ack") window.__sent.push(o);
      if (o.t === "resize") setTimeout(function () { ws.size(o.w, o.h); }, 100);
    };
    ws.close = function () {};
    setTimeout(function () { ws.onopen(); ws.size(+p.get("w"), +p.get("h")); }, 30);
  };
})();
</script>
'''

src = (here.parent / "src/session.html").read_text(encoding="utf-8")
src = src.replace("__TITLE__", "Test").replace("__KEY__", "app").replace("__RTC__", '{"p2p":false,"iceServers":[],"fixed":[1920,1080]}')
first = src.index("<script>")
(out / "session.html").write_text(src[:first] + stub + src[first:], encoding="utf-8")
(out / "run.html").write_text(
    '<!doctype html><meta charset="utf-8"><title>Phone gesture tests</title>'
    '<body style="font:14px system-ui"><pre id="log">running…</pre><script>'
    + (here / "touch_gestures.js").read_text(encoding="utf-8") + "</script>", encoding="utf-8")
print("built", out / "run.html")
