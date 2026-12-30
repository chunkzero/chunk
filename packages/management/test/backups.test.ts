import { describe, expect, test } from "bun:test";
import { mkdtemp } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { uploadBackups } from "../src/backups.ts";
import { signV4 } from "../src/logstore/sts.ts";
import { bucketClient } from "../src/s3.ts";

/** A MinIO server to run against; see logstore-minio.test.ts. */
const minioUrl = process.env.TEST_MINIO_URL;
const credentials = {
  accessKeyId: process.env.TEST_MINIO_ACCESS_KEY_ID ?? "chunkroot",
  secretAccessKey: process.env.TEST_MINIO_SECRET_ACCESS_KEY ?? "chunkrootsecret",
};
const day = 24 * 60 * 60_000;

async function backupsNamed(...names: string[]) {
  const directory = await mkdtemp(join(tmpdir(), "chunk-backups-"));
  for (const name of names) await Bun.write(join(directory, name), name);
  return directory;
}

describe.skipIf(!minioUrl)("backup copies against MinIO", () => {
  test("each backup is copied once, and old copies go only when a newer one arrives", async () => {
    const name = `chunk-backups-${crypto.randomUUID().slice(0, 8)}`;
    const endpoint = minioUrl ?? "";
    const url = new URL(`/${name}`, endpoint);
    const headers = signV4(
      { method: "PUT", url, headers: { "x-amz-content-sha256": Bun.SHA256.hash("", "hex") } },
      { ...credentials, region: "us-east-1", service: "s3" },
    );
    expect((await fetch(url, { method: "PUT", headers })).status).toBe(200);
    const bucket = { endpoint, region: "us-east-1", bucket: name, ...credentials };
    const client = bucketClient(bucket);
    const keys = async () => ((await client.list()).contents ?? []).map(({ key }) => key).sort();
    const other = "backups/other/chunk-2026-01-01.dump";
    await client.write(other, "another install's");

    const january = { directory: await backupsNamed("chunk-2026-01-01.dump", ".partial"), bucket };
    await uploadBackups(january, "install");
    expect(await keys()).toEqual(["backups/install/chunk-2026-01-01.dump", other]);
    expect(await client.file("backups/install/chunk-2026-01-01.dump").text()).toBe("chunk-2026-01-01.dump");

    const later = Date.now() + 40 * day;
    await uploadBackups(january, "install", later);
    expect(await keys()).toEqual(["backups/install/chunk-2026-01-01.dump", other]);

    const february = { directory: await backupsNamed("chunk-2026-02-10.dump"), bucket };
    await uploadBackups(february, "install", later);
    expect(await keys()).toEqual(["backups/install/chunk-2026-02-10.dump", other]);
  });
});
