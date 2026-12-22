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

    async start(opts) {
      const kind = opts.kind === "camera" ? "camera" : "screen";
      const preset = BROWSER_PRESETS[opts.preset] || BROWSER_PRESETS[kind === "camera" ? 0 : 1];
      const maxViewers = Math.max(1, Math.min(opts.maxViewers || 5, 10));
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

      const room = window.relayRandomId(10);
      const token = window.relayRandomId(22);
      const base = opts.viewerBaseUrl || viewerBaseFromLocation();
      const customBrokers = opts.customBrokers || [];
      let link = `${base}#s=${room}&k=${token}&t=${token}`;
      if (customBrokers.length === 1) link += `&b=${encodeURIComponent(customBrokers[0])}`;

      const peers = new Map(); // id -> { id, name, pc, videoSender, connected, discTimer }
      let stopped = false;
      let sfuPc = null;
      let sfuOk = false;
      const sigUrl = (typeof window.SIGNAL_URL === "string" && window.SIGNAL_URL) || "wss://sinal.instscreen.com.br";
      if (window.instscreenSfu) {
        window.instscreenSfu.sfuHealth(sigUrl).then(h => { sfuOk = !!(h.sfu && h.budget_ok); }).catch(() => {});
      }

      const canSfu = () => sfuOk && window.instscreenE2ee && window.instscreenE2ee.supportsEncodedTransform && window.instscreenE2ee.supportsEncodedTransform();

      const ensurePublish = async () => {
        if (stopped || sfuPc || !canSfu() || !window.instscreenSfu) return;
        try {
          const worker = window.instscreenE2ee.e2eeWorker(token);
          sfuPc = new RTCPeerConnection({ iceServers: ICE });
          const vt = sfuPc.addTransceiver(videoTrack, { direction: "sendonly" });
          preferH264(vt);
          window.instscreenE2ee.attachSenderE2ee(vt.sender, worker);
          if (audioTrack) {
            const at = sfuPc.addTransceiver(audioTrack, { direction: "sendonly" });
            window.instscreenE2ee.attachSenderE2ee(at.sender, worker);
          }
          await sfuPc.setLocalDescription(await sfuPc.createOffer());
          await waitGathering(sfuPc, 2500);
          const tracks = sfuPc.getTransceivers().map(t => ({
            location: "local",
            mid: t.mid,
            trackName: (t.receiver && t.receiver.track && t.receiver.track.kind) === "audio" ? "audio" : "video",
          }));
          const minted = await window.instscreenSfu.sfuFetch(sigUrl, room, {
            action: "publish",
            sessionDescription: { type: sfuPc.localDescription.type, sdp: sfuPc.localDescription.sdp },
            tracks,
          }, 12000, token);
          await sfuPc.setRemoteDescription(minted.sessionDescription);
        } catch (e) {
          try { if (sfuPc) sfuPc.close(); } catch {}
          sfuPc = null;
        }
      };
      let statsBusy = false;
      let peerSeq = 0;
      let prevBytes = 0, prevTs = 0;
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

      const applyBitrates = () => {
        const active = Math.max(1, [...peers.values()].filter(p => p.connected).length);
        // Browser encodes per-peer: keep total bitrate bounded so CPU/GPU and upload stay usable.
        const perPeerBps = Math.max(400_000, Math.round((preset.kbps * 1000) / Math.max(1, Math.min(active, 3))));
        for (const p of peers.values()) {
          if (!p.videoSender) continue;
          try {
            const params = p.videoSender.getParameters();
            if (!params.encodings || !params.encodings.length) params.encodings = [{}];
            params.encodings[0].maxBitrate = perPeerBps;
            params.encodings[0].maxFramerate = preset.fps;
            params.degradationPreference = "maintain-framerate";
            p.videoSender.setParameters(params).catch(() => {});
          } catch {}
        }
      };

      const removePeer = id => {
        const p = peers.get(id);
        if (!p) return;
        clearTimeout(p.discTimer);
        peers.delete(id);
        try { p.pc.onconnectionstatechange = null; p.pc.close(); } catch {}
        lastStats.viewers = [...peers.values()].filter(x => x.connected).length;
        if (!stopped) {
          applyBitrates();
          notify();
        }
      };

      const handleOffer = async body => {
        if (stopped) return { error: "A transmissão terminou." };
        if (!body || body.t !== token) return { error: "Esse link não vale mais. Peça um link novo para quem transmite." };
        if (body.sfu_answer) {
          if (!body.sessionId || !body.sessionDescription) {
            return { error: "sessionId e sessionDescription obrigatórios." };
          }
          try {
            await window.instscreenSfu.sfuFetch(sigUrl, room, {
              action: "answer",
              sessionId: body.sessionId,
              sessionDescription: body.sessionDescription,
            }, 12000, token);
            return { ok: true };
          } catch (e) {
            return { error: (e && e.message) || "resposta do relé recusada." };
          }
        }
        if (!body.sdp || !body.sdp.sdp) return { error: "Oferta SDP inválida." };
        if (peers.size >= maxViewers) {
          return { error: `A transmissão está cheia (até ${maxViewers} pessoas).` };
        }
        const incoming = peers.size + 1;
        if (!sfuOk && window.instscreenSfu) {
          try {
            const h = await window.instscreenSfu.sfuHealth(sigUrl);
            sfuOk = !!(h.sfu && h.budget_ok);
          } catch {}
        }
        const plan = window.instscreenSfu ? window.instscreenSfu.sfuPlan(incoming, canSfu()) : { publish: false, switchNew: false };
        if (plan.publish || plan.switchNew || body.fallback) {
          await ensurePublish();
        }
        if ((plan.switchNew || body.fallback) && sfuPc && body.sframe !== false && !body.force_p2p) {
          try {
            const minted = await window.instscreenSfu.sfuFetch(sigUrl, room, { action: "play" }, 12000, token);
            if (minted && minted.sessionId && minted.sessionDescription) {
              return {
                relay: true,
                sessionId: minted.sessionId,
                sessionDescription: minted.sessionDescription,
              };
            }
          } catch {}
        }
        const id = ++peerSeq;
        const name = String(body.name || "Amigo").trim().slice(0, 24) || "Amigo";
        const pc = new RTCPeerConnection({ iceServers: ICE });
        const peer = { id, name, pc, videoSender: null, connected: false, discTimer: null };
        peers.set(id, peer);

        pc.onconnectionstatechange = () => {
          const st = pc.connectionState;
          if (st === "connected") {
            clearTimeout(peer.discTimer);
            peer.discTimer = null;
            if (!peer.connected) {
              peer.connected = true;
              lastStats.viewers = [...peers.values()].filter(x => x.connected).length;
              applyBitrates();
              notify();
              if (window.instscreenSfu && window.instscreenSfu.sfuPlan(lastStats.viewers, canSfu()).publish) {
                ensurePublish();
              }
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
          setTimeout(() => {
            const cur = peers.get(id);
            if (cur && !cur.connected) removePeer(id);
          }, 25000);
          return { answer: { type: "answer", sdp: pc.localDescription.sdp } };
        } catch (e) {
          removePeer(id);
          return { error: (e && e.message) || "Não deu para conectar você. Tente de novo." };
        }
      };

      const relay = await window.relayHost(room, token, handleOffer, customBrokers);
      if (relay.connectedCount() === 0) {
        console.warn("[instscreen] signaling:", relay.errors());
        relay.stop();
        stream.getTracks().forEach(t => t.stop());
        throw new Error("Não deu para criar o link. Confira sua internet e tente de novo.");
      }

      const statTimer = setInterval(async () => {
        if (stopped || statsBusy) return;
        const first = [...peers.values()].find(p => p.connected);
        if (!first) {
          const changed = prevBytes !== 0 || prevTs !== 0 || lastStats.fps !== 0 || lastStats.kbps !== 0 || lastStats.viewers !== 0;
          prevBytes = 0; prevTs = 0;
          lastStats.viewers = 0; lastStats.fps = 0; lastStats.kbps = 0;
          if (changed) notify();
          return;
        }
        statsBusy = true;
        try {
          const rep = await first.pc.getStats();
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
              viewers: [...peers.values()].filter(x => x.connected).length,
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
        try { relay.stop(); } catch {}
        try { if (sfuPc) sfuPc.close(); } catch {}
        sfuPc = null;
        for (const id of [...peers.keys()]) removePeer(id);
        if (typeof opts.onEnd === "function") {
          try { opts.onEnd(controller); } catch {}
        }
      };

      videoTrack.addEventListener("ended", stop, { once: true });

      const label = kind === "camera"
        ? (videoTrack.label || "Sua câmera")
        : (videoTrack.label || "Sua tela");

      const controller = {
        id: room,
        mode: "browser",
        kind,
        label,
        link,
        preset,
        stream,
        hasAudio: !!audioTrack,
        viewers: () => [...peers.values()].filter(p => p.connected).map(p => ({ id: p.id, name: p.name })),
        viewerCount: () => [...peers.values()].filter(p => p.connected).length,
        getStats: () => Object.assign({}, lastStats),
        kick: id => removePeer(id),
        stop,
      };
      notify();
      return controller;
    },
  };
})();
