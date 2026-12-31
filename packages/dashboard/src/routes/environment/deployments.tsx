import * as stylex from "@stylexjs/stylex";
import { useParams } from "@tanstack/react-router";
import { useState } from "react";

import { ConfirmDialog } from "../../components/confirm-dialog.tsx";
import { DeployGuideLink } from "../../components/deploy-guide.tsx";
import { DeploymentHistory } from "../../components/deployment-history.tsx";
import { deploymentName } from "../../components/deployment-parts.tsx";
import { isAttempt, LatestAttempt, LiveDeployment } from "../../components/live-deployment.tsx";
import { EmptyState, ErrorText } from "../../components/page.tsx";
import { Panel, PanelFooter, PanelNote } from "../../components/panel.tsx";
import { ShortId } from "../../components/release.tsx";
import { text } from "../../components/styles.ts";
import { Button } from "../../components/ui/button.tsx";
import { Field } from "../../components/ui/field.tsx";
import { Select } from "../../components/ui/select.tsx";
import { DeploymentState } from "../../gen/chunk/management/v1/common_pb.ts";
import type { Deployment } from "../../gen/chunk/management/v1/deployments_pb.ts";
import type { Environment } from "../../gen/chunk/management/v1/projects_pb.ts";
import { api, errorMessage, refresh, useRequestId } from "../../lib/client.ts";
import {
  recentDeployments,
  useDeployment,
  useDeployments,
  useEnvironment,
  useEnvironments,
} from "../../lib/queries.ts";
import { colors } from "../../tokens.stylex.ts";

const styles = stylex.create({
  name: { color: colors.foreground, fontWeight: 500, overflowWrap: "anywhere" },
});

type Dialog = { kind: "promote" } | { kind: "rollback"; deployment: Deployment } | null;

/** What the environment serves, how its latest deployment went, and those before it. */
export function Deployments() {
  const { project, environment: environmentId } = useParams({ from: "/p/$project/$environment" });
  const environment = useEnvironment(environmentId).data;
  const { data: deployments, error } = useDeployments(environmentId);
  const [dialog, setDialog] = useState<Dialog>(null);
  const close = () => setDialog(null);

  const listed = deployments?.find((deployment) => deployment.state === DeploymentState.ACTIVE);
  // The live one can be older than those listed.
  const older = useDeployment(deployments && !listed ? (environment?.activeDeploymentId ?? "") : "").data;
  const live = listed ?? older;
  const latest = deployments?.[0];
  const attempt = latest && isAttempt(latest) ? latest : undefined;

  return (
    <>
      <ErrorText error={error ? errorMessage(error) : undefined} />
      {!deployments && !error && <PanelNote>Loading…</PanelNote>}
      {deployments?.length === 0 && (
        <EmptyState>
          <p>
            Nothing deployed yet. Run{" "}
            <code {...stylex.props(text.mono)}>chunk deploy --env {environment?.name ?? "<name>"}</code> in the game's
            project, as the <DeployGuideLink /> shows.
          </p>
        </EmptyState>
      )}
      {deployments && deployments.length > 0 && (
        <>
          {attempt && <LatestAttempt deployment={attempt} live={live} />}
          <LiveDeployment
            deployment={live}
            action={
              live && (
                <Button size="sm" variant="outline" onClick={() => setDialog({ kind: "promote" })}>
                  Promote
                </Button>
              )
            }
          />
          <Panel title="History">
            <DeploymentHistory
              deployments={deployments}
              explainedId={attempt?.id}
              onRollback={(deployment) => setDialog({ kind: "rollback", deployment })}
            />
            {deployments.length === recentDeployments && (
              <PanelFooter>Showing the {recentDeployments} most recent deployments.</PanelFooter>
            )}
          </Panel>
        </>
      )}
      {environment && live && dialog?.kind === "promote" && (
        <PromoteDialog project={project} source={environment} live={live} onClose={close} />
      )}
      {environment && dialog?.kind === "rollback" && (
        <RollbackDialog environment={environment} deployment={dialog.deployment} onClose={close} />
      )}
    </>
  );
}

function PromoteDialog({
  project,
  source,
  live,
  onClose,
}: {
  project: string;
  source: Environment;
  live: Deployment;
  onClose: () => void;
}) {
  const environments = useEnvironments(project);
  const targets = environments.data?.filter((environment) => environment.id !== source.id) ?? [];
  const [target, setTarget] = useState("");
  const targetId = target || targets[0]?.id || "";
  const requestId = useRequestId(source.id, targetId);

  return (
    <ConfirmDialog
      title="Promote"
      description={
        <>
          Deploys <DeploymentName deployment={live} />, live in {source.name}, to another environment with the same
          assets. Data and secrets stay where they are.
        </>
      }
      confirmLabel="Promote"
      disabled={!targetId}
      action={async () => {
        await api.deployments.promote({ requestId, sourceEnvironmentId: source.id, targetEnvironmentId: targetId });
        await refresh("deployments", "environment", "environments");
      }}
      onClose={onClose}
    >
      <ErrorText error={environments.error ? errorMessage(environments.error) : undefined} />
      {environments.data && targets.length === 0 && (
        <p {...stylex.props(text.body, text.muted)}>This project has no other environment.</p>
      )}
      {targets.length > 0 && (
        <Field id="target" label="Target environment">
          <Select
            id="target"
            value={targetId}
            onValueChange={setTarget}
            items={targets.map(({ id, name }) => ({ value: id, label: name }))}
          />
        </Field>
      )}
    </ConfirmDialog>
  );
}

function RollbackDialog({
  environment,
  deployment,
  onClose,
}: {
  environment: Environment;
  deployment: Deployment;
  onClose: () => void;
}) {
  const requestId = useRequestId(environment.id, deployment.id);
  return (
    <ConfirmDialog
      title="Roll back"
      description={
        <>
          Deploys <DeploymentName deployment={deployment} /> to {environment.name} again: release{" "}
          <ShortId id={deployment.releaseId} />
          {deployment.assetRevisionId && (
            <>
              {" "}
              with asset revision <ShortId id={deployment.assetRevisionId} />
            </>
          )}
          . Data and secrets stay as they are.
        </>
      }
      confirmLabel="Roll back"
      action={async () => {
        await api.deployments.rollback({ requestId, environmentId: environment.id, deploymentId: deployment.id });
        await refresh("deployments", "environment", "environments");
      }}
      onClose={onClose}
    />
  );
}

function DeploymentName({ deployment }: { deployment: Deployment }) {
  return <span {...stylex.props(styles.name)}>{deploymentName(deployment)}</span>;
}
