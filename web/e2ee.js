"use strict";
// SFrame-style media E2EE (must match src/media/e2ee.rs). Used on the SFU path only.
// P2P stays DTLS-SRTP without this layer so older browsers still work.
// Wrapped: pages load it next to relay.js, and two scripts cannot declare the same top-level name.
(() => {
const te = new TextEncoder();
const VERSION = 1;
/** Video SFrame version (0b1110_0001): top 3 bits `111` parse as H.264 Exp-Golomb
 * `first_mb_in_slice=0, slice_type=0, pps_id=0` so Chromium never drops single-packet or STAP-A frames. */
const VIDEO_VERSION = 0xe1;

/** Encrypted NALs per frame: the index is part of the nonce and 0xff belongs to audio. */
const MAX_NAL_IDX = 0xfe;

function encryptsNalType(t) { return t >= 1 && t <= 6; }
/** Parameter sets, delimiters, filler, SVC prefix. Anything else could be picture data: refuse the frame. */
function clearNal(nal) {
  const t = nal[0] & 0x1f;
  return nal.length === 1 || (t >= 7 && t <= 15);
}

async function mediaKey(token) {
  const h = await crypto.subtle.digest("SHA-256", te.encode("instscreen-sframe-v1:" + token));
  return crypto.subtle.importKey("raw", h, "AES-GCM", false, ["encrypt", "decrypt"]);
}

function epbEncode(src) {
  // Worst case adds 1 byte per 2 bytes (all zeros); allocate exact ceiling once (zero Array GC).
  const out = new Uint8Array(src.length + (src.length >> 1) + 1);
  let j = 0, zeros = 0;
  for (let i = 0; i < src.length; i++) {
    const b = src[i];
    if (zeros >= 2 && b <= 3) { out[j++] = 0x03; zeros = 0; }
    out[j++] = b;
    zeros = b === 0 ? zeros + 1 : 0;
  }
  return out.subarray(0, j);
}

function epbDecode(src) {
  const out = new Uint8Array(src.length);
  let j = 0, zeros = 0;
  for (let i = 0; i < src.length; i++) {
    const b = src[i];
    if (zeros >= 2 && b === 3 && i + 1 < src.length && src[i + 1] <= 3) { zeros = 0; continue; }
    out[j++] = b;
    zeros = b === 0 ? zeros + 1 : 0;
  }
  return out.subarray(0, j);
}

function nonce(counter, nalIdx) {
  const n = new Uint8Array(12);
  const v = BigInt(counter);
  for (let i = 7; i >= 0; i--) n[i] = Number((v >> BigInt((7 - i) * 8)) & 0xffn);
  n[8] = nalIdx & 0xff;
  return n;
}

async function seal(key, n, aad, plain) {
  const ct = new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv: n, additionalData: aad, tagLength: 128 }, key, plain));
  return ct; // ciphertext||tag
}

async function open(key, n, aad, sealed) {
  try {
    return new Uint8Array(await crypto.subtle.decrypt({ name: "AES-GCM", iv: n, additionalData: aad, tagLength: 128 }, key, sealed));
  } catch { return null; }
}

async function protectPayload(key, header, counter, nalIdx, plain) {
  const aad = new Uint8Array([VIDEO_VERSION, header]);
  const sealed = await seal(key, nonce(counter, nalIdx), aad, plain);
  const inner = new Uint8Array(1 + 8 + sealed.length);
  inner[0] = VIDEO_VERSION;
  const v = BigInt(counter);
  for (let i = 7; i >= 0; i--) inner[1 + i] = Number((v >> BigInt((7 - i) * 8)) & 0xffn);
  inner.set(sealed, 9);
  const blob = epbEncode(inner);
  const out = new Uint8Array(blob.length + 1);
  out.set(blob);
  out[blob.length] = 0x80; // RBSP stop so Annex-B padding strip cannot eat GCM zeros
  return out;
}

async function unprotectPayload(key, header, nalIdx, blob) {
  let end = blob.length;
  while (end > 0 && blob[end - 1] === 0) end--;
  if (end < 1 || blob[end - 1] !== 0x80) return null;
  const inner = epbDecode(blob.subarray(0, end - 1));
  if (inner.length < 1 + 8 + 16) return null;
  const ver = inner[0];
  if (ver !== VERSION && ver !== VIDEO_VERSION) return null;
  let counter = 0n;
  for (let i = 0; i < 8; i++) counter = (counter << 8n) | BigInt(inner[1 + i]);
  const aad = new Uint8Array([ver, header]);
  return open(key, nonce(counter, nalIdx), aad, inner.subarray(9));
}

