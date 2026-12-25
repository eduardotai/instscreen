"use strict";
// Dedicated worker for RTCRtpScriptTransform / encoded streams. Must stay in sync with e2ee.js.
importScripts("e2ee.js");

// Pending until the first key arrives: early frames wait for it, they never pass in the clear.
let gotKey;
let key = new Promise(resolve => { gotKey = resolve; });
// Counters live as long as this worker, across reconnects and keys: a nonce must never repeat.
let videoCtr = 0;
let audioCtr = 0;

function setKey(token) {
  key = self.instscreenE2ee.mediaKey(token);
  gotKey(key);
}

/** Null = drop the frame. */
async function rewrite(frame, role, kind) {
  const k = await key;
  if (!k) return null;
  const data = new Uint8Array(frame.data);
  let out;
  if (kind === "audio") {
    out = role === "encrypt"
      ? await self.instscreenE2ee.protectOpus(k, data, audioCtr++)
      : await self.instscreenE2ee.unprotectOpus(k, data);
  } else {
    out = role === "encrypt"
      ? await self.instscreenE2ee.protectVideo(k, data, videoCtr++)
      : await self.instscreenE2ee.unprotectVideo(k, data);
  }
  if (!out) return null;
  frame.data = out.byteOffset === 0 && out.byteLength === out.buffer.byteLength
    ? out.buffer
    : out.buffer.slice(out.byteOffset, out.byteOffset + out.byteLength);
  return frame;
}

function pump(readable, writable, role, kind) {
  const ts = new TransformStream({
    async transform(frame, controller) {
      try {
        const next = await rewrite(frame, role, kind);
        if (next) controller.enqueue(next);
        else if (typeof frame.close === "function") frame.close();
      } catch {
        if (typeof frame.close === "function") frame.close();
      }
    },
  });
  readable.pipeThrough(ts).pipeTo(writable).catch(() => {}); // the connection closed
}

self.onrtctransform = (event) => {
  const { readable, writable, options } = event.transformer;
  pump(readable, writable, options.role || "decrypt", options.kind || "video");
};

self.onmessage = (ev) => {
  const msg = ev.data || {};
  if (msg.type === "key") {
    setKey(msg.token);
    return;
  }
  if (msg.type === "pipe" && msg.streams) {
    pump(msg.streams.readable, msg.streams.writable, msg.role, msg.kind);
  }
};
