import { eq, sql } from "drizzle-orm";

import type { Db } from "../db.ts";
import type { Deps } from "../deps.ts";
import { cellReserveMib, cellSpec, type MachineOptions, runnerSpec } from "../environments/machines.ts";
import type { Provider } from "../providers/provider.ts";
import { cells } from "../schema.ts";
import { cellTokenContext, touchCell } from "./store.ts";

/** What keeping a cell works with: the reconciler's provider, bounded, and its leader-fenced transactions. */
export interface CellRun {
  deps: Deps;
  options: MachineOptions & { provider: Provider };
  fenced: <T>(body: (tx: Db) => Promise<T>) => Promise<T>;
}

/**
 * Keeps cell `cellId`'s machine created and running, with the token saved when the cell was recorded, and the function
 * runner beside it, whose endpoint its cores get. A cell whose machine went missing is created again under its name, on
 * the configured image, with its volume if that is still there and an empty one otherwise: its cores then restore from
 * their logs. Where the provider can replace a machine, a cell on another image than the configured one is replaced once
 * it is its turn.
 */
export async function keepCell({ deps, options, fenced }: CellRun, cellId: string): Promise<void> {
  const { db, keys } = deps;
  const { provider } = options;
  const [cell] = await db.select().from(cells).where(eq(cells.id, cellId));
  if (!cell) return;
  const ensureRunner = () => provider.ensureRunner(cell.machine_name, runnerSpec(options, keys.runnerKey));
  const observed = cell.machine_id ? await provider.status(cell.machine_id) : undefined;
  let machine = observed?.state === "missing" ? undefined : observed;
  const replaces = provider.replace && machine && (await isNextToReplace(db, cellId, options.image));
  if (!machine || replaces) {
    // The cell's cores call the runner as soon as they start.
    if (replaces) await ensureRunner();
    const token = new TextDecoder().decode(await keys.cipher.open(cell.token, cellTokenContext(cellId)));
    const spec = cellSpec({ ...options, cellMemoryMib: cell.memory_mib + cellReserveMib }, cell, token);
    // Also when the machine is missing, which may be a replacement cut short.
    const made = await (provider.replace?.(spec) ?? provider.create(spec));
    // The new agent may have attached already.
    const instance = sql`case when ${cells.instance_id} = ${cell.instance_id} then '' else ${cells.instance_id} end`;
    await fenced((tx) =>
      tx
        .update(cells)
        .set({ machine_id: made.id, image: options.image, instance_id: instance })
        .where(eq(cells.id, cellId)),
    );
    machine = made;
  }
  if (machine.state !== "running") await provider.start(machine.id);
  const endpoint = await ensureRunner();
  if (endpoint === cell.runner_endpoint) return;
  await fenced(async (tx) => {
    await tx.update(cells).set({ runner_endpoint: endpoint }).where(eq(cells.id, cellId));
    await touchCell(tx, cellId);
  });
}

/**
 * Whether cell `cellId` is the first on another image than `image`, and every cell on `image` has an agent that
 * attached. So cells are replaced one at a time, and an image whose agent doesn't come up is tried on one cell only.
 */
async function isNextToReplace(db: Db, cellId: string, image: string): Promise<boolean> {
  const all = await db
    .select({ id: cells.id, image: cells.image, machine_id: cells.machine_id, instance_id: cells.instance_id })
    .from(cells)
    .orderBy(cells.seq);
  if (all.find((cell) => cell.image !== image)?.id !== cellId) return false;
  return all.every((cell) => cell.image !== image || !cell.machine_id || cell.instance_id);
}
