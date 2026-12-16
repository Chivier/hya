import { DurableObject } from "cloudflare:workers";
import { bytes, credit, decode, encode, fields, frame, hash, pong, roomId, unpack, verify } from "./protocol.mjs";

const CF1 = "hya.relay.v1.cf1";
const WINDOW = 1024 * 1024;
const TTL = 10000;
const route = /^\/hya\.relay\.v1\/ws\/(host|accept|open)$/;
const deny = () => new Response("hya relay", { status: 404 });

export default {
  async fetch(req, env, ctx) {
    const url = new URL(req.url);
    if (url.pathname === "/healthz") return Response.json({ protocol: CF1 });
    const kind = route.exec(url.pathname)?.[1];
    const r = url.searchParams.get("r");
    if (!kind || !/^[a-z2-7]{26}$/.test(r ?? "") || req.method !== "GET" ||
        req.headers.get("Upgrade")?.toLowerCase() !== "websocket" ||
        req.headers.get("Sec-WebSocket-Protocol") !== CF1 || req.headers.has("Origin")) return deny();
    if (kind === "host") {
      const auth = req.headers.get("Authorization");
      if (!env.REGISTRATION_KEY || !auth ||
          !crypto.subtle.timingSafeEqual(await hash(encode(auth)), await hash(encode("Bearer " + env.REGISTRATION_KEY)))) {
        return deny();
      }
    }
    const headers = new Headers(req.headers);
    headers.delete("Authorization");
    return ctx.exports.Room.getByName(r).fetch(req.url, { headers });
  },
};

const state = (ws) => ws.deserializeAttachment();
const save = (ws, a) => ws.serializeAttachment(a);
const close = (ws, code = 4014) => {
  if (ws?.readyState === 1) ws.close(code, "relay closed");
};

