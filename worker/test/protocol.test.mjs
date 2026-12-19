import test from "node:test";
import assert from "node:assert/strict";
import {
  parseRoomId,
  parseRole,
  parseEnvelope,
  encodeEnvelope,
  aadHost,
  aadViewer,
  estimateEgressBytes,
  monthKey,
  corsHeaders,
  ROOM_RE,
} from "../src/protocol.js";

test("parseRoomId accepts opaque route ids and rejects junk", () => {
  assert.equal(parseRoomId("/r/Abcd2345"), "Abcd2345");
  assert.equal(parseRoomId("/r/abcdefghij"), "abcdefghij");
  assert.equal(parseRoomId("/r/ab"), "ab");
  assert.equal(parseRoomId("/r/not valid"), "not valid");
  assert.equal(parseRoomId("/health"), null);
  assert.equal(parseRoomId("/r/ab/cd"), null);
  assert.ok(ROOM_RE.test("7Kq2mxP9aa"));
  assert.ok(!ROOM_RE.test("../etc"));
  assert.ok(!ROOM_RE.test("ab"));
  assert.ok(!ROOM_RE.test("not valid"));
});

test("parseRole requires host or viewer+vid", () => {
  assert.deepEqual(parseRole(new URL("https://x/r/aaaa?role=host")), { role: "host", vid: null });
  assert.deepEqual(parseRole(new URL("https://x/r/aaaa?role=viewer&vid=deadbeef")), {
    role: "viewer",
    vid: "deadbeef",
  });
  assert.equal(parseRole(new URL("https://x/r/aaaa")).error, "role=host|viewer obrigatório");
  assert.equal(parseRole(new URL("https://x/r/aaaa?role=viewer")).error, "vid inválido");
});

test("parseEnvelope only forwards opaque hex ciphertext", () => {
  const p = "aa".repeat(28);
  assert.deepEqual(parseEnvelope(JSON.stringify({ v: "abc123", p })), { v: "abc123", p });
  assert.equal(parseEnvelope("ping").ping, true);
  assert.equal(parseEnvelope("{").error, "json inválido");
  assert.equal(parseEnvelope(JSON.stringify({ v: "abc", p: "hello" })).error, "p inválido");
  assert.equal(parseEnvelope(JSON.stringify({ v: "abc", p: "zz" })).error, "p inválido");
  assert.equal(parseEnvelope(JSON.stringify({ v: "../x", p })).error, "v inválido");
  const round = JSON.parse(encodeEnvelope("abc123", p));
  assert.deepEqual(round, { v: "abc123", p });
});

test("v3 AAD is bound to the route id the server already sees", () => {
  assert.equal(aadHost("sala1"), "instscreen/v3/sala1/h");
  assert.equal(aadViewer("sala1", "aa"), "instscreen/v3/sala1/v/aa");
  assert.notEqual(aadHost("sala1"), aadHost("sala2"));
});

test("budget estimate is bitrate × time × viewers, in bytes", () => {
  // 6 Mbps × 2 h × 5 viewers = 27 GB
  const bytes = estimateEgressBytes(6000, 2 * 3600, 5);
  assert.equal(bytes, 27e9);
  assert.equal(estimateEgressBytes(0, 10, 10), 0);
  assert.equal(estimateEgressBytes(-1, 10, 1), 0);
  assert.match(monthKey(new Date("2026-12-14T00:00:00Z")), /^2026-12$/);
});

test("CORS reflects a real Origin and does not leak credentials", () => {
  const h = corsHeaders("https://instscreen.com.br");
  assert.equal(h["Access-Control-Allow-Origin"], "https://instscreen.com.br");
  assert.match(h["Access-Control-Allow-Headers"], /Content-Type/);
  assert.ok(!("Access-Control-Allow-Credentials" in h));
  const echoed = corsHeaders("https://instscreen.com.br", "content-type, accept");
  assert.equal(echoed["Access-Control-Allow-Headers"], "content-type, accept");
});
