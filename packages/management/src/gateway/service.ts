import { create, equals } from "@bufbuild/protobuf";
import type { ServiceImpl } from "@connectrpc/connect";
import { and, eq, sql } from "drizzle-orm";

import { notify } from "../changes.ts";
import type { Deps } from "../deps.ts";
import { desiredDeployment } from "../environments/desired.ts";
import { normalizeHostname } from "../environments/service.ts";
import { advanceRevision } from "../environments/store.ts";
import { SleepingPingMode } from "../gen/chunk/management/v1/common_pb.ts";
import { DomainState } from "../gen/chunk/management/v1/domains_pb.ts";
import {
  type GatewayService,
  RouteSchema,
  WakeOutcome,
  WakeReason,
  WatchRoutesResponseSchema,
} from "../gen/chunk/management/v1/gateway_pb.ts";
import { EnvironmentState } from "../gen/chunk/management/v1/projects_pb.ts";
import { endIfShuttingDown, failedPrecondition, invalid, notFound, required, streamSignal } from "../rpc/validate.ts";
import { domains, environments } from "../schema.ts";
import { routeTable } from "./routes.ts";

const keepaliveMs = 30_000;
/** Accepted wakes that advance an environment's revision, per minute, less login wakes a report confirms. */
export const wakesPerMinute = 30;
const maxStatuses = 64;
const maxStatusJsonBytes = 64 * 1024;
/** IDs gateways may take: what core accepts in a machine credential's scope. */
const gatewayIdPattern = /^[!-.0-~]{1,128}$/;

export function gatewayService({
  db,
  keys,
  changes,
  shutdown,
  corePort,
}: Deps): Partial<ServiceImpl<typeof GatewayService>> {
  return {
    async *watchRoutes(request, context) {
      const gatewayId = required(request.gatewayId, "gateway_id");
      if (!gatewayIdPattern.test(gatewayId)) {
        throw invalid("gateway_id must be 1 to 128 printable ASCII characters without '/'");
      }
      const options = { gatewayId, corePort };
      const subscription = changes.subscribe((change) => change.kind === "environment");
      try {
        let revision = 1n;
        let routes = await routeTable(db, keys, options);
        yield create(WatchRoutesResponseSchema, { revision, reset: true, routes: [...routes.values()] });
        let sentAt = Date.now();
        const signal = streamSignal(context.signal, shutdown);
        while (!signal.aborted) {
          await subscription.next(keepaliveMs - (Date.now() - sentAt), signal);
          if (signal.aborted) break;
          const next = await routeTable(db, keys, options);
          const changed = [...next.values()].filter((route) => {
            const previous = routes.get(route.hostname);
            return !previous || !equals(RouteSchema, previous, route);
          });
          const removedHostnames = [...routes.keys()].filter((hostname) => !next.has(hostname));
          routes = next;
          // An empty message is the keepalive.
          if (changed.length === 0 && removedHostnames.length === 0 && Date.now() - sentAt < keepaliveMs) continue;
          revision += 1n;
          yield create(WatchRoutesResponseSchema, { revision, routes: changed, removedHostnames });
          sentAt = Date.now();
        }
        endIfShuttingDown(shutdown);
      } finally {
        subscription.close();
      }
    },

    async wake(request) {
      const environmentId = required(request.environmentId, "environment_id");
      if (request.reason !== WakeReason.LOGIN && request.reason !== WakeReason.PING) {
        throw invalid("reason must be LOGIN or PING");
      }

      const outcome = await db.transaction(async (tx) => {
        const [environment] = await tx
          .select({
            state: environments.state,
            sleeping_ping: environments.sleeping_ping,
            revision: environments.revision,
            report_desired_revision: environments.report_desired_revision,
            in_window: sql<boolean>`${environments.wake_window_start} > now() - interval '1 minute'`,
            wake_count: environments.wake_count,
          })
          .from(environments)
          .where(eq(environments.id, environmentId))
          .for("update");
        if (!environment || environment.state === EnvironmentState.DELETING) throw notFound("environment");
        if (!(await desiredDeployment(tx, environmentId))) {
          throw failedPrecondition("nothing is deployed to the environment");
        }
        const accepted = environment.state === EnvironmentState.RUNNING ? WakeOutcome.AWAKE : WakeOutcome.WAKING;
        // Gateways answer these pings from the cached status, so there is nothing to wake.
        if (request.reason === WakeReason.PING && environment.sleeping_ping === SleepingPingMode.CACHE) {
          return WakeOutcome.AWAKE;
        }
        // No report reflects the current revision yet, so an earlier wake already invalidated the idle report.
        if (environment.report_desired_revision < environment.revision) return accepted;
        const count = environment.in_window ? environment.wake_count : 0;
        if (count >= wakesPerMinute) return WakeOutcome.THROTTLED;
        // Only login wakes can be refunded, and only within the window they were counted in.
        const pending = request.reason === WakeReason.LOGIN ? 1 : 0;
        await tx
          .update(environments)
          .set({
            wake_count: count + 1,
            wake_window_start: sql`case when ${environment.in_window} then wake_window_start else now() end`,
            wake_logins_pending: sql`case when ${environment.in_window} then wake_logins_pending else 0 end + ${pending}`,
          })
          .where(eq(environments.id, environmentId));
        await advanceRevision(tx, environmentId);
        return accepted;
      });
      return { outcome };
    },

    async reportStatus(request) {
      if (request.statuses.length > maxStatuses) throw invalid(`at most ${maxStatuses} statuses are allowed`);
      for (const { environmentId, hostname, statusJson } of request.statuses) {
        required(environmentId, "statuses[].environment_id");
        required(hostname, "statuses[].hostname");
        if (Buffer.byteLength(statusJson) > maxStatusJsonBytes) {
          throw invalid(`statuses[].status_json must be at most ${maxStatusJsonBytes} bytes`);
        }
      }
      // A status replaces the one stored for its hostname, which routes then answer sleeping pings with. Hostnames the
      // environment no longer routes are skipped.
      for (const { environmentId, hostname, statusJson } of request.statuses) {
        const host = normalizeHostname(hostname);
        const routed = sql`(${environments.hostname} = ${host} or exists (
          select 1 from ${domains} d
          where d.environment_id = ${environments.id} and d.hostname = ${host} and d.state = ${DomainState.VERIFIED}
        ))`;
        const updated = await db
          .update(environments)
          .set({ pings: sql`${environments.pings} || jsonb_build_object(${host}::text, ${statusJson}::text)` })
          .where(
            and(
              eq(environments.id, environmentId),
              routed,
              sql`${environments.pings} ->> ${host} is distinct from ${statusJson}`,
            ),
          )
          .returning({ id: environments.id });
        if (updated.length > 0) await notify(db, { kind: "environment", environmentId });
      }
      return {};
    },
  };
}
