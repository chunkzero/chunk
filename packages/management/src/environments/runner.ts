import { createHmac } from "node:crypto";

/** The credential environment `environmentId`'s core presents to a runner with `key`, as `chunk_runner::credential` mints it. */
export function runnerCredential(key: string, environmentId: string): string {
  const scope = `runner/v1/${environmentId}`;
  return `${scope}/${createHmac("sha256", key).update(scope).digest("hex")}`;
}
