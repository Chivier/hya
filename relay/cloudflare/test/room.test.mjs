import test from "node:test";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { timingSafeEqual } from "node:crypto";
import { bytes, credit, encode, fields, frame, hash, pong, roomId, unpack, verify } from "../protocol.mjs";

// Use real crypto and the production room implementation. Only the Workers
// socket attachment and superclass interfaces are fakes.
registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "cloudflare:workers")
      return { shortCircuit: true, url: "data:text/javascript,export class DurableObject {}" };
    return next(specifier, context);
  },
});
crypto.subtle.timingSafeEqual ??= timingSafeEqual;
const { default: worker, Room } = await import("../worker.mjs");

class Socket {
  readyState = 1;
  sent = [];
  constructor(kind, attachment = {}) {
    this.serializeAttachment({ kind, sent: 0, ack: 0, until: Date.now() + 5000, ...attachment });
  }
  serializeAttachment(a) { this.state = structuredClone(a); }
  deserializeAttachment() { return structuredClone(this.state); }
  send(data) { this.sent.push(data); }
  close(code) { this.reason = code; this.readyState = 3; }
}

function group() {
  const sockets = [];
  const ctx = {
    getWebSockets: (kind) => sockets.filter(ws => !kind || ws.state.kind === kind),
    storage: { setAlarm: async () => {} },
  };
  const add = (kind, a) => {
    const ws = new Socket(kind, a);
    sockets.push(ws);
    return ws;
  };
  const wake = () => Object.assign(new Room(), { ctx });
  return { add, wake };
}
const message = (room, ws, data) => room.webSocketMessage(ws, data.buffer);
const random = () => crypto.getRandomValues(new Uint8Array(32));

async function connected() {
  const { add, wake } = group();
  const secret = random();
  const room = wake();
  const host = add("host", { epoch: "epoch", active: true, tokenHash: await hash(secret) });
  const open = add("open", { room: "test" });
  await message(room, open, frame(1, bytes(frame(1, encode("test")), frame(2, secret))));
  const id = fields(unpack(host.sent[0])[1], 1)[0];
  const accept = add("accept");
  await message(room, accept, frame(2, frame(1, id)));
  assert.deepEqual(open.sent.shift(), frame(7));
  return { room, add, wake, host, accept, open, id };
}

test("strict wire framing, heartbeat, and byte credit", () => {
  for (const n of [0, 1, 127, 128, 16384, 262144]) {
    const payload = new Uint8Array(n);
    assert.deepEqual(unpack(frame(3, payload)), [3, payload]);
  }
  for (const malformed of [[], [8], [10, 3, 0], [9, 0], [10, 0, 10, 0], [58, 255]]) {
    assert.throws(() => unpack(new Uint8Array(malformed)));
  }
  const ping = new Uint8Array([8, 136, 1]);
  assert.deepEqual(pong(ping), bytes(ping, [16, 1]));
  assert.equal(pong(pong(ping)), null);
  assert.throws(() => pong(new Uint8Array([8, 255])));
  assert.equal(credit("ack 8", 2, 9), 8);
  for (const s of ["ack 1", "ack 2", "ack 10", "ack 9e0", "ack NaN", "ack 8 "])
    assert.throws(() => credit(s, 2, 9));
});

test("registration proves the room identity and binds challenge and token hash", async () => {
  const { add, wake } = group();
  const key = await crypto.subtle.generateKey("Ed25519", true, ["sign", "verify"]);
  const pub = new Uint8Array(await crypto.subtle.exportKey("raw", key.publicKey));
  const nonce = random(), digest = random(), room = await roomId(pub);
  assert.match(room, /^[a-z2-7]{26}$/);
  const transcript = bytes(encode("hya.relay.v1/register/v2\0"), nonce, digest);
  const sig = new Uint8Array(await crypto.subtle.sign("Ed25519", key.privateKey, transcript));
  assert.equal(await verify(pub, nonce, digest, sig), true);
  assert.equal(await verify(pub, random(), digest, sig), false);
  assert.equal(await verify(pub, nonce, random(), sig), false);
  assert.equal(await verify(pub, nonce, digest, sig, true), false);
  const host = add("host", { room, nonce });
  const payload = frame(1, bytes(frame(1, pub), frame(2, sig), frame(3, digest)));
  await message(wake(), host, payload);
  assert.equal(wake().control(), host);
  const other = add("host", { room: "wrong", nonce });
  await message(wake(), other, payload);
  assert.equal(other.readyState, 3);
  assert.equal(wake().control(), host);
});