// One room per object. All state needed to restore a splice after hibernation
// lives on the sockets. Never store registration credentials or queued payloads.
export class Room extends DurableObject {
  sockets(kind) {
    return this.ctx.getWebSockets(kind).filter(ws => ws.readyState === 1);
  }
  control() {
    return this.sockets("host").find(ws => state(ws).active);
  }
  peer(a) {
    if (!a.id) return;
    return this.sockets(a.kind === "accept" ? "open" : "accept")
      .find(ws => state(ws).id === a.id && state(ws).epoch === a.epoch);
  }
  async fetch(req) {
    const url = new URL(req.url);
    const kind = route.exec(url.pathname)[1];
    if (this.sockets(kind).length >= (kind === "host" ? 3 : 64))
      return new Response("busy", { status: 503 });
    const [client, server] = Object.values(new WebSocketPair());
    this.ctx.acceptWebSocket(server, [kind]);
    const a = { kind, room: url.searchParams.get("r"), until: Date.now() + TTL, sent: 0, ack: 0 };
    if (kind === "host") {
      a.nonce = crypto.getRandomValues(new Uint8Array(32));
      server.send(frame(1, frame(1, a.nonce)));
    }
    save(server, a);
    if (await this.ctx.storage.getAlarm() === null) await this.ctx.storage.setAlarm(a.until);
    return new Response(null, { status: 101, webSocket: client, headers: { "Sec-WebSocket-Protocol": CF1 } });
  }
  async alarm() {
    let next = Infinity;
    for (const ws of this.sockets()) {
      const { until } = state(ws);
      if (!until) continue;
      if (until <= Date.now()) this.drop(ws);
      else next = Math.min(next, until);
    }
    if (Number.isFinite(next)) await this.ctx.storage.setAlarm(next);
  }
  drop(ws, code) {
    const a = state(ws);
    if (a?.kind === "host" && a.active) {
      for (const s of this.sockets()) {
        if (s !== ws && state(s)?.epoch === a.epoch) close(s);
      }
    } else if (a?.id && a.active) close(this.peer(a));
    close(ws, code);
  }
  webSocketClose(ws) { this.drop(ws); }
  webSocketError(ws) { this.drop(ws); }
  async webSocketMessage(ws, data) {
    try {
      const a = state(ws);
      if (!a || (a.until && a.until <= Date.now()) || data.length > 32 || data.byteLength > 262150)
        throw Error("invalid");
      if (typeof data === "string") {
        if (a.busy || !a.active || a.kind === "host") throw Error("unexpected ack");
        const peer = this.peer(a);
        const b = state(peer);
        b.ack = credit(data, b.ack, b.sent);
        save(peer, b);
        peer.send(data);
        return;
      }
      const [tag, payload] = unpack(new Uint8Array(data));
      // A host probe only sends a pong. It can run while an update awaits
      // signature verification without overwriting that update's attachment.
      if (a.kind === "host" && a.active && tag === 2) return this.heartbeat(ws, 3, payload);
      if (a.busy) throw Error("busy");
      if (a.kind === "host") {
        if (payload.length > 160) throw Error("control");
        save(ws, { ...a, busy: true });
        await this.register(ws, a, tag, payload);
        return;
      }
      if (!a.active) {
        if (a.id || payload.length > 100) throw Error("waiting");
        save(ws, { ...a, busy: true });
        await this.splice(ws, a, tag, payload);
        return;
      }
      if (tag === 5) return this.heartbeat(ws, 5, payload);
      if (a.ended) throw Error("data after close");
      if (tag === 3) {
        a.sent += data.byteLength;
        if (a.sent - a.ack > WINDOW || !payload.length || payload.length > 262144)
          throw Error("window");
        save(ws, a);
      } else {
        if (tag !== 4 || payload.length) throw Error("unexpected chunk");
        save(ws, { ...a, ended: true });
      }
      this.peer(a).send(data);
    } catch {
      this.drop(ws, 4003);
    }
  }
  heartbeat(ws, tag, body) {
    const reply = pong(body);
    if (reply) ws.send(frame(tag, reply));
  }
  async register(ws, a, tag, payload) {
    if (!a.active && tag === 1) {
      const [pub, sig, tokenHash] = fields(payload, 3);
      if (await roomId(pub) !== a.room || !await verify(pub, a.nonce, tokenHash, sig))
        throw Error("invalid registration");
      if (ws.readyState !== 1) return;
      const old = this.control();
      if (old) this.drop(old);
      save(ws, { ...a, pub, tokenHash, active: true, until: 0, epoch: crypto.randomUUID() });
      ws.send(frame(2, frame(1, encode(a.room))));
    } else if (a.active && tag === 3) {
      const [tokenHash, sig] = fields(payload, 2);
      if (!await verify(a.pub, a.nonce, tokenHash, sig, true)) throw Error("invalid update");
      if (this.control() !== ws) throw Error("stale");
      for (const data of this.sockets()) {
        if (data !== ws && state(data)?.epoch === a.epoch) close(data);
      }
      save(ws, { ...a, tokenHash, epoch: crypto.randomUUID() });
      ws.send(frame(6));
    } else throw Error("control order");
  }
  async splice(ws, a, tag, payload) {
    if (a.kind === "open" && tag === 1) {
      const [room, token] = fields(payload, 2);
      const digest = await hash(token);
      const host = this.control();
      const h = host && state(host);
      if (!h || decode(room) !== a.room || token.length !== 32 ||
          !crypto.subtle.timingSafeEqual(digest, h.tokenHash)) {
        ws.send(frame(6, bytes([8, 5], frame(2, encode("offline")))));
        close(ws, 4005);
        return;
      }
      const id = crypto.randomUUID();
      save(ws, { ...a, epoch: h.epoch, id });
      host.send(frame(4, frame(1, encode(id))));
    } else if (a.kind === "accept" && tag === 2) {
      const [id] = fields(payload, 1);
      const accepted = { ...a, id: decode(id), epoch: state(this.control()).epoch };
      const peer = this.peer(accepted);
      const b = state(peer);
      if (b.active || b.until <= Date.now()) throw Error("stale accept");
      save(peer, { ...b, active: true, until: 0 });
      save(ws, { ...accepted, active: true, until: 0 });
      peer.send(frame(7));
    } else throw Error("splice order");
  }
}
