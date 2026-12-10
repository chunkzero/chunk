import { createHash, createHmac } from "node:crypto";
import { isIP } from "node:net";

import { create } from "@bufbuild/protobuf";
import { sql } from "drizzle-orm";

import { coreTokenContext } from "../cells/placement.ts";
import type { Keys } from "../crypto.ts";
import { type Db, fetchRows } from "../db.ts";
import { coreEndpoint } from "../environments/machines.ts";
import type { SleepingPingMode } from "../gen/chunk/management/v1/common_pb.ts";
import { DomainState } from "../gen/chunk/management/v1/domains_pb.ts";
import { CapacityState } from "../gen/chunk/management/v1/environment_pb.ts";
import { type Route, RouteSchema } from "../gen/chunk/management/v1/gateway_pb.ts";
import { EnvironmentState } from "../gen/chunk/management/v1/projects_pb.ts";

interface RouteRow {
  id: string;
  hostname: string;
  state: EnvironmentState;
  sleeping_ping: SleepingPingMode;
  serving: boolean;
  pings: Record<string, string>;
  core_token: Uint8Array | null;
  /** Core's cell's address, and core's port there. */
  cell_address: string | null;
  slot_port: number | null;
  /** Every address of a JVM machine provisioned for the environment. */
  machine_addresses: string[];
  domains: string[];
}

/**
 * Every hostname's route for gateway `gatewayId`, keyed by hostname: environment hostnames and verified custom domains.
 * Core's endpoint and the gateway's credential are listed only while the environment runs and core serves, and only
 * JVM machines provisioned for it may be dialed, never a cell, where other environments' cores listen.
 */
export async function routeTable(db: Db, keys: Keys, gatewayId: string): Promise<Map<string, Route>> {
  const rows = await fetchRows<RouteRow>(
    db,
    sql`
    select e.id, e.hostname, e.state, e.sleeping_ping, e.serving, e.pings, e.core_token, e.slot_port,
      (select c.address from cells c where c.id = e.cell_id) as cell_address,
      coalesce((
        select array_agg(address)
        from capacity_requests c, unnest(c.machine_addresses) address
        where c.environment_id = e.id and c.state = ${CapacityState.READY}
      ), '{}') as machine_addresses,
      coalesce((
        select array_agg(d.hostname) from domains d
        where d.environment_id = e.id and d.state = ${DomainState.VERIFIED}
      ), '{}') as domains
    from environments e
    where e.state <> ${EnvironmentState.DELETING}
    order by e.seq`,
  );
  const routes = new Map<string, Route>();
  for (const row of rows) {
    const core = await coreOf(keys, row, gatewayId);
    const machineAddresses = row.machine_addresses.filter((address) => isIP(address) !== 0);
    for (const hostname of [row.hostname, ...row.domains]) {
      if (!hostname || routes.has(hostname)) continue;
      routes.set(
        hostname,
        create(RouteSchema, {
          hostname,
          environmentId: row.id,
          asleep: row.state === EnvironmentState.SUSPENDED,
          sleepingPing: row.sleeping_ping,
          cachedStatusJson: row.pings[hostname] ?? "",
          ...core,
          machineAddresses,
        }),
      );
    }
  }
  return routes;
}

/** Core's endpoint and the gateway's credential, while the environment runs and core serves. */
async function coreOf(keys: Keys, row: RouteRow, gatewayId: string) {
  const { cell_address: address, slot_port: port, core_token: sealed } = row;
  if (row.state !== EnvironmentState.RUNNING || !row.serving || !address || !port || !sealed) return {};
  const token = new TextDecoder().decode(await keys.cipher.open(sealed, coreTokenContext(row.id)));
  return {
    coreEndpoint: coreEndpoint(address, port),
    credential: gatewayCredential(token, row.id, gatewayId),
  };
}

/**
 * Gateway `gatewayId`'s credential in environment `environmentId`, as core's issuer derives it: the scope
 * `machine/v1/<environment>/gateway/<gateway>`, then the hex HMAC-SHA256 of the scope keyed by SHA-256 of the
 * environment's token.
 */
export function gatewayCredential(environmentToken: string, environmentId: string, gatewayId: string): string {
  const key = createHash("sha256").update(environmentToken).digest();
  const scope = `machine/v1/${environmentId}/gateway/${gatewayId}`;
  return `${scope}/${createHmac("sha256", key).update(scope).digest("hex")}`;
}
