"use strict";
// One link, several screens: the page's own player shows the first one, and every other screen is this
// same page in a frame (`&screen=ID&embed=1`), so each reconnects by itself with the code that is
// already there. Here: which ones are open, where they go, and which one has the sound.
(() => {
  // Each open screen is one more video to decode and one more upload for the host: past this many,
  // a card asks first.
  const OPEN_BY_ITSELF = 4;

  // Screens often carry the same sound ("pc" = the whole PC, any app included), and hearing it twice
  // is an echo. `list`: [{ id, sound }] in order; `prefer`: the one the person turned on.
  function withSound(list, prefer) {
    const order = [...list].sort((a, b) => (b.id === prefer) - (a.id === prefer));
    const pc = order.find(s => s.sound === "pc");
    // With the whole PC in the list, any two sounds overlap: only one of them plays.
    const only = pc && (order.find(s => s.id === prefer && s.sound) || pc);
    const taken = new Set(), on = new Set();
    for (const s of order) {
      if (s.sound && (only ? s !== only : taken.has(s.sound))) continue;
      on.add(s.id);
      if (s.sound) taken.add(s.sound);
    }
    return on;
  }

  // Columns for `n` tiles of 16:9 that make them as large as possible.
  function columns(n, w, h) {
    let best = 1, size = 0;
    for (let c = 1; c <= n; c++) {
      const tile = Math.min(w / c, (h / Math.ceil(n / c)) * 16 / 9);
      if (tile > size || (tile === size && w > h)) { size = tile; best = c; } // a tie: side by side
    }
    return best;
  }

  const button = (text, title, onclick) => {
    const b = document.createElement("button");
    b.type = "button"; b.className = "btn"; b.textContent = text; b.title = title; b.onclick = onclick;
    return b;
  };

  // `page`: what the viewer page lends us.
  //   grid, main       the elements: all tiles, and the one with the page's own player
  //   url(info, on)    address of the frame for a screen, starting with or without sound
  //   ask()            asks the host what screens there are
  //   mainId()         screen in the page's own player
  //   leave(), join()  closes / opens the page's own player
  //   sound(on)        its sound
  //   over()           nothing is left, and the page's own player is not the one to say it
  function create(page) {
    const tiles = new Map(); // id -> { info, el, frame, state }
    const mainTile = { info: null, el: page.main, frame: null, state: "live", main: true };
    let refused = 0, news = 0, every = 0, timer = null, focus = null, prefer = null, asking = false;

    const all = () => [mainTile, ...tiles.values()].filter(t => t.info && !t.gone);
    const isOpen = t => t.state !== "closed";
    const isUp = t => t.state === "live" || t.state === "busy";

    function head(t) {
      if (!t.bar) {
        t.bar = document.createElement("div"); t.bar.className = "tile-head";
        t.name = document.createElement("b");
        t.focus = button("Destacar", "Mostrar esta tela maior", () => { focus = focus === t ? null : t; draw(); });
        t.close = button("Fechar", "Parar de assistir só esta tela", () => close(t));
        t.bar.append(t.name, t.focus, t.close);
        t.card = document.createElement("div"); t.card.className = "tile-card";
        t.cardName = document.createElement("b");
        const join = button("Entrar", "Assistir esta tela também", () => open(t));
        join.classList.add("primary");
        const says = document.createElement("span"); says.textContent = "Ao vivo agora";
        t.card.append(t.cardName, says, join);
        t.el.append(t.bar, t.card);
      }
      t.name.textContent = t.cardName.textContent = t.info.label;
      if (t.frame) t.frame.title = t.info.label;
    }

    function open(t) {
      if (isOpen(t)) return;
      t.state = "busy";
      if (t.main) page.join();
      else {
        const on = withSound([...all().filter(x => x !== t && isOpen(x)), t].map(x => x.info), prefer).has(t.info.id);
        t.frame = document.createElement("iframe");
        t.frame.allow = "autoplay; fullscreen";
        t.frame.title = t.info.label;
        t.frame.src = page.url(t.info, on);
        t.el.prepend(t.frame);
      }
      draw();
    }

    function close(t) {
      t.state = "closed";
      if (t.main) page.leave();
      if (t.frame) { t.frame.remove(); t.frame = null; }
      if (focus === t) focus = null;
      draw();
    }

    function remove(t) {
      close(t);
      if (t.main) t.gone = true;
      else { t.el.remove(); tiles.delete(t.info.id); }
    }

    // The host's latest list.
    function update(list) {
      news++;
      const mainId = page.mainId();
      const mine = list.find(s => s.id === mainId);
      if (mine) { mainTile.info = mine; mainTile.gone = false; }
      // What ended goes first, so that it does not count as open below.
      const on = new Set(list.map(s => s.id));
      for (const t of [...tiles.values()]) if (!on.has(t.info.id)) remove(t);
      // The page's own player stays when it is the last one: it says why there is nothing to see.
      if (mainTile.info && !mainTile.gone && !mine && list.length) remove(mainTile);
      for (const s of list) {
        if (s.id === mainId) continue;
        const known = tiles.get(s.id);
        if (known) { known.info = s; continue; }
        const el = document.createElement("div"); el.className = "tile";
        const t = { info: s, el, frame: null, state: "closed" };
        tiles.set(s.id, t);
        page.grid.append(el);
        head(t);
        if (all().filter(isOpen).length < OPEN_BY_ITSELF) open(t);
      }
      draw();
    }

    // Something ended. When nothing else is up, the whole transmission is over.
    function check(message) {
      if (!tiles.size) {
        if (mainTile.state === "dead") { every = 0; clearTimeout(timer); }
        return;
      }
      if (all().some(isUp)) return;
      const wasMain = !mainTile.gone && mainTile.state === "dead";
      if (!wasMain && !all().some(t => t.state === "dead")) return; // the person closed them all
      every = 0;
      stop();
      if (!wasMain) page.over(message);
    }

    function end(message) {
      every = 0;
      stop();
      page.over(message);
    }

    // Back to a page with a single player.
    function stop() {
      clearTimeout(timer); timer = null;
      for (const t of [...tiles.values()]) remove(t);
      mainTile.info = null; mainTile.gone = false; mainTile.state = "live";
      focus = prefer = null;
      draw();
    }

    function sounds() {
      const on = withSound(all().filter(isOpen).map(t => t.info), prefer);
      for (const t of all()) {
        if (t.main) { if (isOpen(t)) page.sound(on.has(t.info.id)); }
        else if (t.frame) tell(t, { sound: on.has(t.info.id) });
      }
    }
    const tell = (t, m) => { try { t.frame.contentWindow.postMessage({ instscreen: m }, location.origin); } catch {} };

    function draw() {
      // Alone but closed by hand: its card stays, or there would be nothing on the page.
      const list = all(), multi = tiles.size > 0 || list.some(t => !isOpen(t));
      document.documentElement.toggleAttribute("data-multi", multi);
      page.main.classList.toggle("off", multi && !!mainTile.gone);
      if (!multi) {
        mainTile.bar?.remove(); mainTile.card?.remove(); mainTile.bar = null;
        page.main.classList.remove("closed", "focus");
        return;
      }
      if (focus && !list.includes(focus)) focus = null;
      for (const t of list) {
        head(t);
        t.el.classList.toggle("closed", t.state === "closed");
        t.el.classList.toggle("focus", focus === t);
        t.focus.hidden = list.length < 2;
        t.focus.textContent = focus === t ? "Lado a lado" : "Destacar";
      }
      const box = page.grid.getBoundingClientRect(), n = list.length;
      page.grid.classList.toggle("focused", !!focus);
      page.grid.style.setProperty("--cols", focus ? Math.max(1, n - 1) : columns(n, box.width || 16, box.height || 9));
      sounds();
    }

    async function poll() {
      clearTimeout(timer);
      if (!every || asking) return;
      asking = true;
      let next = document.hidden ? Math.max(every, 60000) : every;
      const before = news;
      try {
        const res = await page.ask();
        // Changed while we asked: what we got may be the older of the two.
        if (every && news === before && res && Array.isArray(res.screens)) update(res.screens);
        // Removed, or the link changed. A direct connection says nothing when it ends, so without this
        // the pictures stay frozen for a while. Asked twice, to be sure.
        if (every && res && res.error && !res.screens) {
          if (++refused >= 2) { asking = false; return end(res.error); }
          next = 1500;
        } else refused = 0;
      } catch {} // the next one may work
      asking = false;
      clearTimeout(timer);
      if (every) timer = setTimeout(poll, next);
    }

    addEventListener("message", e => {
      const m = e.origin === location.origin && e.data && e.data.instscreen;
      const t = m && [...tiles.values()].find(x => x.frame && x.frame.contentWindow === e.source);
      if (!t) return;
      if (m.wantsSound) { prefer = t.info.id; sounds(); }
      if (m.state) state(t, m.state, m.message);
      if (Array.isArray(m.screens)) update(m.screens);
    });
    addEventListener("resize", () => { if (tiles.size) draw(); });
    document.addEventListener("visibilitychange", () => { if (!document.hidden && every) poll(); });

    function state(t, s, message) {
      if (t.state === "closed") return;
      t.state = s;
      if (s === "live" && tiles.size) sounds(); // it may have missed what we said while loading
      if (s !== "dead") return;
      check(message);
      if (tiles.size) poll(); // maybe only that screen stopped
    }

    return {
      // Any answer from the host that says what screens there are. Older hosts never do.
      heard(res, ms) {
        if (!Array.isArray(res.screens)) return;
        every = ms; refused = 0;
        update(res.screens);
        clearTimeout(timer);
        timer = setTimeout(poll, every);
      },
      mainState: (s, message) => state(mainTile, s, message),
      mainWantsSound() { prefer = page.mainId(); if (tiles.size) sounds(); },
      others: () => tiles.size,
      stop() { every = 0; stop(); },
    };
  }

  window.instscreenTiles = { create, withSound, columns };
})();
