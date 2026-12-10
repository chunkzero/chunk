import { eq } from "drizzle-orm";

import type { Db } from "../db.ts";
import type { Deps } from "../deps.ts";
import { cellSpec, type MachineOptions, runnerSpec } from "../environments/machines.ts";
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
 * their logs.
 */
export async function keepCell({ deps, options, fenced }: CellRun, cellId: string): Promise<void> {
  const { db, keys } = deps;
  const { provider } = options;
  const [cell] = await db.select().from(cells).where(eq(cells.id, cellId));
  if (!cell) return;
  const observed = cell.machine_id ? await provider.status(cell.machine_id) : undefined;
  let machine = observed?.state === "missing" ? undefined : observed;
  if (!machine) {
    const token = new TextDecoder().decode(await keys.cipher.open(cell.token, cellTokenContext(cellId)));
    const created = await provider.create(cellSpec(options, cell, token));
    await fenced((tx) =>
      tx.update(cells).set({ machine_id: created.id, image: options.image }).where(eq(cells.id, cellId)),
    );
    machine = created;
  }
  if (machine.state !== "running") await provider.start(machine.id);
  const endpoint = await provider.ensureRunner(cell.machine_name, runnerSpec(options, keys.runnerKey));
  if (endpoint === cell.runner_endpoint) return;
  await fenced(async (tx) => {
    await tx.update(cells).set({ runner_endpoint: endpoint }).where(eq(cells.id, cellId));
    await touchCell(tx, cellId);
  });
}