test("an active host can answer a heartbeat while verifying its token update", async () => {
  const { add, wake } = group();
  const key = await crypto.subtle.generateKey("Ed25519", true, ["sign", "verify"]);
  const pub = new Uint8Array(await crypto.subtle.exportKey("raw", key.publicKey));
  const nonce = random(), digest = random();
  const room = wake();
  const host = add("host", { active: true, until: 0, epoch: "old", pub, nonce, tokenHash: random() });
  const transcript = bytes(encode("hya.relay.v1/update-open-token/v1\0"), nonce, digest);
  const sig = new Uint8Array(await crypto.subtle.sign("Ed25519", key.privateKey, transcript));
  const pending = message(room, host, frame(3, bytes(frame(1, digest), frame(2, sig))));
  assert.equal(host.state.busy, true);
  const ping = new Uint8Array([8, 7]);
  await message(room, host, frame(2, ping));
  await pending;
  assert.equal(room.control(), host);
  assert.deepEqual(host.sent, [frame(3, pong(ping)), frame(6)]);
  assert.deepEqual(host.state.tokenHash, digest);
  assert.notEqual(host.state.epoch, "old");
  assert.ok(!host.state.busy);
});

test("hibernation keeps streams paired, duplicate Accept and bad Open cannot steal a splice", async () => {
  const { add, wake, accept, open, id } = await connected();
  const duplicate = add("accept");
  await message(wake(), duplicate, frame(2, frame(1, id)));
  assert.equal(duplicate.readyState, 3);
  const wrong = add("open", { room: "test" });
  await message(wake(), wrong, frame(1, bytes(frame(1, encode("test")), frame(2, random()))));
  assert.equal(wrong.readyState, 3);
  const data = frame(3, random());
  await message(wake(), open, data);
  assert.equal(open.readyState, 1);
  assert.equal(accept.readyState, 1);
  assert.deepEqual(new Uint8Array(accept.sent[0]), data);
  await wake().webSocketMessage(accept, "ack " + data.length);
  assert.equal(open.state.ack, data.length);
  await message(wake(), open, frame(4));
  await message(wake(), accept, data);
  assert.equal(open.readyState, 1);
  await message(wake(), open, data);
  assert.equal(open.readyState, 3);
  assert.equal(accept.readyState, 3);
});

test("window, stale controls and half-open socket deadlines are enforced", async () => {
  const { open, accept, room, add } = await connected();
  for (let i = 0; i < 4; i++) await message(room, open, frame(3, new Uint8Array(262144)));
  assert.equal(open.readyState, 3);
  assert.equal(accept.readyState, 3);
  const stale = add("open", { until: Date.now() - 1 });
  await room.alarm();
  assert.equal(stale.readyState, 3);
  const second = await connected();
  second.room.webSocketClose(second.host);
  assert.equal(second.open.readyState, 3);
  assert.equal(second.accept.readyState, 3);
});

test("host upgrade requires the operator credential and rejects browser origins", async () => {
  const url = "https://test.invalid/hya.relay.v1/ws/host?r=" + "a".repeat(26);
  const headers = { upgrade: "websocket", "sec-websocket-protocol": "hya.relay.v1.cf1" };
  const env = { REGISTRATION_KEY: "test" };
  for (const additions of [{}, { authorization: "Bearer wrong" }, { authorization: "Bearer test", origin: "https://test.invalid" }]) {
    const res = await worker.fetch(new Request(url, { headers: { ...headers, ...additions } }), env, {});
    assert.equal(res.status, 404);
  }
});
