import { sql } from "drizzle-orm";

import type { Db } from "../db.ts";

const keepDays = 30;

/** Deletes log entries older than 30 days, `batchSize` at a time so that no statement holds its locks for long. */
export async function pruneLogs(db: Db, batchSize = 10_000): Promise<void> {
  let deleted;
  do {
    deleted = await db.execute(sql`
      delete from log_entries
      where seq = any(array(
        select seq from log_entries where time < now() - make_interval(days => ${keepDays}) limit ${batchSize}))
      returning 1`);
  } while (deleted.length === batchSize);
}
