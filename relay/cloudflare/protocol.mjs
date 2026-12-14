// Small, strict subset of proto/hya/relay/v1/relay.proto. Never decode
// Chunk.data beyond its length; even an invalid record belongs to the endpoints.
const utf8 = new TextEncoder();
const text = new TextDecoder("utf-8", { fatal: true });
export const encode = (s) => utf8.encode(s);
export const decode = (b) => text.decode(b);
export const bytes = (...arrays) => {
  const out = new Uint8Array(arrays.reduce((n, a) => n + a.length, 0));
  let at = 0;
  for (const buf of arrays) {
    out.set(buf, at);
    at += buf.length;
  }
  return out;
};

export function frame(tag, payload = new Uint8Array()) {
  const head = [tag * 8 + 2];
  let n = payload.length;
  while (n > 127) {
    head.push(128 | (n & 127));
    n >>>= 7;
  }
  return bytes(head, [n], payload);
}

export function fields(buf, count) {
  const result = [];
  let at = 0;
  while (at < buf.length) {
    const key = buf[at++];
    const id = key >>> 3;
    if ((key & 7) !== 2 || id === 0 || id > count || result[id - 1]) throw Error("field");
    let len = 0;
    for (let shift = 0; ; shift += 7) {
      if (shift > 14 || at >= buf.length) throw Error("varint");
      const b = buf[at++];
      len |= (b & 127) << shift;
      if (b < 128) break;
    }
    if (at + len > buf.length) throw Error("length");
    result[id - 1] = buf.subarray(at, at + len);
    at += len;
  }
  if (result.filter(Boolean).length !== count) throw Error("missing field");
  return result;
}

export function unpack(buf) {
  const tag = buf[0] >>> 3;
  if (tag < 1 || tag > 7) throw Error("frame");
  // One oneof field, with no trailing bytes.
  const copy = buf.slice();
  copy[0] = (copy[0] & 7) | 8;
  return [tag, fields(copy, 1)[0]];
}

export const hash = async (data) => new Uint8Array(await crypto.subtle.digest("SHA-256", data));
export async function roomId(pub) {
  let bits = 0, n = 0, result = "";
  for (const b of await hash(pub)) {
    bits = (bits << 8) | b;
    n += 8;
    while (n >= 5) {
      n -= 5;
      result += "abcdefghijklmnopqrstuvwxyz234567"[(bits >>> n) & 31];
    }
    if (result.length >= 26) return result.slice(0, 26);
  }
}

export async function verify(pub, nonce, tokenHash, sig, update = false) {
  if (pub.length !== 32 || nonce.length !== 32 || tokenHash.length !== 32 || sig.length !== 64)
    return false;
  const prefix = update ? "hya.relay.v1/update-open-token/v1\0" : "hya.relay.v1/register/v2\0";
  const key = await crypto.subtle.importKey("raw", pub, "Ed25519", false, ["verify"]);
  return crypto.subtle.verify("Ed25519", key, sig, bytes(encode(prefix), nonce, tokenHash));
}

export function credit(value, previous, sent) {
  if (!/^ack [1-9][0-9]{0,15}$/.test(value)) throw Error("ack");
  const n = Number(value.slice(4));
  if (!Number.isSafeInteger(n) || n <= previous || n > sent) throw Error("credit");
  return n;
}

// Accept the canonical prost encoding of a uint64 sequence and a bool.
// A sequence can contain bytes equal to a field tag. Decode it first.
export function pong(body) {
  let i = 0;
  if (body[0] === 8) {
    i++;
    while (true) {
      if (i >= body.length || i > 10 || (i === 10 && body[i] > 1)) throw Error("heartbeat");
      if (body[i++] < 128) break;
    }
  }
  if (i === body.length) return bytes(body, [16, 1]);
  if (body.length === i + 2 && body[i] === 16 && body[i + 1] === 1) return null;
  throw Error("heartbeat");
}
