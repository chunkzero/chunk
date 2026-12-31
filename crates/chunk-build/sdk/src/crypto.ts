// SHA-256 for checking webhook signatures, which the runtime's `crypto` leaves out.

type Bytes = string | Uint8Array;
type Encoding = "hex" | "base64";

const constants = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
  0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
  0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
  0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
  0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
  0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
  0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
  0xc67178f2,
]);

function bytes(value: Bytes): Uint8Array {
  return typeof value === "string" ? new TextEncoder().encode(value) : value;
}

function rotate(value: number, by: number): number {
  return (value >>> by) | (value << (32 - by));
}

function digest(message: Uint8Array): Uint8Array {
  const length = message.length;
  const padded = new Uint8Array((((length + 8) >> 6) + 1) << 6);
  padded.set(message);
  padded[length] = 0x80;
  const view = new DataView(padded.buffer);
  view.setUint32(padded.length - 8, Math.floor(length / 0x20000000));
  view.setUint32(padded.length - 4, length << 3);
  const state = new Uint32Array([
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
  ]);
  const words = new Uint32Array(64);
  for (let block = 0; block < padded.length; block += 64) {
    for (let i = 0; i < 16; i++) words[i] = view.getUint32(block + i * 4);
    for (let i = 16; i < 64; i++) {
      const x = words[i - 15];
      const y = words[i - 2];
      const s0 = rotate(x, 7) ^ rotate(x, 18) ^ (x >>> 3);
      const s1 = rotate(y, 17) ^ rotate(y, 19) ^ (y >>> 10);
      words[i] = words[i - 16] + s0 + words[i - 7] + s1;
    }
    let [a, b, c, d, e, f, g, h] = state as unknown as [number, number, number, number, number, number, number, number];
    for (let i = 0; i < 64; i++) {
      const s1 = rotate(e, 6) ^ rotate(e, 11) ^ rotate(e, 25);
      const first = (h + s1 + ((e & f) ^ (~e & g)) + constants[i] + words[i]) | 0;
      const s0 = rotate(a, 2) ^ rotate(a, 13) ^ rotate(a, 22);
      const second = (s0 + ((a & b) ^ (a & c) ^ (b & c))) | 0;
      h = g;
      g = f;
      f = e;
      e = (d + first) | 0;
      d = c;
      c = b;
      b = a;
      a = (first + second) | 0;
    }
    [a, b, c, d, e, f, g, h].forEach((value, i) => {
      state[i] += value;
    });
  }
  const result = new Uint8Array(32);
  const output = new DataView(result.buffer);
  state.forEach((value, i) => output.setUint32(i * 4, value));
  return result;
}

function encode(value: Uint8Array, encoding: Encoding): string {
  return encoding === "hex"
    ? Array.from(value, (byte) => byte.toString(16).padStart(2, "0")).join("")
    : btoa(Array.from(value, (byte) => String.fromCharCode(byte)).join(""));
}

/** The SHA-256 of `message`, whose text is taken as UTF-8. */
export function sha256(message: Bytes, encoding: Encoding = "hex"): string {
  return encode(digest(bytes(message)), encoding);
}

/** The HMAC-SHA256 of `message` under `key`, as webhooks sign their bodies. Text is taken as UTF-8. */
export function hmacSha256(key: Bytes, message: Bytes, encoding: Encoding = "hex"): string {
  const secret = bytes(key);
  const block = new Uint8Array(64);
  block.set(secret.length > 64 ? digest(secret) : secret);
  const keyed = (pad: number, content: Uint8Array) => {
    const input = new Uint8Array(64 + content.length);
    input.set(block.map((byte) => byte ^ pad));
    input.set(content, 64);
    return digest(input);
  };
  return encode(keyed(0x5c, keyed(0x36, bytes(message))), encoding);
}

/** Whether two signatures are equal, taking as long wherever they differ, so the answer's timing reveals neither. */
export function timingSafeEqual(a: string, b: string): boolean {
  const [left, right] = [bytes(a), bytes(b)];
  let difference = left.length ^ right.length;
  for (let i = 0; i < left.length; i++) difference |= left[i] ^ (right[i] ?? 0);
  return difference === 0;
}
