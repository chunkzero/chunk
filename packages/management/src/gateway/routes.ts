import { createHash, createHmac } from "node:crypto";
import { isIP, isIPv6 } from "node:net";

import { create } from "@bufbuild/protobuf";
import { sql } from "drizzle-orm";

import type { Keys } from "../crypto.ts";
import { type Db, fetchRows } from "../db.ts";
import { coreHostOf } from "../environments/machines.ts";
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
  machine_token: Uint8Array | null;
  /** Core machine's addresses. */
  core_addresses: string[];
  /** Every address of a machine provisioned for the environment. */
  machine_addresses: string[];
  domains: string[];
}

/** Which gateway the routes are for, and where gateways reach core. */
export interface RouteOptions {
  gatewayId: string;
  corePort: number;
}

/**
 * Every hostname's route for gateway `gatewayId`, keyed by hostname: environment hostnames and verified custom domains.
 * Core's endpoint and the gateway's credential are listed only while the environment runs and core serves, and only
 * machines provisioned for it may be dialed.
 */
export async function routeTable(db: Db, keys: Keys, options: RouteOptions): Promise<Map<string, Route>> {
  const rows = await fetchRows<RouteRow>(
    db,
    sql`
    select e.id, e.hostname, e.state, e.sleeping_ping, e.serving, e.pings, e.machine_token,
      e.machine_addresses as core_addresses,
      e.machine_addresses || coalesce((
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
    const core = await coreOf(keys, row, options);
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
async function coreOf(keys: Keys, row: RouteRow, { gatewayId, corePort }: RouteOptions) {
  const host = coreHostOf(row.core_addresses);
  if (row.state !== EnvironmentState.RUNNING || !row.serving || !host || !row.machine_token) return {};
  const token = new TextDecoder().decode(await keys.cipher.open(row.machine_token, `machine-token/${row.id}`));
  return {
    coreEndpoint: `http://${isIPv6(host) ? `[${host}]` : host}:${corePort}`,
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
