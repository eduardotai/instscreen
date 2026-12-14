"use strict";
// Dedicated worker for RTCRtpScriptTransform / encoded streams. Must stay in sync with e2ee.js.
importScripts("e2ee.js");

let key = null;
let videoCtr = 0;
let audioCtr = 0;

async function ensureKey(token) {
  key = await self.instscreenE2ee.mediaKey(token);
}

async function rewrite(frame, role, kind) {
  if (!key) return frame;
  const data = new Uint8Array(frame.data);
  let out;
  if (kind === "audio") {
    out = role === "encrypt"
      ? await self.instscreenE2ee.protectOpus(key, data, audioCtr++)
      : await self.instscreenE2ee.unprotectOpus(key, data);
  } else {
    out = role === "encrypt"
      ? await self.instscreenE2ee.protectVideo(key, data, videoCtr++)
      : await self.instscreenE2ee.unprotectVideo(key, data);
  }
  if (!out) return null;
  frame.data = out.buffer.slice(out.byteOffset, out.byteOffset + out.byteLength);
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
  readable.pipeThrough(ts).pipeTo(writable);
}

self.onrtctransform = (event) => {
  const { readable, writable, options } = event.transformer;
  pump(readable, writable, options.role || "decrypt", options.kind || "video");
};

self.onmessage = async (ev) => {
  const msg = ev.data || {};
  if (msg.type === "key") {
    await ensureKey(msg.token);
    return;
  }
  if (msg.type === "pipe" && msg.streams) {
    pump(msg.streams.readable, msg.streams.writable, msg.role, msg.kind);
  }
};
