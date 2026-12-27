"use strict";
// Hybrid broadcaster for instScreen web pages (web/servidor.html & web/transmitir.html):
// 1) InstCompanion: talks to a locally running instscreen.exe (127.0.0.1:17879) to use the
//    native zero-copy GPU pipeline (WGC -> D3D11 NV12 -> Media Foundation HW H.264) with zero
//    browser codec overhead.
// 2) InstBrowserShare: pure-browser P2P screen/camera broadcaster over WebRTC + MQTT signaling
//    (web/relay.js), prioritizing H.264 hardware encoding so both browsers and the native app can watch.

(() => {
  const COMPANION_BASE = "http://127.0.0.1:17879";
  const TOKEN_KEY = "instscreen-companion-token";
  const ICE = [{ urls: ["stun:stun.l.google.com:19302", "stun:stun1.l.google.com:19302", "stun:stun.cloudflare.com:3478"] }];

  const BROWSER_PRESETS = [
    { index: 0, label: "720p · 30", height: 720, fps: 30, kbps: 2500 },
    { index: 1, label: "720p · 60", height: 720, fps: 60, kbps: 4000 },
    { index: 2, label: "1080p · 60", height: 1080, fps: 60, kbps: 6000 },
    { index: 3, label: "480p · 30 (leve)", height: 480, fps: 30, kbps: 1200 },
  ];

  function getToken() {
    try { return sessionStorage.getItem(TOKEN_KEY) || ""; } catch { return ""; }
  }
  function setToken(t) {
    try {
      if (t) sessionStorage.setItem(TOKEN_KEY, t);
      else sessionStorage.removeItem(TOKEN_KEY);
    } catch {}
  }

  async function apiFetch(path, opts = {}, timeoutMs = 4000) {
    const ctrl = new AbortController();
    const timer = setTimeout(() => ctrl.abort(), timeoutMs);
    const headers = Object.assign({}, opts.headers || {});
    const tok = getToken();
    if (tok) headers["X-InstScreen-Token"] = tok;
    if (opts.body && !headers["Content-Type"]) headers["Content-Type"] = "application/json";
    try {
      const r = await fetch(COMPANION_BASE + path, Object.assign({}, opts, { headers, signal: ctrl.signal }));
      const data = await r.json().catch(() => ({}));
      if (r.status === 401) setToken("");
      return { status: r.status, ok: r.ok, data };
    } finally {
      clearTimeout(timer);
    }
  }

  window.InstCompanion = {
    BASE: COMPANION_BASE,
    hasToken: () => !!getToken(),
    clearToken: () => setToken(""),

    async ping() {
      try {
        // Long timeout: Chrome's Local Network Access prompt holds this request until the user answers;
        // a closed app still fails instantly (connection refused).
        const r = await apiFetch("/api/ping", { method: "GET" }, 30000);
        if (r.ok && r.data && r.data.ok) {
          if (!r.data.paired && getToken()) setToken("");
          return { available: true, version: r.data.version || "", paired: !!r.data.paired };
        }
      } catch {}
      return { available: false, version: "", paired: false };
    },

    async pair() {
      const r = await apiFetch("/api/pair", { method: "POST", body: "{}" }, 46000);
      if (!r.ok || !r.data.token) {
        throw new Error((r.data && r.data.error) || "Não deu para conectar ao app. Tente de novo.");
      }
      setToken(r.data.token);
      return r.data.token;
    },

    async sources() {
      const r = await apiFetch("/api/sources", { method: "GET" }, 8000);
      if (!r.ok) throw new Error((r.data && r.data.error) || "O app não respondeu com a lista de telas. Tente de novo.");
      return r.data;
    },

    async sessions() {
      const r = await apiFetch("/api/sessions", { method: "GET" }, 5000);
      if (!r.ok) throw new Error((r.data && r.data.error) || "O app não respondeu. Confira se ele está aberto.");
      return r.data.sessions || [];
    },

    async start(body) {
      const r = await apiFetch("/api/start", { method: "POST", body: JSON.stringify(body) }, 20000);
      if (!r.ok || !r.data.session) {
        throw new Error((r.data && r.data.error) || "O app não conseguiu começar a transmissão.");
      }
      return r.data.session;
    },

    async stop(body) {
      const r = await apiFetch("/api/stop", { method: "POST", body: JSON.stringify(body || { all: true }) }, 8000);
      if (!r.ok) throw new Error((r.data && r.data.error) || "O app não conseguiu parar a transmissão.");
      return true;
    },
  };

  function viewerBaseFromLocation() {
    // Same directory as current page (e.g. https://eduardotai.github.io/instscreen/).
    return new URL("./", location.href).href;
  }

  function preferH264(transceiver) {
    if (!transceiver || typeof transceiver.setCodecPreferences !== "function") return;
    if (typeof RTCRtpSender === "undefined" || typeof RTCRtpSender.getCapabilities !== "function") return;
    const caps = RTCRtpSender.getCapabilities("video");
    if (!caps || !caps.codecs || !caps.codecs.length) return;
    const score = c => {
      const mime = (c.mimeType || "").toLowerCase();
      if (mime === "video/h264") {
        const fmtp = (c.sdpFmtpLine || "").toLowerCase();
        const pm1 = fmtp.includes("packetization-mode=1");
        if (pm1 && (fmtp.includes("profile-level-id=42e0") || fmtp.includes("profile-level-id=4200"))) return 0;
        if (pm1) return 1;
        return 2;
      }
      if (mime === "video/rtx" || mime === "video/red" || mime === "video/ulpfec") return 3;
      return 4;
    };
    const sorted = [...caps.codecs].sort((a, b) => score(a) - score(b));
    try { transceiver.setCodecPreferences(sorted); } catch {}
  }

  function waitGathering(pc, ms) {
    return new Promise(resolve => {
      if (pc.iceGatheringState === "complete") return resolve();
      const t = setTimeout(resolve, ms);
      pc.addEventListener("icegatheringstatechange", () => {
        if (pc.iceGatheringState === "complete") { clearTimeout(t); resolve(); }
      });
    });
  }

  function classifyEncoder(impl, powerEfficient) {
    const s = (impl || "").toLowerCase();
    if (powerEfficient === true) return "hw";
    if (s.includes("mediafoundation") || s.includes("nvenc") || s.includes("amf") || s.includes("qsv")
        || s.includes("vaapi") || s.includes("videotoolbox") || s.includes("externalencoder")) {
      return "hw";
    }
    if (s.includes("openh264") || s.includes("libvpx") || s.includes("libaom") || s.includes("software") || powerEfficient === false) {
      return "sw";
    }
    return "unknown";
  }

  const cleanCid = c => (typeof c === "string" && /^[A-Za-z0-9]{8,64}$/.test(c) ? c : "");
  const cleanName = n => String(n || "Amigo").trim().slice(0, 24) || "Amigo";
  /** Same person coming back? By id when either side has one (an empty id must never hijack a
   * seated viewer's slot by name); by name only when both sides are legacy clients without ids. */
  const sameViewer = (cid, name, p) => (cid || p.cid ? Boolean(cid && p.cid && cid === p.cid) : name.toLowerCase() === p.name.toLowerCase());

  /** What one link is made of: its keys, its signaling, who may come in, and the screens on air.
   * It lives until the last screen stops, so any of them can come and go, the first one included. */
  function newRoom(opts) {
    const id = window.relayRandomId(10);
    const token = window.relayRandomId(22);
    // Never in the link: proves to the server that we are the one sharing.
    const hostSecret = window.relayRandomId(32);
    const base = opts.viewerBaseUrl || viewerBaseFromLocation();
    const customBrokers = opts.customBrokers || [];
    let link = `${base}#s=${id}&k=${token}&t=${token}`;
    if (customBrokers.length === 1) link += `&b=${encodeURIComponent(customBrokers[0])}`;
    const maxViewers = Math.max(1, Math.min(opts.maxViewers || 5, 10));

    const screens = new Map(); // id -> { info, offer(body), direct(), relayed(), drop(person) }
    const joining = new Set();
    const bannedIds = new Set(), bannedNames = new Set();
    let relay = null, connecting = null, linkKeyTaken = false, seq = 0;

    const isBanned = (cid, name) => (cid && bannedIds.has(cid)) || bannedNames.has(name.toLowerCase());

    /** Everybody in, once each, however many screens they watch. */
    const listed = (direct, relayed) => {
      const list = [];
      const add = (screen, p) => {
        // Two direct connections on one screen are two people.
        if (!list.some(x => (p.relayed || x.screen !== screen) && sameViewer(p.cid, p.name, x.p))) list.push({ screen, p });
      };
      for (const [sid, s] of screens) for (const p of s.direct().filter(direct)) add(sid, p);
      for (const [sid, s] of screens) for (const v of s.relayed().filter(relayed)) add(sid, v);
      return list.map(x => x.p);
    };

    /** The one door for every viewer, direct or relay. Returns the reason, or "" to let them in. */
    const refusal = (screen, cid, name) => {
      if (isBanned(cid, name)) return "Quem transmite removeu você desta transmissão.";
      // No news from the relay for 2 min: still listed, but no longer holding a seat.
      const people = listed(() => true, v => Date.now() - v.confirmed < 120000);
      const own = people.some(p => sameViewer(cid, name, p) && (cid || !p.connected)) ? 1 : 0;
      // After a relay drop everybody comes back at once: whoever is on their way back still has
      // their old seat on the list, so they must not count twice. The same viewer asking again for
      // the same screen does count, so one id cannot bring in a crowd.
      const arriving = new Map(); // person -> screen -> requests
      for (const j of joining) {
        const me = sameViewer(cid, name, j);
        if (me ? j.screen !== screen : people.some(p => sameViewer(j.cid, j.name, p))) continue;
        const who = j.cid || "nome " + j.name.toLowerCase();
        const asks = arriving.get(who) || new Map();
        arriving.set(who, asks.set(j.screen, (asks.get(j.screen) || 0) + 1));
      }
      let coming = 0;
      for (const asks of arriving.values()) coming += Math.max(...asks.values());
      return people.length - own + coming >= maxViewers ? `A transmissão está cheia (até ${maxViewers} pessoas).` : "";
    };

    const infos = () => [...screens.values()].map(s => s.info);
    const over = () => ({ error: "A transmissão terminou." });
    const gone = () => (screens.size ? { error: "Essa tela não está mais sendo transmitida.", gone: true, screens: infos() } : over());

    /** One request from a viewer. `body.screen` says which screen; without it (viewers from before
     * there were several) it is the first one. */
    const answer = async body => {
      if (!screens.size) return over();
      if (!body || body.t !== token) return { error: "Esse link não vale mais. Peça um link novo para quem transmite." };
      const name = cleanName(body.name), cid = cleanCid(body.cid);
      let sid = body.screen ? String(body.screen) : screens.keys().next().value;
      if (body.sfu_answer) {
        // The answer to a session belongs to the screen that opened it.
        for (const [k, s] of screens) if (s.relayed().some(v => v.session === body.sessionId)) sid = k;
      } else if ((body.screens && !body.sdp) || !screens.has(sid)) {
        if (isBanned(cid, name)) return { error: refusal(sid, cid, name) };
        return body.screens && !body.sdp ? { screens: infos() } : gone();
      }
      const screen = screens.get(sid);
      if (!screen) return gone();
      const res = await screen.offer(body);
      if (!screens.has(sid)) return gone(); // it stopped while they were coming in
      if (!res.answer && !res.relay) return res;
      return { ...res, screen: sid, screens: infos() };
    };

    const room = {
      id, token, hostSecret, link, joining, isBanned, refusal,
      nextId: () => ++seq,
      isClosed: () => !!relay && !screens.size,
      screens: infos,
      people: () => listed(p => p.connected, () => true).map(p => ({ id: p.id, name: p.name })),
      /** Relay room and media key of a new screen. The first one uses the link's, so that older
       * viewers can still read it. Each needs its own: two screens on one key would repeat nonces. */
      relayKeys() {
        const first = !linkKeyTaken;
        linkKeyTaken = true;
        return first
          ? { room: id, token, secret: hostSecret, mediaKey: token, own: false }
          : { room: window.relayRandomId(10), token: window.relayRandomId(22), secret: window.relayRandomId(32), mediaKey: window.relayRandomId(32), own: true };
      },
      /** "Tela", then "Tela 2": the lowest number not on air. Never a window title or a device name. */
      freeLabel(base) {
        const taken = new Set(infos().map(s => s.label));
        for (let n = 1; ; n++) {
          const l = n === 1 ? base : `${base} ${n}`;
          if (!taken.has(l)) return l;
        }
      },
      /** Puts a screen on air, opening the link with the first one. */
      async add(screen) {
        screens.set(screen.info.id, screen);
        if (relay) return;
        if (!connecting) connecting = window.relayHost(id, token, answer, customBrokers, undefined, hostSecret);
        const r = await connecting;
        if (relay) return;
        if (r.connectedCount() === 0) {
          console.warn("[instscreen] signaling:", r.errors());
          r.stop();
          throw new Error("Não deu para criar o link. Confira sua internet e tente de novo.");
        }
        relay = r;
        if (!screens.size) relay.stop();
      },
      remove(sid) {
        if (!screens.delete(sid) || screens.size) return;
        if (relay) { try { relay.stop(); } catch {} }
      },
      /** Removes from every screen and keeps out: their page would reconnect by itself a moment later. */
      kick(pid) {
        const all = [...screens.values()];
        const p = all.flatMap(s => [...s.relayed(), ...s.direct()]).find(x => x.id === pid);
        if (!p) return;
        if (p.cid) bannedIds.add(p.cid);
        // "Amigo" is everybody who left the name empty.
        if (!p.cid || p.name !== "Amigo") bannedNames.add(p.name.toLowerCase());
        for (const s of all) s.drop(x => x.id === pid || (p.cid && x.cid === p.cid));
      },
    };
    return room;
  }

  window.InstBrowserShare = {
    PRESETS: BROWSER_PRESETS,

    async listCameras() {
      if (!navigator.mediaDevices || !navigator.mediaDevices.enumerateDevices) return [];
      const list = await navigator.mediaDevices.enumerateDevices();
      return list.filter(d => d.kind === "videoinput").map((d, idx) => ({
        deviceId: d.deviceId,
        label: d.label || `Câmera ${idx + 1}`,
      }));
    },

    /** `opts.room`: the `room` of a share on air, to put one more screen in the same link. */
    async start(opts) {
      const kind = opts.kind === "camera" ? "camera" : "screen";
      const preset = BROWSER_PRESETS[opts.preset] || BROWSER_PRESETS[kind === "camera" ? 0 : 1];
      let stream;
      if (kind === "screen") {
        if (!navigator.mediaDevices || !navigator.mediaDevices.getDisplayMedia) {
          throw new Error("Este navegador não consegue mostrar a tela. Tente o Chrome, o Edge ou o Firefox.");
        }
        stream = await navigator.mediaDevices.getDisplayMedia({
          video: {
            height: { ideal: preset.height },
            frameRate: { ideal: preset.fps, max: preset.fps },
          },
          audio: opts.audio ? {
            echoCancellation: false,
            noiseSuppression: false,
            autoGainControl: false,
          } : false,
        });
      } else {
        if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) {
          throw new Error("Este navegador não consegue usar a câmera.");
        }
        const videoConstraints = {
          height: { ideal: preset.height },
          frameRate: { ideal: preset.fps, max: preset.fps },
        };
        if (opts.deviceId) videoConstraints.deviceId = { exact: opts.deviceId };
        stream = await navigator.mediaDevices.getUserMedia({
          video: videoConstraints,
          audio: !!opts.audio,
        });
      }

      const videoTrack = stream.getVideoTracks()[0];
      if (!videoTrack) {
        stream.getTracks().forEach(t => t.stop());
        throw new Error("Não recebemos nenhuma imagem. Tente de novo.");
      }
      const audioTrack = stream.getAudioTracks()[0] || null;
      try {
        videoTrack.contentHint = opts.contentHint || (kind === "screen" ? "motion" : "motion");
      } catch {}

      // The last screen may have stopped while the person was choosing this one: then it is a new link.
      const room = opts.room && !opts.room.isClosed() ? opts.room : newRoom(opts);
      const keys = room.relayKeys();
      const screenId = window.relayRandomId(8);
      const { surface, sound } = (() => {
        if (kind === "camera") return { surface: "Câmera", sound: "mic" + screenId };
        const s = (videoTrack.getSettings && videoTrack.getSettings().displaySurface) || "monitor";
        return { surface: { window: "Janela", browser: "Aba" }[s] || "Tela", sound: s === "monitor" ? "pc" : s + screenId };
      })();
      // What a viewer is told. Screens with the same `sound` carry the same one, so only one plays it.
      const info = {
        id: screenId,
        label: room.freeLabel(surface),
        kind: kind === "camera" ? "webcam" : surface === "Tela" ? "monitor" : "window",
        sound: audioTrack ? sound : "",
      };

      const peers = new Map(); // id -> { id, name, cid, pc, videoSender, connected, discTimer, handshakeTimer }
      let stopped = false;
      let sfuPc = null;
      let sfuDiscTimer = null;
      let sfuOk = false;
      const sigUrl = (typeof window.SIGNAL_URL === "string" && window.SIGNAL_URL) || "wss://sinal.instscreen.com.br";
      if (window.instscreenSfu) {
        window.instscreenSfu.sfuHealth(sigUrl).then(h => { sfuOk = !!(h.sfu && h.budget_ok); }).catch(() => {});
      }

      const canSfu = () => sfuOk && window.instscreenE2ee && window.instscreenE2ee.supportsEncodedTransform && window.instscreenE2ee.supportsEncodedTransform();

      // --- relay: one encrypted copy goes to the SFU, which fans it out ---
      const relayViewers = new Map(); // id -> { id, name, cid, session, since, confirmed }
      const { isBanned } = room;
      const joining = new Set(); // on this screen
      let sfuWorker = null; // one for the whole share: its counters must never restart
      let mediaKey = keys.mediaKey, keyRotated = keys.own; // rotated: not the one in the link
      let publishing = null, publishedAt = 0;
      let republishTimer = null, republishDelay = 1000;
      let relayIdleSince = 0, pollTicks = 0, pollBusy = false, publisherGone = 0;

      const dropPublisher = () => {
        const pc = sfuPc;
        sfuPc = null;
        clearTimeout(sfuDiscTimer);
        sfuDiscTimer = null;
        if (pc) { try { pc.onconnectionstatechange = null; pc.close(); } catch {} }
      };

      // Someone is still watching through the relay: keep trying until it is back.
      const scheduleRepublish = delay => {
        if (stopped || republishTimer || !relayViewers.size) return;
        republishTimer = setTimeout(async () => {
          republishTimer = null;
          await ensurePublish();
          if (sfuPc) return;
          republishDelay = Math.min(republishDelay * 2, 30000);
          scheduleRepublish(republishDelay);
        }, delay);
      };

      const publisherLost = pc => {
        if (sfuPc !== pc) return;
        if (Date.now() - publishedAt > 30000) republishDelay = 1000;
        dropPublisher();
        scheduleRepublish(republishDelay);
      };

      const publish = async () => {
        const e2ee = window.instscreenE2ee, sfu = window.instscreenSfu;
        const pc = new RTCPeerConnection(e2ee.sframeRtcConfig(ICE));
        try {
          if (!sfuWorker) sfuWorker = e2ee.e2eeWorker(mediaKey);
          const vt = pc.addTransceiver(videoTrack, { direction: "sendonly" });
          preferH264(vt);
          const senders = [vt.sender];
          if (audioTrack) senders.push(pc.addTransceiver(audioTrack, { direction: "sendonly" }).sender);
          for (const s of senders) {
            // Never publish in the clear: without the encryption hook there is no relay.
            if (!e2ee.attachSenderE2ee(s, sfuWorker)) throw new Error("navegador sem cifra para o relé");
          }
          await pc.setLocalDescription(await pc.createOffer());
          await waitGathering(pc, 2500);
          const tracks = pc.getTransceivers().map(t => ({
            location: "local",
            mid: t.mid,
            trackName: t.sender && t.sender.track && t.sender.track.kind === "audio" ? "audio" : "video",
          }));
          const minted = await sfu.sfuFetch(sigUrl, keys.room, {
            action: "publish",
            answerHash: await sfu.sfuAuthHash(keys.room, keys.token),
            sessionDescription: { type: pc.localDescription.type, sdp: pc.localDescription.sdp },
            tracks,
          }, 12000, keys.secret);
          await pc.setRemoteDescription(minted.sessionDescription);
          // Viewers are only sent to the relay once it is really receiving.
          await new Promise((resolve, reject) => {
            const timer = setTimeout(() => reject(new Error("relé não conectou")), 8000);
            const check = () => {
              const st = pc.connectionState;
              if (st === "connected") { clearTimeout(timer); resolve(); }
              else if (st === "failed" || st === "closed") { clearTimeout(timer); reject(new Error("relé caiu")); }
            };
            pc.onconnectionstatechange = check;
            check();
          });
          if (stopped) throw new Error("transmissão encerrada");
          setSenderLimits(vt.sender, preset.kbps * 1000);
          pc.onconnectionstatechange = () => {
            const st = pc.connectionState;
            clearTimeout(sfuDiscTimer);
            sfuDiscTimer = null;
            if (st === "failed" || st === "closed") publisherLost(pc);
            else if (st === "disconnected") {
              sfuDiscTimer = setTimeout(() => { sfuDiscTimer = null; if (pc.connectionState !== "connected") publisherLost(pc); }, 5000);
            }
          };
          sfuPc = pc;
          publishedAt = Date.now();
          relayIdleSince = 0;
          publisherGone = 0;
        } catch (e) {
          try { pc.onconnectionstatechange = null; pc.close(); } catch {}
          throw e;
        }
      };

      const ensurePublish = async () => {
        if (stopped || sfuPc || !canSfu() || !window.instscreenSfu) return;
        if (!publishing) {
          const keyAtStart = mediaKey;
          publishing = publish()
            .catch(e => { console.warn("[relay]", (e && e.message) || e); })
            .finally(() => {
              publishing = null;
              // Someone was removed while we were connecting: they may hold a session on this one.
              if (keyAtStart !== mediaKey && sfuPc) { dropPublisher(); scheduleRepublish(0); }
            });
        }
        await publishing;
      };

      // The removed person knows the current key: change it and publish again. The SFU drops
      // everybody and the others come back by themselves with the new key.
      const rotateMediaKey = () => {
        mediaKey = window.relayRandomId(32);
        keyRotated = true;
        if (sfuWorker) window.instscreenE2ee.setE2eeKey(sfuWorker, mediaKey);
        dropPublisher();
        clearTimeout(republishTimer);
        republishTimer = null;
        scheduleRepublish(0);
      };

      // Who is really still on the relay? We have no connection to them, only the SFU knows.
      const pollRelay = async () => {
        if (stopped || pollBusy) return;
        if (relayViewers.size || joining.size || publishing) relayIdleSince = 0;
        else if (sfuPc) {
          // Nobody watching through the relay for 2 min: stop uploading to it.
          if (!relayIdleSince) relayIdleSince = Date.now();
          else if (Date.now() - relayIdleSince > 120000) { relayIdleSince = 0; dropPublisher(); }
        }
        if (!relayViewers.size || ++pollTicks < 10) return;
        pollTicks = 0;
        pollBusy = true;
        try {
          const st = await window.instscreenSfu.sfuFetch(sigUrl, keys.room, {
            action: "status",
            sessions: [...relayViewers.values()].map(v => v.session),
          }, 8000, keys.secret);
          if (stopped) return;
          let changed = false;
          for (const v of [...relayViewers.values()]) {
            const s = st.sessions && st.sessions[v.session];
            if (s === "connected") v.confirmed = Date.now();
            else if (s === "gone" || s === "closed" || s === "failed"
              || ((s === "new" || s === "connecting") && Date.now() - v.since > 45000)) {
              relayViewers.delete(v.id);
              changed = true;
            }
          }
          const gone = st.publisher === "gone" || st.publisher === "closed" || st.publisher === "failed";
          publisherGone = sfuPc && gone ? publisherGone + 1 : 0;
          if (publisherGone >= 2) { publisherGone = 0; publisherLost(sfuPc); }
          if (changed) { lastStats.viewers = viewersList().length; notify(); }
        } catch {
          // Older Worker or a network hiccup: we just know nothing new.
        } finally {
          pollBusy = false;
        }
      };

      const viewersList = () => [
        ...[...peers.values()].filter(p => p.connected),
        ...relayViewers.values(),
      ].map(p => ({ id: p.id, name: p.name }));

      let statsBusy = false;
      let prevBytes = 0, prevTs = 0, statsSource = null;
      let lastStats = {
        viewers: 0,
        codec: "H264",
        encoderImpl: "",
        hwStatus: "unknown",
        fps: 0,
        kbps: 0,
        w: 0,
        h: 0,
      };

      const notify = () => {
        if (!stopped && typeof opts.onChange === "function") {
          try { opts.onChange(controller); } catch {}
        }
      };

      const setSenderLimits = (sender, bps) => {
        try {
          const params = sender.getParameters();
          if (!params.encodings || !params.encodings.length) params.encodings = [{}];
          params.encodings[0].maxBitrate = bps;
          params.encodings[0].maxFramerate = preset.fps;
          params.degradationPreference = "maintain-framerate";
          sender.setParameters(params).catch(() => {});
        } catch {}
      };

      const applyBitrates = () => {
        const active = Math.max(1, [...peers.values()].filter(p => p.connected).length);
        // Browser encodes per-peer: keep total bitrate bounded so CPU/GPU and upload stay usable.
        const perPeerBps = Math.max(400_000, Math.round((preset.kbps * 1000) / Math.max(1, Math.min(active, 3))));
        for (const p of peers.values()) {
          if (p.videoSender) setSenderLimits(p.videoSender, perPeerBps);
        }
      };

      const removePeer = id => {
        const p = peers.get(id);
        if (!p) return;
        clearTimeout(p.discTimer);
        clearTimeout(p.handshakeTimer);
        peers.delete(id);
        try { p.pc.onconnectionstatechange = null; p.pc.close(); } catch {}
        lastStats.viewers = viewersList().length;
        if (!stopped) {
          applyBitrates();
          notify();
        }
      };

      const handleOffer = async body => {
        if (body.sfu_answer) {
          if (!body.sessionId || !body.sessionDescription) {
            return { error: "sessionId e sessionDescription obrigatórios." };
          }
          // Removed, or replaced by a newer attempt, in the meantime.
          if (![...relayViewers.values()].some(v => v.session === body.sessionId)) {
            return { error: "A conexão demorou demais. Tente de novo." };
          }
          try {
            await window.instscreenSfu.sfuFetch(sigUrl, keys.room, {
              action: "answer",
              sessionId: body.sessionId,
              sessionDescription: body.sessionDescription,
            }, 12000, keys.secret);
            return { ok: true };
          } catch (e) {
            return { error: (e && e.message) || "Não deu para conectar. Tente de novo." };
          }
        }
        if (!body.sdp || !body.sdp.sdp) return { error: "Oferta SDP inválida." };
        const name = cleanName(body.name);
        const cid = cleanCid(body.cid);
        const refused = room.refusal(screenId, cid, name);
        if (refused) return { error: refused };
        // The seat is held until they are on a list.
        const seat = { cid, name, screen: screenId };
        joining.add(seat);
        room.joining.add(seat);
        const seated = () => { joining.delete(seat); room.joining.delete(seat); };
        try {
          return await admitted(body, name, cid, seated);
        } finally {
          seated();
        }
      };

      const admitted = async (body, name, cid, seated) => {
        const incoming = peers.size + relayViewers.size + 1;
        if (!sfuOk && window.instscreenSfu) {
          try {
            const h = await window.instscreenSfu.sfuHealth(sigUrl);
            sfuOk = !!(h.sfu && h.budget_ok);
          } catch {}
        }
        const plan = window.instscreenSfu ? window.instscreenSfu.sfuPlan(incoming, canSfu()) : { publish: false, switchNew: false };
        const wantsRelay = (plan.switchNew || body.fallback) && body.sframe !== false && !body.force_p2p;
        if (wantsRelay) await ensurePublish();
        // An older viewer cannot be told a changed key: it gets a direct connection.
        if (wantsRelay && sfuPc && (!keyRotated || body.mk >= 1)) {
          try {
            const minted = await window.instscreenSfu.sfuFetch(sigUrl, keys.room, { action: "play" }, 12000, keys.secret);
            if (stopped) return { error: "A transmissão terminou." };
            if (isBanned(cid, name)) return { error: room.refusal(screenId, cid, name) };
            // Re-check key rotation after the async play mint: an mk==0 client must fall back to P2P.
            if (keyRotated && !(body.mk >= 1)) {
              // Fall through to direct P2P below.
            } else if (minted && minted.sessionId && minted.sessionDescription) {
              const now = Date.now();
              const old = [...relayViewers.values()].find(v => sameViewer(cid, name, v));
              const v = old || { id: room.nextId(), relayed: true };
              Object.assign(v, { name, cid, session: minted.sessionId, since: now, confirmed: now });
              relayViewers.set(v.id, v);
              seated();
              // Their direct attempt, if any, is over.
              for (const p of [...peers.values()]) if (!p.connected && sameViewer(cid, name, p)) removePeer(p.id);
              lastStats.viewers = viewersList().length;
              notify();
              const res = {
                relay: true,
                sessionId: minted.sessionId,
                sessionDescription: minted.sessionDescription,
              };
              if (keyRotated) res.mk = mediaKey;
              return res;
            }
          } catch {}
        }
        if (stopped) return { error: "A transmissão terminou." };
        // Re-check ban before P2P fallback: the viewer may have been kicked during ensurePublish/play.
        if (isBanned(cid, name)) return { error: room.refusal(screenId, cid, name) };
        // A direct reconnect with the same viewer id replaces their previous direct peer.
        if (cid) {
          for (const p of [...peers.values()]) {
            if (p.cid === cid) removePeer(p.id);
          }
        }
        const id = room.nextId();
        const pc = new RTCPeerConnection({ iceServers: ICE });
        const peer = { id, name, cid, pc, videoSender: null, connected: false, discTimer: null, handshakeTimer: null };
        peers.set(id, peer);
        seated();

        pc.onconnectionstatechange = () => {
          const st = pc.connectionState;
          if (st === "connected") {
            clearTimeout(peer.discTimer);
            peer.discTimer = null;
            clearTimeout(peer.handshakeTimer);
            peer.handshakeTimer = null;
            if (!peer.connected) {
              peer.connected = true;
              lastStats.viewers = viewersList().length;
              // They moved from the relay to a direct connection.
              for (const v of [...relayViewers.values()]) if (sameViewer(cid, name, v)) relayViewers.delete(v.id);
              lastStats.viewers = viewersList().length;
              applyBitrates();
              notify();
            }
          } else if (st === "failed" || st === "closed") {
            removePeer(id);
          } else if (st === "disconnected") {
            clearTimeout(peer.discTimer);
            peer.discTimer = setTimeout(() => {
              if (pc.connectionState !== "connected") removePeer(id);
            }, 5000);
          }
        };

        try {
          await pc.setRemoteDescription(body.sdp);
          let hasVideo = false;
          for (const t of pc.getTransceivers()) {
            const k = (t.receiver && t.receiver.track && t.receiver.track.kind) || "";
            if (k === "video" && !hasVideo) {
              hasVideo = true;
              t.direction = "sendonly";
              await t.sender.replaceTrack(videoTrack);
              preferH264(t);
              peer.videoSender = t.sender;
            } else if (k === "audio") {
              if (audioTrack) {
                t.direction = "sendonly";
                await t.sender.replaceTrack(audioTrack);
              } else {
                t.direction = "inactive";
              }
            }
          }
          if (!hasVideo) {
            const t = pc.addTransceiver(videoTrack, { direction: "sendonly" });
            preferH264(t);
            peer.videoSender = t.sender;
          }
          const ans = await pc.createAnswer();
          await pc.setLocalDescription(ans);
          await waitGathering(pc, 2500);
          applyBitrates();
          // Clean up un-connected peers after 25s so failed handshakes never leak slots.
          if (!stopped && !peer.connected && peers.get(id) === peer) {
            peer.handshakeTimer = setTimeout(() => {
              peer.handshakeTimer = null;
              const cur = peers.get(id);
              if (cur && !cur.connected) removePeer(id);
            }, 25000);
          }
          return { answer: { type: "answer", sdp: pc.localDescription.sdp } };
        } catch (e) {
          removePeer(id);
          return { error: (e && e.message) || "Não deu para conectar você. Tente de novo." };
        }
      };

      const drop = who => {
        for (const p of [...peers.values()]) if (who(p)) removePeer(p.id);
        const out = [...relayViewers.values()].filter(who);
        if (!out.length) return;
        for (const v of out) relayViewers.delete(v.id);
        rotateMediaKey();
        lastStats.viewers = viewersList().length;
        notify();
      };

      try {
        await room.add({ info, offer: handleOffer, direct: () => [...peers.values()], relayed: () => [...relayViewers.values()], drop });
      } catch (e) {
        room.remove(screenId);
        stream.getTracks().forEach(t => t.stop());
        throw e;
      }

      const statTimer = setInterval(async () => {
        if (stopped) return;
        pollRelay();
        if (statsBusy) return;
        const direct = [...peers.values()].find(p => p.connected);
        const source = direct ? direct.pc : (relayViewers.size ? sfuPc : null);
        if (source !== statsSource) { statsSource = source; prevBytes = 0; prevTs = 0; }
        const viewers = viewersList().length;
        if (!source) {
          const changed = prevBytes !== 0 || prevTs !== 0 || lastStats.fps !== 0 || lastStats.kbps !== 0 || lastStats.viewers !== viewers;
          prevBytes = 0; prevTs = 0;
          lastStats.viewers = viewers; lastStats.fps = 0; lastStats.kbps = 0;
          if (changed) notify();
          return;
        }
        statsBusy = true;
        try {
          const rep = await source.getStats();
          if (stopped) return;
          let out = null, codec = null;
          rep.forEach(s => { if (s.type === "outbound-rtp" && s.kind === "video") out = s; });
          if (out && out.codecId) codec = rep.get(out.codecId);
          if (out) {
            const now = performance.now();
            const kbps = prevTs && out.bytesSent >= prevBytes
              ? Math.round(((out.bytesSent - prevBytes) * 8) / Math.max(1, now - prevTs))
              : lastStats.kbps;
            prevBytes = out.bytesSent || 0;
            prevTs = now;
            const impl = out.encoderImplementation || "";
            const nextStats = {
              viewers,
              codec: codec && codec.mimeType ? codec.mimeType.replace("video/", "") : "H264",
              encoderImpl: impl,
              hwStatus: classifyEncoder(impl, out.powerEfficientEncoder),
              fps: Math.round(out.framesPerSecond || 0),
              kbps,
              w: out.frameWidth || 0,
              h: out.frameHeight || 0,
            };
            const changed = nextStats.viewers !== lastStats.viewers
              || nextStats.codec !== lastStats.codec
              || nextStats.encoderImpl !== lastStats.encoderImpl
              || nextStats.hwStatus !== lastStats.hwStatus
              || nextStats.fps !== lastStats.fps
              || nextStats.kbps !== lastStats.kbps
              || nextStats.w !== lastStats.w
              || nextStats.h !== lastStats.h;
            lastStats = nextStats;
            if (changed) notify();
          }
        } catch {} finally {
          statsBusy = false;
        }
      }, 2000);

      const stop = () => {
        if (stopped) return;
        stopped = true;
        clearInterval(statTimer);
        try { videoTrack.removeEventListener("ended", stop); } catch {}
        stream.getTracks().forEach(t => { try { t.stop(); } catch {} });
        room.remove(screenId);
        clearTimeout(republishTimer);
        dropPublisher();
        relayViewers.clear();
        if (sfuWorker) { try { sfuWorker.terminate(); } catch {} sfuWorker = null; }
        for (const id of [...peers.keys()]) removePeer(id);
        if (typeof opts.onEnd === "function") {
          try { opts.onEnd(controller); } catch {}
        }
      };

      videoTrack.addEventListener("ended", stop, { once: true });

      const controller = {
        id: screenId,
        room,
        mode: "browser",
        kind,
        label: info.label,
        link: room.link,
        preset,
        stream,
        hasAudio: !!audioTrack,
        viewers: viewersList,
        viewerCount: () => viewersList().length,
        getStats: () => Object.assign({}, lastStats),
        kick: room.kick,
        stop,
      };
      notify();
      // It can end while the link was being made, before anybody was listening.
      if (videoTrack.readyState === "ended") {
        stop();
        throw new Error("Essa tela foi fechada antes de o link ficar pronto. Tente de novo.");
      }
      return controller;
    },
  };
})();
