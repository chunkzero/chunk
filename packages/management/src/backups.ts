import { readdir } from "node:fs/promises";
import { join } from "node:path";

import { type Bucket, bucketClient, s3Request } from "./s3.ts";

const intervalMs = 60 * 60_000;
const retentionMs = 30 * 24 * 60 * 60_000;

/** Database backups that something else writes to `directory` as `*.dump`, and the bucket that keeps copies of them. */
export interface Backups {
  directory: string;
  bucket: Bucket;
}

/** Copies new backups to the bucket on start and every hour. */
export function startBackupUploads(backups: Backups, installId: string) {
  let running = Promise.resolve();
  const upload = () => {
    running = running.then(() =>
      uploadBackups(backups, installId).catch((error: unknown) =>
        console.error("copying backups to the bucket failed:", error),
      ),
    );
  };
  upload();
  const timer = setInterval(upload, intervalMs);
  return {
    async stop() {
      clearInterval(timer);
      await running;
    },
  };
}

/**
 * Uploads the backups the bucket lacks under `backups/<install ID>/`, then deletes copies older than 30 days. Nothing is
 * deleted unless something was uploaded, so the last copies outlive backups that stopped.
 */
export async function uploadBackups({ directory, bucket }: Backups, installId: string, now = Date.now()) {
  const client = bucketClient(bucket);
  const prefix = `backups/${installId}/`;
  const listed = await s3Request("listing backups", () => client.list({ prefix }));
  const copies = listed.contents ?? [];
  const stored = new Set(copies.map(({ key }) => key));
  const files = (await readdir(directory)).filter((name) => name.endsWith(".dump") && !name.startsWith("."));
  const missing = files.filter((name) => !stored.has(prefix + name));
  for (const name of missing) {
    await s3Request("uploading a backup", () => client.write(prefix + name, Bun.file(join(directory, name))));
  }
  if (missing.length === 0) return;
  for (const { key, lastModified } of copies) {
    if (lastModified && now - Date.parse(lastModified) > retentionMs) {
      await s3Request("deleting a backup", () => client.delete(key));
    }
  }
}