function findStart(data, from) {
  const len = data.length;
  let i = from;
  while (i + 3 <= len) {
    const b2 = data[i + 2];
    if (b2 > 1) i += 3;
    else if (b2 === 1) {
      if (data[i] === 0 && data[i + 1] === 0) return i;
      i += 3;
    } else i += 1;
  }
  return -1;
}

/** stealZeroPrefix: true for clear Annex-B; false for SFrame ciphertext (do not steal a trailing 0x00). */
function annexBNals(data, stealZeroPrefix) {
  const out = [];
  let sc = findStart(data, 0);
  if (sc < 0) return out;
  for (;;) {
    const four = (stealZeroPrefix || out.length === 0) && sc >= 1 && data[sc - 1] === 0;
    const scLen = four ? 4 : 3;
    const scStart = sc + 3 - scLen;
    const payloadStart = sc + 3;
    const next = findStart(data, payloadStart);
    let e = next < 0 ? data.length : next;
    if (stealZeroPrefix && next >= 0) {
      while (e > payloadStart && data[e - 1] === 0) e--;
    }
    if (payloadStart < e) out.push({ sc: data.subarray(scStart, payloadStart), nal: data.subarray(payloadStart, e) });
    if (next < 0) break;
    sc = next;
  }
  return out;
}

function concat(parts) {
  let n = 0;
  for (const p of parts) n += p.length;
  const o = new Uint8Array(n);
  let i = 0;
  for (const p of parts) { o.set(p, i); i += p.length; }
  return o;
}

async function protectAnnexB(key, au, counter) {
  const nals = annexBNals(au, true);
  if (!nals.length) return null;
  const parts = [];
  let idx = 0;
  let first = true;
  for (const { sc, nal } of nals) {
    parts.push(first ? sc : new Uint8Array([0, 0, 1]));
    first = false;
    if (!nal.length) continue;
    const header = nal[0], ty = header & 0x1f;
    if (encryptsNalType(ty) && nal.length > 1) {
      if (idx >= MAX_NAL_IDX) return null;
      parts.push(new Uint8Array([header]));
      parts.push(await protectPayload(key, header, counter, idx, nal.subarray(1)));
      idx++;
    } else if (clearNal(nal)) parts.push(nal);
    else return null;
  }
  return concat(parts);
}

async function unprotectAnnexB(key, au) {
  const nals = annexBNals(au, false);
  if (!nals.length) return null;
  const parts = [];
  let idx = 0;
  for (const { sc, nal } of nals) {
    parts.push(sc);
    if (!nal.length) continue;
    const header = nal[0], ty = header & 0x1f;
    if (encryptsNalType(ty) && nal.length > 1) {
      if (idx >= MAX_NAL_IDX) return null;
      const plain = await unprotectPayload(key, header, idx, nal.subarray(1));
      if (!plain) return null;
      parts.push(new Uint8Array([header]));
      parts.push(plain);
      idx++;
    } else if (clearNal(nal)) parts.push(nal);
    else return null;
  }
  return concat(parts);
}

function avccNals(data) {
  const out = [];
  let i = 0;
  const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
  while (i + 4 <= data.length) {
    const n = view.getUint32(i);
    i += 4;
    if (i + n > data.length) return null;
    out.push(data.subarray(i, i + n));
    i += n;
  }
  return i === data.length ? out : null;
}

async function protectAvcc(key, data, counter) {
  const nals = avccNals(data);
  if (!nals) return null;
  const parts = [];
  let idx = 0;
  for (const nal of nals) {
    let body;
    if (nal.length && encryptsNalType(nal[0] & 0x1f) && nal.length > 1) {
      if (idx >= MAX_NAL_IDX) return null;
      const prot = await protectPayload(key, nal[0], counter, idx, nal.subarray(1));
      body = concat([new Uint8Array([nal[0]]), prot]);
      idx++;
    } else if (!nal.length || clearNal(nal)) body = nal;
    else return null;
    const hdr = new Uint8Array(4);
    new DataView(hdr.buffer).setUint32(0, body.length);
    parts.push(hdr, body);
  }
  return concat(parts);
}

