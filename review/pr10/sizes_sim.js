// Review check for PR 10 (not part of the PR): runs the page's own wantedSize()
// and snapScale() over many window sizes and pixel ratios. Reports sizes over the
// H.264 level 5.2 frame limit (36,864 macroblocks) and the scale picked.
// Usage: node sizes_sim.js <session.html>
"use strict";
const html = require("fs").readFileSync(process.argv[2], "utf8");
function fn(name) { const a = html.indexOf("  function " + name + "("); const b = html.indexOf("\n  }\n", a); return html.slice(a, b + 4); }
const src = fn("snapScale") + fn("wantedSize");
const pre = html.slice(html.indexOf("  var WIN_SCALES"), html.indexOf("\n", html.indexOf("  var WIN_SCALES")));
let over = [], picks = {};
for (const phone of [false, true]) for (const dpr of [1, 1.1, 1.25, 1.333, 1.5, 1.75, 2, 2.25, 2.5, 2.625, 3, 3.5]) {
  for (let iw = 200; iw <= 5200; iw += 7) for (let ih = 200; ih <= 3000; ih += 13) {
    const window = { devicePixelRatio: dpr, innerWidth: iw, innerHeight: ih };
    const s = new Function("window", "phone", "fitWindow", "rtc", "quality", "slowLink", "barW", "barH",
      pre + src + "; return wantedSize();")(window, phone, true, {}, "auto", false, 0, 0);
    const mbs = Math.ceil(s.w / 16) * Math.ceil(s.h / 16);
    if (mbs > 36864) over.push([phone, dpr, iw, ih, s.w, s.h, mbs]);
    const k = (phone ? "phone " : "computer ") + dpr; picks[k] = picks[k] || new Set(); picks[k].add(s.sc);
  }
}
console.log("window sizes giving more than 36,864 macroblocks:", over.length);
over.slice(0, 5).forEach((o) => console.log("  phone=%s dpr=%s inner %sx%s -> %sx%s = %s MBs", ...o));
for (const k in picks) console.log("scale picked,", k + ":", [...picks[k]].sort((a, b) => a - b).join(" "));
