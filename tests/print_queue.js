// The session page's print line, run with a stand-in page and clock.
//
//     node tests/print_queue.js
"use strict";
const fs = require("fs"), path = require("path"), vm = require("vm"), assert = require("assert");
const page = fs.readFileSync(path.join(__dirname, "../src/session.html"), "utf8");
const code = page.slice(page.indexOf("  // ---- printing:"), page.indexOf("  // ---- preferences kept"));

// One session page. `blocks`: print() waits for its window, as some browsers do.
function open({ blocks = false, fails = false, agent = "Chrome/1" } = {}) {
  let now = 0, timers = [];
  const world = { struck: [], prints: [], urls: new Set(), errors: [] };
  const setTimeout = (fn, ms) => timers.push({ at: now + (ms || 0), fn });
  const element = (tag) => {
    const e = { tag, style: {}, children: [], attributes: {}, className: "", textContent: "",
      appendChild(c) { this.children.push(c); c.parent = this; return c; },
      remove() { if (this.parent) this.parent.children = this.parent.children.filter((c) => c !== this); },
      contains(c) { return c === this || this.children.some((x) => x.contains(c)); },
      setAttribute(k, v) { this.attributes[k] = v; }, focus() {},
      getBoundingClientRect: () => ({ left: 560, right: 720, bottom: 30, top: 0 }),
      classList: { toggle() {}, contains: () => true },
      get firstChild() { return this.children[0]; },
      set innerHTML(v) { this.children = []; } };
    if (tag === "iframe") e.contentWindow = { focus() {}, print() {
      if (fails) throw new Error("blocked");
      world.prints.push(e.src);
      if (blocks) now += 2000;
    } };
    return e;
  };
  const body = element("body");
  const appendToBody = body.appendChild.bind(body);
  body.appendChild = (c) => { appendToBody(c); if (c.onload) setTimeout(c.onload, 1); return c; };
  const listeners = {};
  let made = 0;
  const context = {
    navigator: { userAgent: agent, platform: "Win32", maxTouchPoints: 0, pdfViewerEnabled: true },
    document: { createElement: element, head: element("head"), body, hidden: false, activeElement: null,
      getElementById: element, querySelectorAll: () => [], contains: () => true, addEventListener() {} },
    window: { innerWidth: 1280, addEventListener: (t, f) => { listeners[t] = f; }, open() {} },
    performance: { now: () => now }, setTimeout,
    URL: { createObjectURL: (b) => { const u = "blob:" + b.name + ":" + ++made; world.urls.add(u); return u; }, revokeObjectURL: (u) => world.urls.delete(u) },
    Blob: class { constructor(parts) { this.name = parts[0].name; } },
    fetch: (url, o) => {
      if (o.method === "POST") { world.struck.push(url.split("/").pop()); return Promise.resolve({ ok: true }); }
      const name = decodeURIComponent(url.split("/").pop().split("?")[0]);
      return Promise.resolve({ ok: true, blob: () => Promise.resolve({ name, size: 9 }) });
    },
    autoPrint: true, touchUi: false, canvas: element("canvas"), panel: element("div"), refresh() {}, send() {}, synced: true, held: 0,
  };
  vm.createContext(context);
  vm.runInContext(code, context);
  const card = () => body.children.find((c) => c.id === "prints");
  world.job = (id) => context.printed({ t: "print", id, name: id, size: 9 });
  // Let `ms` pass, running what falls due, with the fetches in between.
  world.pass = async (ms) => {
    const end = now + ms;
    for (;;) {
      await new Promise((r) => setImmediate(r));
      timers.sort((a, b) => a.at - b.at);
      if (!timers.length || timers[0].at > end) break;
      const t = timers.shift(); now = Math.max(now, t.at); t.fn();
    }
    now = Math.max(now, end);
  };
  world.click = () => listeners.pointerdown({ target: body });
  world.buttons = () => card().children.map((row) => row.children.slice(1).map((b) => b.textContent).join(" "));
  world.press = (label) => card().children[0].children.find((b) => b.textContent === label).onclick();
  return world;
}

const tests = {
  async "print() that waits for its window takes the next job by itself"() {
    const p = open({ blocks: true });
    ["a", "b", "c"].forEach(p.job);
    await p.pass(8000);
    assert.strictEqual(p.prints.length, 3);
    assert.deepStrictEqual(p.struck, ["a", "b", "c"]);
  },
  async "otherwise the next job waits for a click, and nothing prints twice"() {
    const p = open();
    ["a", "b"].forEach(p.job);
    await p.pass(5000);
    assert.strictEqual(p.prints.length, 1);
    assert.deepStrictEqual(p.buttons(), ["Again Next ✕"]);
    p.click();
    await p.pass(5000);
    assert.strictEqual(p.prints.length, 2);
    assert.deepStrictEqual(p.struck, ["a"]);
    p.job("a"); p.job("b");                                   // told again after a reconnect
    await p.pass(5000);
    assert.strictEqual(p.prints.length, 2);
  },
  async "in Firefox a click while it prepares the pages skips no job"() {
    const p = open({ agent: "Firefox/1" });
    ["a", "b"].forEach(p.job);
    await p.pass(5000);
    p.click();
    await p.pass(20000);
    assert.deepStrictEqual([p.prints.length, p.struck, p.buttons()], [1, [], ["Again Next ✕"]]);
    p.press("Next");
    await p.pass(5000);
    assert.deepStrictEqual([p.prints.length, p.struck], [2, ["a"]]);
  },
  async "the last job goes after its window closed, and takes its frame along"() {
    const p = open();
    p.job("a");
    await p.pass(5000);
    p.click();
    await p.pass(80000);
    assert.deepStrictEqual([p.buttons(), p.urls.size, p.struck], [[], 0, ["a"]]);
  },
  async "a browser that refuses print() gets a button and keeps no frame"() {
    const p = open({ fails: true });
    p.job("a");
    await p.pass(5000);
    assert.deepStrictEqual([p.buttons(), p.urls.size, p.struck], [["Print ✕"], 0, []]);
  },
  async "windows never seen to close do not pile up"() {
    const p = open();
    for (let i = 0; i < 12; i++) p.job("j" + i);
    for (let i = 0; i < 12; i++) { await p.pass(1000); if (i < 11) p.press("Next"); }
    assert.ok(p.urls.size <= 4, "frames kept: " + p.urls.size);
  },
};

(async () => {
  let failed = 0;
  for (const [name, test] of Object.entries(tests)) {
    try { await test(); console.log("ok   " + name); }
    catch (e) { failed++; console.log("FAIL " + name + "\n" + e.message); }
  }
  process.exitCode = failed ? 1 : 0;
})();
