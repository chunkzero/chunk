import assert from "node:assert/strict";
import { createHash, createHmac } from "node:crypto";
import test from "node:test";

import { hmacSha256, sha256, timingSafeEqual } from "../src/crypto.ts";

test("digests match Node's at every padding length", () => {
  for (let length = 0; length <= 130; length++) {
    const text = "é".repeat(length % 3) + "a".repeat(length);
    const key = Uint8Array.from({ length }, (_, i) => i * 7);
    assert.equal(sha256(text), createHash("sha256").update(text).digest("hex"));
    assert.equal(hmacSha256(key, text, "base64"), createHmac("sha256", key).update(text).digest("base64"));
  }
});

test("signatures are equal only when every byte is", () => {
  assert.ok(timingSafeEqual("abc", "abc"));
  for (const other of ["abd", "ab", "abcd", ""]) assert.ok(!timingSafeEqual("abc", other));
});