async function unprotectAvcc(key, data) {
  const nals = avccNals(data);
  if (!nals) return null;
  const parts = [];
  let idx = 0;
  for (const nal of nals) {
    let body;
    if (nal.length && encryptsNalType(nal[0] & 0x1f) && nal.length > 1) {
      if (idx >= MAX_NAL_IDX) return null;
      const plain = await unprotectPayload(key, nal[0], idx, nal.subarray(1));
      if (!plain) return null;
      body = concat([new Uint8Array([nal[0]]), plain]);
      idx++;
    } else if (!nal.length || clearNal(nal)) body = nal;
    else return null;
    const hdr = new Uint8Array(4);
    new DataView(hdr.buffer).setUint32(0, body.length);
    parts.push(hdr, body);
  }
  return concat(parts);
}

function looksAnnexB(data) {
  return data.length >= 4 && data[0] === 0 && data[1] === 0 && ((data[2] === 0 && data[3] === 1) || data[2] === 1);
}

async function protectVideo(key, data, counter) {
  return looksAnnexB(data) ? protectAnnexB(key, data, counter) : protectAvcc(key, data, counter);
}

async function unprotectVideo(key, data) {
  return looksAnnexB(data) ? unprotectAnnexB(key, data) : unprotectAvcc(key, data);
}

async function protectOpus(key, pkt, counter) {
  const aad = new Uint8Array([VERSION, 0xff]);
  const sealed = await seal(key, nonce(counter, 0xff), aad, pkt);
  const out = new Uint8Array(1 + 8 + sealed.length);
  out[0] = VERSION;
  const v = BigInt(counter);
  for (let i = 7; i >= 0; i--) out[1 + i] = Number((v >> BigInt((7 - i) * 8)) & 0xffn);
  out.set(sealed, 9);
  return out;
}

async function unprotectOpus(key, pkt) {
  if (pkt.length < 1 + 8 + 16 || pkt[0] !== VERSION) return null;
  let counter = 0n;
  for (let i = 0; i < 8; i++) counter = (counter << 8n) | BigInt(pkt[1 + i]);
  const aad = new Uint8Array([VERSION, 0xff]);
  return open(key, nonce(counter, 0xff), aad, pkt.subarray(9));
}

function supportsEncodedTransform() {
  return typeof RTCRtpScriptTransform === "function"
    || (typeof RTCRtpSender !== "undefined" && RTCRtpSender.prototype && typeof RTCRtpSender.prototype.createEncodedStreams === "function");
}

/** RTCPeerConnection options for a connection whose media goes through this layer. */
function sframeRtcConfig(iceServers) {
  // Older Chromium only allows createEncodedStreams() when this is asked for up front.
  return typeof RTCRtpScriptTransform === "function" ? { iceServers } : { iceServers, encodedInsertableStreams: true };
}

/** False = this sender would send in the clear: do not use the connection. */
function attachSenderE2ee(sender, worker) {
  if (!sender) return false;
  if (typeof RTCRtpScriptTransform === "function") {
    sender.transform = new RTCRtpScriptTransform(worker, { role: "encrypt", kind: (sender.track && sender.track.kind) || "video" });
    return true;
  }
  if (typeof sender.createEncodedStreams === "function") {
    const streams = sender.createEncodedStreams();
    worker.postMessage(
      { type: "pipe", role: "encrypt", kind: (sender.track && sender.track.kind) || "video", streams },
      [streams.readable, streams.writable],
    );
    return true;
  }
  return false;
}

function attachReceiverE2ee(receiver, worker) {
  if (!receiver) return false;
  if (typeof RTCRtpScriptTransform === "function") {
    receiver.transform = new RTCRtpScriptTransform(worker, { role: "decrypt", kind: (receiver.track && receiver.track.kind) || "video" });
    return true;
  }
  if (typeof receiver.createEncodedStreams === "function") {
    const streams = receiver.createEncodedStreams();
    worker.postMessage(
      { type: "pipe", role: "decrypt", kind: (receiver.track && receiver.track.kind) || "video", streams },
      [streams.readable, streams.writable],
    );
    return true;
  }
  return false;
}

function e2eeWorker(token) {
  const w = new Worker("e2ee-transform.js");
  setE2eeKey(w, token);
  return w;
}

function setE2eeKey(worker, token) {
  worker.postMessage({ type: "key", token });
}

const api = {
  mediaKey, epbEncode, epbDecode, protectVideo, unprotectVideo, protectOpus, unprotectOpus,
  protectAnnexB, unprotectAnnexB, encryptsNalType, supportsEncodedTransform, VERSION,
  attachSenderE2ee, attachReceiverE2ee, e2eeWorker, setE2eeKey, sframeRtcConfig,
};
globalThis.instscreenE2ee = api;
if (typeof window !== "undefined") window.instscreenE2ee = api;
})();
