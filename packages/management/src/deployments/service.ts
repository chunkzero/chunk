import { create } from "@bufbuild/protobuf";
import type { ServiceImpl } from "@connectrpc/connect";
import { and, desc, eq, getTableColumns, isNotNull, lt, ne } from "drizzle-orm";

import type { Deps } from "../deps.ts";
import {
  DeploymentService,
  type DeploymentSource,
  DeploymentTrigger,
  DeployResponseSchema,
  PromoteResponseSchema,
  RollbackResponseSchema,
} from "../gen/chunk/management/v1/deployments_pb.ts";
import { loadEnvironment } from "../projects/store.ts";
import { callerOf, checkProjectAccess } from "../rpc/caller.ts";
import { idempotent } from "../rpc/idempotency.ts";
import { failedPrecondition, invalid, notFound, page, pageOf, required, seqAfter } from "../rpc/validate.ts";
import { deployments, environments, projects } from "../schema.ts";
import { releaseHandlers } from "./releases.ts";
import { createDeployment, pinned, toDeployment } from "./store.ts";

export function deploymentService(deps: Deps): Partial<ServiceImpl<typeof DeploymentService>> {
  const { db, keys } = deps;
  return {
    ...releaseHandlers(deps),

    async deploy(request, context) {
      const caller = callerOf(context);
      const deployable = {
        release_id: required(request.releaseId, "release_id"),
        asset_revision_id: required(request.assetRevisionId, "asset_revision_id"),
        source: sourceOf(request.source),
      };
      return idempotent({ db, keys, caller, method: DeploymentService.method.deploy, request }, async (tx) => {
        const environment = await loadEnvironment(tx, caller, request.environmentId, { lock: true });
        const deployment = await createDeployment(
          tx,
          environment,
          deployable,
          { trigger: DeploymentTrigger.DEPLOY, creator: caller.principal.displayName },
          deps.jvmImage,
          request.stopPrevious,
        );
        return { response: create(DeployResponseSchema, { deployment }), projectId: environment.project_id };
      });
    },

    async promote(request, context) {
      const caller = callerOf(context);
      if (request.sourceEnvironmentId === request.targetEnvironmentId) {
        throw invalid("source and target environments must differ");
      }
      return idempotent({ db, keys, caller, method: DeploymentService.method.promote, request }, async (tx) => {
        const source = await loadEnvironment(tx, caller, request.sourceEnvironmentId, {
          field: "source_environment_id",
        });
        const target = await loadEnvironment(tx, caller, request.targetEnvironmentId, {
          lock: true,
          field: "target_environment_id",
        });
        if (source.project_id !== target.project_id) throw invalid("both environments must be in one project");
        const [active] = await tx
          .select(pinned)
          .from(deployments)
          .where(eq(deployments.id, source.active_deployment_id));
        if (!active) throw failedPrecondition("the source environment has no active deployment");
        const deployment = await createDeployment(
          tx,
          target,
          active,
          { trigger: DeploymentTrigger.PROMOTE, creator: caller.principal.displayName },
          deps.jvmImage,
        );
        return { response: create(PromoteResponseSchema, { deployment }), projectId: target.project_id };
      });
    },

    async rollback(request, context) {
      const caller = callerOf(context);
      return idempotent({ db, keys, caller, method: DeploymentService.method.rollback, request }, async (tx) => {
        const environment = await loadEnvironment(tx, caller, request.environmentId, { lock: true });
        const releaseOf = tx.select(pinned).from(deployments);
        const [earlier] = request.deploymentId
          ? await releaseOf.where(
              and(eq(deployments.id, request.deploymentId), eq(deployments.environment_id, environment.id)),
            )
          : await releaseOf
              .where(
                and(
                  eq(deployments.environment_id, environment.id),
                  isNotNull(deployments.activate_time),
                  ne(deployments.id, environment.active_deployment_id),
                ),
              )
              .orderBy(desc(deployments.activate_time))
              .limit(1);
        if (!earlier) {
          throw request.deploymentId ? notFound("deployment") : failedPrecondition("no earlier deployment was active");
        }
        const deployment = await createDeployment(
          tx,
          environment,
          earlier,
          { trigger: DeploymentTrigger.ROLLBACK, creator: caller.principal.displayName },
          deps.jvmImage,
        );
        return { response: create(RollbackResponseSchema, { deployment }), projectId: environment.project_id };
      });
    },

    async getDeployment(request, context) {
      const [row] = await db
        .select({ ...getTableColumns(deployments), project_id: environments.project_id, owner_id: projects.owner_id })
        .from(deployments)
        .innerJoin(environments, eq(environments.id, deployments.environment_id))
        .innerJoin(projects, eq(projects.id, environments.project_id))
        .where(eq(deployments.id, required(request.deploymentId, "deployment_id")));
      if (!row) throw notFound("deployment");
      checkProjectAccess(callerOf(context), row.project_id, row.owner_id, "deployment");
      return { deployment: toDeployment(row) };
    },

    async listDeployments(request, context) {
      const environment = await loadEnvironment(db, callerOf(context), request.environmentId);
      const p = page(request);
      const before = seqAfter(p);
      const rows = await db
        .select()
        .from(deployments)
        .where(
          and(
            eq(deployments.environment_id, environment.id),
            before === undefined ? undefined : lt(deployments.seq, before),
          ),
        )
        .orderBy(desc(deployments.seq))
        .limit(p.size + 1);
      const { items, nextPageToken } = pageOf(rows, p, (row) => row.seq.toString());
      return { deployments: items.map(toDeployment), nextPageToken };
    },
  };
}

const maxSourceLength = 200;
/** By code points, as Postgres refuses half a surrogate pair. */
const cut = (text: string) => [...text].slice(0, maxSourceLength).join("");

/** The source as stored. It only labels the deployment, so a long branch or subject is cut rather than refused. */
function sourceOf(source: DeploymentSource | undefined) {
  if (!source?.commit) return null;
  if (!/^[0-9a-f]{40,64}$/.test(source.commit)) throw invalid("source.commit must be a full commit hash");
  return {
    commit: source.commit,
    branch: cut(source.branch),
    subject: cut(source.subject),
    modified: source.modified,
  };
}
