import { createHmac } from "node:crypto";

import { isNull } from "drizzle-orm";

import { type Keys, randomToken } from "../crypto.ts";
import type { Database } from "../db.ts";
import { installation } from "../schema.ts";

const keyContext = "runner-key";

/** The key function runners check cores' credentials with, generated on first use and stored sealed. */
export async function runnerKey(db: Database, keys: Keys): Promise<string> {
  const generated = await keys.cipher.seal(new TextEncoder().encode(randomToken()), keyContext);
  await db.update(installation).set({ runner_key: generated }).where(isNull(installation.runner_key));
  const [row] = await db.select({ runner_key: installation.runner_key }).from(installation);
  if (!row?.runner_key) throw new Error("installation has no row");
  return new TextDecoder().decode(await keys.cipher.open(row.runner_key, keyContext));
}

/** The credential environment `environmentId`'s core presents to a runner with `key`, as `chunk_runner::credential` mints it. */
export function runnerCredential(key: string, environmentId: string): string {
  const scope = `runner/v1/${environmentId}`;
  return `${scope}/${createHmac("sha256", key).update(scope).digest("hex")}`;
}
