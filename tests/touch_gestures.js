// Gesture and menu tests for the phone view. Built by tests/touch_page.py.
(function () {
  "use strict";
  var sleep = function (ms) { return new Promise(function (r) { setTimeout(r, ms); }); };
  var frame = null;

  // A fresh session page in a phone-sized frame.
  async function open(o) {
    o = o || {};
    if (frame) frame.remove();
    localStorage.clear();
    Object.keys(o.prefs || {}).forEach(function (k) { localStorage.setItem("portal." + k, o.prefs[k]); });
    frame = document.createElement("iframe");
    frame.style.cssText = "border:0;width:" + (o.w || 390) + "px;height:" + (o.h || 844) + "px";
    frame.src = "session.html" + (o.dpr ? "?dpr=" + o.dpr : "");
    document.body.appendChild(frame);
    await new Promise(function (r) { frame.onload = r; });
    var w = frame.contentWindow, d = w.document, P = { w: w, d: d };
    // Ready once the picture has arrived and is placed.
    await until(function () { var c = d.getElementById("screen"); var o = d.getElementById("overlay");
      return w.__ws && c.width > 300 && /translate3d/.test(c.style.transform) && w.getComputedStyle(o).display === "none"; }, "the session page did not start");
    await sleep(200);
    var live = {};
    function touch(id, x, y) { return new w.Touch({ identifier: id, target: live[id] ? live[id].target : d.elementFromPoint(x, y) || d.body, clientX: x, clientY: y }); }
    function fire(type, changed) {
      var all = Object.keys(live).map(function (k) { return live[k]; });
      changed[0].target.dispatchEvent(new w.TouchEvent(type, { bubbles: true, cancelable: true, touches: all, targetTouches: all, changedTouches: changed }));
    }
    P.down = function (id, x, y) { var t = touch(id, x, y); live[id] = t; fire("touchstart", [t]); };
    P.move = function (id, x, y) { var t = touch(id, x, y); live[id] = t; fire("touchmove", [t]); };
    P.up = function (id) { var t = live[id]; delete live[id]; fire("touchend", [t]); };
    P.lose = function (id) { delete live[id]; };
    P.tap = async function (x, y) { P.down(1, x, y); await sleep(30); P.up(1); await sleep(60); };
    P.slide = async function (id, x0, y0, x1, y1, n) {
      n = n || 6;
      for (var i = 1; i <= n; i++) { P.move(id, x0 + (x1 - x0) * i / n, y0 + (y1 - y0) * i / n); await sleep(20); }
    };
    P.pinch = async function (cx, cy, from, to) {
      P.down(1, cx - from, cy); P.down(2, cx + from, cy); await sleep(20);
      for (var i = 1; i <= 8; i++) { var r = from + (to - from) * i / 8; P.move(1, cx - r, cy); P.move(2, cx + r, cy); await sleep(20); }
      P.up(1); P.up(2); await sleep(60);
    };
    P.two = async function (x, y, dx, dy) {
      P.down(1, x - 30, y); P.down(2, x + 30, y); await sleep(20);
      for (var i = 1; i <= 8; i++) { P.move(1, x - 30 + dx * i / 8, y + dy * i / 8); P.move(2, x + 30 + dx * i / 8, y + dy * i / 8); await sleep(20); }
      P.up(1); P.up(2); await sleep(60);
    };
    // Where the picture is: screen = origin + session pixel * scale.
    P.view = function () {
      var m = /translate3d\(([-\d.]+)px, ?([-\d.]+)px, ?0(?:px)?\) scale\(([\d.]+)\)/.exec(d.getElementById("screen").style.transform);
      return { x: +m[1], y: +m[2], s: +m[3] };
    };
    P.toScreen = function (p) { var v = P.view(); return { x: v.x + p.x * v.s, y: v.y + p.y * v.s }; };
    P.toSession = function (x, y) { var v = P.view(); return { x: (x - v.x) / v.s, y: (y - v.y) / v.s }; };
    P.sent = function () { return w.__sent; };
    P.clear = function () { w.__sent.length = 0; };
    P.of = function (t) { return w.__sent.filter(function (m) { return m.t === t; }); };
    // Position of the pointer when each button press was sent.
    P.presses = function () {
      var at = null, out = [];
      w.__sent.forEach(function (m) { if (m.t === "m") at = m; else if (m.t === "b" && m.d) out.push({ b: m.b, x: at.x, y: at.y }); });
      return out;
    };
    P.q = function (s) { return d.querySelector(s); };
    P.click = async function (s) { d.querySelector(s).click(); await sleep(60); };
    P.shown = function (el) { var s = w.getComputedStyle(el); return s.display !== "none" && s.visibility !== "hidden"; };
    // What a browser sends for a tap on the round button.
    P.pointer = function (type, x, y) {
      P.q("#fab").dispatchEvent(new w.PointerEvent(type, { bubbles: true, cancelable: true, pointerId: 7, pointerType: "touch", clientX: x, clientY: y }));
    };
    P.tapFab = async function () {
      var r = P.q("#fab").getBoundingClientRect(), x = r.left + 24, y = r.top + 24;
      P.pointer("pointerdown", x, y); await sleep(30); P.pointer("pointerup", x, y);
      P.q("#fab").dispatchEvent(new w.MouseEvent("click", { bubbles: true, cancelable: true, detail: 1 }));
      await sleep(80);
    };
    // These work with the arc and with the sheet it replaced, so that the
    // behaviour tests fail on old code for what it does, not for its names.
    P.choose = async function (group, sel) {
      await P.tapFab();
      if (P.q("#arc")) { await P.click("#arc [data-card=" + group + "]"); await P.click("#card " + sel); }
      else await P.click("#sheet " + sel);
    };
    P.openKeys = async function () { await P.tapFab(); await P.click("#arc [data-go=keys], #sheet [data-go=keys]"); };
    P.entries = function () { var h = w.history.state; return h && h.portal === "ui" ? h.n || 1 : 0; };
    P.pointerShown = function () {
      var m = /translate3d\(([-\d.]+)px, ?([-\d.]+)px/.exec(P.q("#cursor").style.transform);
      return { x: +m[1], y: +m[2] };
    };
    P.keyboard = async function (height) { w.__vvh = height; w.visualViewport.dispatchEvent(new w.Event("resize")); await sleep(150); };
    return P;
  }

  // A background tab runs timers and layout late: wait for the state, not a fixed time.
  async function until(cond, what) {
    for (var end = Date.now() + 8000; !cond();) { if (Date.now() > end) throw new Error(what); await sleep(25); }
  }
  function ok(cond, what) { if (!cond) throw new Error(what); }
  var tests = [];
  function test(name, fn) { tests.push({ name: name, fn: fn }); }
  var desktop = { prefs: { fit: "0" } };

  test("1 tap after panning a zoomed picture clicks what is on screen", async function () {
    var P = await open(desktop);
    await P.pinch(195, 420, 30, 150);
    for (var i = 0; i < 3; i++) await P.two(195, 420, 0, 300);
    await P.two(195, 420, -250, 0);
    P.clear(); await P.tap(100, 600); await sleep(100);
    var at = P.of("m").pop(), press = P.of("b")[0];
    ok(press, "no click");
    var pointer = P.toScreen(at || { x: -1e9, y: -1e9 });
    if (!at) { // no new move: read the drawn pointer
      var m = /translate3d\(([-\d.]+)px, ?([-\d.]+)px/.exec(P.q("#cursor").style.transform); pointer = { x: +m[1], y: +m[2] };
    }
    ok(pointer.x >= 0 && pointer.x <= 390 && pointer.y >= 0 && pointer.y <= 844, "clicked off screen at " + Math.round(pointer.x) + "," + Math.round(pointer.y));
  });

  test("2 lifting the dragging finger ends the drag where it was", async function () {
    var P = await open(desktop);
    await P.tap(150, 400); P.clear();
    P.down(1, 150, 400); await sleep(20); await P.slide(1, 150, 400, 200, 440);
    P.down(2, 320, 700); await sleep(20); P.up(1); await sleep(80);
    ok(P.of("b").some(function (m) { return !m.d; }), "drag not released when its finger lifted");
    var moves = P.of("m").length;
    await P.slide(2, 320, 700, 100, 200);
    P.up(2); await sleep(80);
    ok(P.of("m").length === moves, "the other finger moved the pointer");
    ok(P.presses().length === 1, "extra click: " + P.presses().length);
  });

  ["true", "false"].forEach(function (mouse) {
    var mode = mouse === "1" || mouse === "true" ? "Mouse" : "Touch";
    var prefs = { fit: "0", mouse: mouse === "true" ? "1" : "0" };
    test("3 " + mode + " mode: tap then hold-and-slide is not a double-click", async function () {
      var P = await open({ prefs: prefs });
      P.clear(); await P.tap(150, 400);
      P.down(1, 150, 400); await sleep(20); await P.slide(1, 150, 400, 220, 450); P.up(1); await sleep(100);
      var p = P.presses();
      ok(p.length === 2, "expected 2 presses, got " + p.length);
      var dx = Math.abs(p[1].x - p[0].x), dy = Math.abs(p[1].y - p[0].y);
      ok(Math.max(dx, dy) >= 3, "second press within the double-click rectangle");
      ok(Math.hypot(dx, dy) <= 5, "the drag started " + Math.round(Math.hypot(dx, dy)) + " px from the spot touched");
    });
    test("3 " + mode + " mode: a double-tap is still a double-click", async function () {
      var P = await open({ prefs: prefs });
      P.clear(); await P.tap(150, 400); await P.tap(152, 401); await sleep(100);
      var p = P.presses();
      ok(p.length === 2 && p[0].x === p[1].x && p[0].y === p[1].y, "presses " + JSON.stringify(p));
    });
  });

  test("3 Touch mode: a drag presses where the finger started", async function () {
    var P = await open({ prefs: { fit: "0", mouse: "0" } });
    var want = P.toSession(150, 400); P.clear();
    P.down(1, 150, 400); await sleep(20); await P.slide(1, 150, 400, 230, 470); P.up(1); await sleep(100);
    var p = P.presses()[0];
    ok(p && Math.hypot(p.x - want.x, p.y - want.y) < 4, "pressed at " + JSON.stringify(p));
  });

  test("4 Touch mode: two-finger scroll goes to what is under the fingers", async function () {
    var P = await open({ prefs: { mouse: "0" } });
    await P.tap(100, 200); await sleep(100); P.clear();
    await P.two(250, 600, 0, -120);
    var i = P.sent().findIndex(function (m) { return m.t === "w"; });
    ok(i > 0, "no move before the scroll");
    var m = P.sent().slice(0, i).filter(function (x) { return x.t === "m"; }).pop(), want = P.toSession(250, 600);
    ok(m && Math.abs(m.x - want.x) < 40 && Math.abs(m.y - want.y) < 40, "scrolled at " + JSON.stringify(m) + ", fingers at " + Math.round(want.x) + "," + Math.round(want.y));
  });

  test("5 Ctrl goes dark when the session lets go of the keys", async function () {
    var P = await open();
    await P.openKeys();
    await P.click("#keys [data-mod=ControlLeft]");
    ok(P.q("#keys [data-mod=ControlLeft]").classList.contains("on"), "Ctrl not lit");
    P.w.dispatchEvent(new P.w.Event("blur")); await sleep(50);
    ok(!P.q("#keys [data-mod=ControlLeft]").classList.contains("on"), "Ctrl still lit after rel");
  });

  function insideAll(P, label) {
    var W = P.w.innerWidth, H = P.w.innerHeight;
    var els = [P.q("#fab")].concat(Array.from(P.d.querySelectorAll("#arc button")));
    var boxes = els.map(function (e) { return e.getBoundingClientRect(); });
    boxes.forEach(function (r, i) {
      ok(r.width >= 44 && r.height >= 44, label + ": target " + i + " is " + r.width + "x" + r.height);
      ok(r.left >= -0.5 && r.top >= -0.5 && r.right <= W + 0.5 && r.bottom <= H + 0.5, label + ": icon " + i + " off screen");
      for (var j = 0; j < i; j++) {
        var o = boxes[j];
        ok(Math.hypot(r.left - o.left, r.top - o.top) >= 47, label + ": icons " + j + " and " + i + " overlap");
      }
    });
  }
  [[390, 844], [844, 390], [320, 568]].forEach(function (size) {
    test("6 menu fits wherever the button is, " + size.join("x"), async function () {
      var spots = ["0,0", "0.5,0", "1,0", "0,0.5", "0.5,0.5", "1,0.32", "1,1", "0,1", "0.5,1"];
      for (var s of spots) {
        var P = await open({ w: size[0], h: size[1], prefs: { fab: s } });
        await P.click("#fab");
        insideAll(P, s);
        for (var name of ["input", "screen", "actions", "settings", "close"]) {
          await P.click("#arc [data-card=" + name + "]");
          var c = P.q("#card").getBoundingClientRect();
          ok(c.left >= 0 && c.top >= 0 && c.right <= size[0] + 0.5 && c.bottom <= size[1] + 0.5, s + " " + name + ": choices off screen");
          P.d.querySelectorAll("#card section.on button").forEach(function (b) {
            if (P.shown(b)) ok(b.getBoundingClientRect().height >= 44, name + ": small choice " + b.textContent);
          });
        }
      }
    });
  });

  test("6 every function is in the menu", async function () {
    var P = await open();
    ["[data-go=keys]", "[data-go=files]", "[data-go=cad]", "[data-set=input]", "[data-set=view]", "[data-set=size]", "[data-set=quality]",
     "[data-t=sound]", "[data-t=autoprint]", "[data-t=mic]", "[data-t=cam]", "[data-t=screen2]", "[data-t=full]",
     "[data-go=disconnect]", "[data-go=signout]", "[data-go=logout]"].forEach(function (s) {
      ok(P.q("#arc " + s + ", #card " + s), "missing " + s);
    });
  });

  test("6 the print card and the menu do not cover each other", async function () {
    var P = await open();
    P.w.__ws.onmessage({ data: JSON.stringify({ t: "print", id: "test", error: "Print job too large" }) });
    var card = P.q("#prints > div");
    ok(card && P.shown(card), "no print card");
    ok(card.querySelector("button").getBoundingClientRect().height >= 44, "small button on the card");
    ok(card.getBoundingClientRect().top < 40, "card is not at the top on a phone");
    ok(card.getBoundingClientRect().bottom <= P.q("#fab").getBoundingClientRect().top, "card covers the menu button");
    await P.click("#fab");
    ok(!P.shown(card), "card still shown over the menu");
    await P.click("#scrim");
    ok(P.shown(card), "card did not come back");
  });

  test("7 the chosen view comes back after a pinch and a rotation", async function () {
    var P = await open(desktop);
    await P.choose("screen", "[data-v=fill]"); await P.click("#scrim");
    await P.pinch(195, 420, 100, 40);
    frame.style.width = "844px"; frame.style.height = "390px";
    await until(function () { return P.w.innerWidth === 844; }, "did not rotate");
    P.w.dispatchEvent(new P.w.Event("resize"));      // a background tab holds this back
    await sleep(400);
    ok(Math.abs(P.view().s - Math.max(844 / 1920, 390 / 1080)) < 0.01, "not Fill after rotating: " + P.view().s);
    ok(P.q("[data-set=view] [data-v=fill]").getAttribute("aria-pressed") === "true", "Fill no longer marked");
  });

  test("7 a new session size keeps a pinched view", async function () {
    var P = await open(desktop);
    await P.pinch(195, 420, 30, 150);
    var before = P.view().s;
    P.w.__ws.size(1280, 720); await sleep(300);
    ok(P.view().s > before * 0.9, "zoom was lost: " + before + " -> " + P.view().s);
  });

  test("8 Touch mode: a late second finger zooms, it does not drag", async function () {
    var P = await open({ prefs: { fit: "0", mouse: "0" } });
    P.clear(); var s = P.view().s;
    P.down(1, 120, 420); await sleep(30); await P.slide(1, 120, 420, 108, 420, 2);
    P.down(2, 270, 420); await sleep(20);
    for (var i = 1; i <= 8; i++) { P.move(1, 108 - i * 10, 420); P.move(2, 270 + i * 10, 420); await sleep(20); }
    P.up(1); P.up(2); await sleep(100);
    ok(P.of("b").length === 0, "a button was pressed");
    ok(P.view().s > s * 1.2, "did not zoom");
  });

  test("8 Touch mode: a quick flick still drags", async function () {
    var P = await open({ prefs: { mouse: "0" } });
    P.clear();
    P.down(1, 100, 300); P.move(1, 160, 360); await sleep(20); P.up(1); await sleep(150);
    ok(P.of("b").length === 2, "no drag: " + JSON.stringify(P.of("b")));
  });

  test("9 Full screen and Screen 2 show their state while the menu is open", async function () {
    var P = await open();
    await P.tapFab();
    if (P.q("#arc")) await P.click("#arc [data-card=screen]");
    var full = P.q("[data-t=full]"), two = P.q("[data-t=screen2]");
    Object.defineProperty(P.d, "fullscreenElement", { configurable: true, get: function () { return P.d.documentElement; } });
    P.d.dispatchEvent(new P.w.Event("fullscreenchange")); await sleep(50);
    ok(full.getAttribute("aria-pressed") === "true", "Full screen not marked");
    var el = P.d.createElement("div"), gone = null, inner = P.d.createElement("canvas");
    var fake = { closed: false, close: function () { this.closed = true; }, addEventListener: function (t, f) { if (t === "beforeunload") gone = f; },
      requestAnimationFrame: function () {}, navigator: {}, document: { open: function () {}, write: function () {}, close: function () {}, getElementById: function (i) { return i === "c" ? inner : el; } } };
    P.w.open = function () { return fake; };
    two.click(); await sleep(60);
    ok(two.getAttribute("aria-pressed") === "true", "Screen 2 not marked");
    gone(); await sleep(50);
    ok(two.getAttribute("aria-pressed") === "false", "Screen 2 still marked after its window closed");
  });

  test("10 one tap brings back a keyboard that Android's Back hid", async function () {
    var P = await open();
    await P.openKeys();
    await P.keyboard(520); await P.keyboard(844);
    await P.click("#keys [data-act=kb]");
    ok(P.d.activeElement === P.q("#kb"), "one tap did not ask for the keyboard");
  });

  async function back(P) {
    ok(P.entries() > 0, "nothing for Back to close: it would leave the session");
    P.w.history.back(); await sleep(250);
    ok(frame.contentWindow === P.w && P.q("#fab"), "left the page");
  }
  test("11 Back closes choices, menu, keys and files before leaving", async function () {
    var P = await open();
    await P.tapFab(); await P.click("#arc [data-card=settings], #sheet [data-set=quality] button");
    if (P.q("#arc")) { await back(P); ok(!P.shown(P.q("#card")) && P.shown(P.q("#arc")), "Back did not close just the choices"); }
    await back(P); ok(!P.shown(P.q("#arc, #sheet")), "Back did not close the menu");
    await P.openKeys(); await back(P); ok(!P.shown(P.q("#keys")), "Back did not close the keys");
    await P.choose("actions", "[data-go=files]"); await back(P); ok(P.q("#panel").classList.contains("hidden"), "Back did not close Files");
    ok(P.entries() === 0, "entries left: " + P.entries());
  });

  test("11 no dead Back is left behind by anything closed on screen", async function () {
    var P = await open();
    var none = function (what) { ok(P.entries() === 0, what + " left " + P.entries() + " dead Back"); };
    await P.tapFab(); await P.click("#scrim"); await sleep(100); none("the menu");
    for (var i = 0; i < 3; i++) { await P.openKeys(); ok(P.entries() === 1, "keys: " + P.entries()); await P.click("#keys [data-act=hide]"); await sleep(150); none("the keys"); }
    await P.choose("actions", "[data-go=cad]"); await sleep(150); none("Ctrl+Alt+Del");
    await P.choose("actions", "[data-go=files]"); await sleep(100); ok(P.entries() === 1, "files: " + P.entries());
    await P.click("#closePanel"); await sleep(150); none("Files");
    P.w.confirm = function () { return false; };
    await P.choose("close", "[data-go=signout]"); await sleep(150); none("a cancelled sign-out");
    await P.choose("close", "[data-go=disconnect]"); await sleep(150); none("Disconnect");
  });

  test("11 a reload with the menu open leaves no dead Back", async function () {
    var P = await open();
    await P.tapFab(); await P.click("#arc [data-card=input]");
    ok(P.entries() === 2, "entries " + P.entries());
    P.w.location.reload();
    await sleep(300);
    await until(function () { var d = frame.contentDocument; return d.getElementById("fab") && d.getElementById("screen").width > 300; }, "no reload");
    await sleep(500);
    ok(!frame.contentWindow.history.state, "entry kept: " + JSON.stringify(frame.contentWindow.history.state));
  });

  test("12 1:1 is one session pixel per screen pixel", async function () {
    var P = await open({ dpr: 3, prefs: { fit: "0", view: "one" } });
    ok(Math.abs(P.view().s - 1 / 3) < 0.001, "scale " + P.view().s);
  });

  function escape(P) { P.d.activeElement.dispatchEvent(new P.w.KeyboardEvent("keydown", { key: "Escape", code: "Escape", bubbles: true, cancelable: true })); }

  test("13 focus goes into the menu and back, names match", async function () {
    var P = await open();
    var fab = P.q("#fab"), menu = P.q("#arc, #sheet");
    ok(fab.getAttribute("aria-label") === menu.getAttribute("aria-label"), "labels differ");
    await P.click("#fab");                           // as a keyboard or screen reader does
    ok(menu.contains(P.d.activeElement) && fab.getAttribute("aria-expanded") === "true", "focus not in the menu");
    P.clear();
    await P.click("#arc [data-card=input]");
    ok(P.q("#card").contains(P.d.activeElement), "focus not in the choices");
    escape(P); await sleep(50); escape(P); await sleep(50);
    ok(P.d.activeElement === fab && fab.getAttribute("aria-expanded") === "false", "focus not back on the button");
    ok(P.of("k").length === 0, "Escape also went to Windows");
  });

  test("13 after a tap, Enter, Space and Tab go to Windows", async function () {
    var P = await open();
    var key = function (k, code) { P.d.activeElement.dispatchEvent(new P.w.KeyboardEvent("keydown", { key: k, code: code, bubbles: true, cancelable: true })); };
    await P.tapFab(); await P.click("#scrim");
    ok(P.d.activeElement !== P.q("#fab"), "focus stayed on the menu button");
    P.clear(); key("Enter", "Enter"); key(" ", "Space"); key("Tab", "Tab");
    ok(P.of("k").length === 3, "sent " + JSON.stringify(P.of("k")));
    await P.click("#fab"); escape(P); await sleep(50); // focus is on the button now
    await P.tap(150, 400);
    P.clear(); key("Enter", "Enter");
    ok(P.of("k").length === 1, "Enter stayed on the page after touching the picture");
  });

  test("13 no focus ring after a tap, a ring for keyboard users", async function () {
    var P = await open();
    await P.tapFab();
    var el = P.d.activeElement;
    ok(P.q("#arc").contains(el), "focus not in the menu");
    ok(P.w.getComputedStyle(el).outlineStyle === "none", "ring after a tap");
    P.w.dispatchEvent(new P.w.KeyboardEvent("keydown", { key: "Tab", code: "Tab" }));
    ok(P.d.documentElement.classList.contains("kbd"), "Tab not noticed");
    if (el.matches(":focus")) ok(P.w.getComputedStyle(el).outlineColor === "rgb(124, 155, 255)", "ring colour " + P.w.getComputedStyle(el).outlineColor);
    P.w.dispatchEvent(new P.w.PointerEvent("pointerdown"));
    ok(!P.d.documentElement.classList.contains("kbd"), "still marked as a keyboard user after a tap");
  });

  ["0,0.5", "1,0.5", "0,0.2", "1,0.9"].forEach(function (spot) {
    test("9 the keyboard icon is at the lower end, button at " + spot, async function () {
      var P = await open({ prefs: { fab: spot } });
      await P.tapFab();
      var y = function (s) { return P.q(s).getBoundingClientRect().top; };
      ok(y("#arc [data-go=keys]") > y("#arc [data-card=close]"), "keyboard icon at the top end");
    });
  });

  test("4 a drag after a tap moves across its direction, not along it", async function () {
    var P = await open(desktop);
    for (var way of [[60, 0], [0, 60]]) {
      await sleep(600); P.clear();
      await P.tap(150, 400);
      P.down(1, 150, 400); await sleep(20); await P.slide(1, 150, 400, 150 + way[0], 400 + way[1]); P.up(1); await sleep(100);
      var p = P.presses(), dx = p[1].x - p[0].x, dy = p[1].y - p[0].y;
      ok(way[0] ? dx === 0 && Math.abs(dy) === 3 : dy === 0 && Math.abs(dx) === 3, "moved " + dx + "," + dy);
    }
  });

  test("5 the pointer stays on screen when the session size changes", async function () {
    var P = await open(desktop);
    await P.pinch(70, 360, 25, 150);                 // into the left side of the desktop
    P.w.__ws.size(1280, 720); await sleep(400);
    var at = P.pointerShown();
    ok(at.x >= 0 && at.x <= 390 && at.y >= 0 && at.y <= 844, "pointer at " + Math.round(at.x) + "," + Math.round(at.y));
  });

  test("6 the icons stay put while the keyboard closes under the menu", async function () {
    var P = await open();
    await P.openKeys(); await P.keyboard(520);
    await P.tapFab();
    var where = function () { return JSON.stringify(Array.from(P.d.querySelectorAll("#arc button, #fab")).map(function (b) { var r = b.getBoundingClientRect(); return [r.left, r.top]; })); };
    var before = where();
    await P.keyboard(844);
    ok(where() === before, "moved from " + before + " to " + where());
    await P.click("#arc [data-card=screen]");
    ok(where() === before, "moved when choices opened");
  });

  test("7 the button stops following once the finger lifts", async function () {
    var P = await open();
    var r = P.q("#fab").getBoundingClientRect(), x = r.left + 24, y = r.top + 24;
    P.pointer("pointerdown", x, y); P.pointer("pointermove", x - 100, y + 100); P.pointer("pointerup", x - 100, y + 100);
    await sleep(60);
    var left = P.q("#fab").style.transform;
    P.pointer("pointermove", x - 200, y + 300);
    ok(P.q("#fab").style.transform === left, "button followed a pointer that was not down");
    await P.tapFab();
    ok(P.q("#fab").getAttribute("aria-expanded") === "true", "the next tap did not open the menu");
  });

  test("8 a lost finger-up does not make a stray click", async function () {
    var P = await open(desktop);
    await P.tap(150, 400); P.clear();
    P.down(1, 150, 400); await sleep(20); await P.slide(1, 150, 400, 220, 430);
    P.lose(1);
    await P.tap(100, 600); await sleep(100);
    var order = P.of("b").map(function (m) { return m.d ? "down" : "up"; }).join(" ");
    ok(order === "down up down up", order);
  });

  window.__open = open;

  (async function () {
    var log = document.getElementById("log"), results = [], only = location.hash.slice(1);
    log.textContent = "";
    for (var t of tests) {
      if (only && only.split(",").indexOf(t.name.split(" ")[0]) < 0) continue;
      var r = { name: t.name, ok: true };
      try { await t.fn(); } catch (e) { r.ok = false; r.why = e.message; }
      results.push(r);
      log.textContent += (r.ok ? "pass  " : "FAIL  ") + r.name + (r.why ? "  — " + r.why : "") + "\n";
    }
    if (frame) frame.remove();
    log.textContent += "\n" + results.filter(function (r) { return r.ok; }).length + " of " + results.length + " passed";
    window.__results = results;
  })();
})();
