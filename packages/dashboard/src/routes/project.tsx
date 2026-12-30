import { Code, ConnectError } from "@connectrpc/connect";
import { Add01Icon } from "@hugeicons/core-free-icons";
import * as stylex from "@stylexjs/stylex";
import { useParams } from "@tanstack/react-router";
import { useState } from "react";

import { AssetRevisions } from "../components/asset-revisions.tsx";
import { CreateEnvironmentDialog } from "../components/create-environment.tsx";
import { DeployGuideLink } from "../components/deploy-guide.tsx";
import { EnvironmentTable } from "../components/environments.tsx";
import { EmptyState, ErrorText, Page, PageHeader } from "../components/page.tsx";
import { Panel, PanelNote } from "../components/panel.tsx";
import { text } from "../components/styles.ts";
import { Button } from "../components/ui/button.tsx";
import { errorMessage } from "../lib/client.ts";
import { useEnvironments, useProject } from "../lib/queries.ts";
import { Missing } from "./missing.tsx";

/** A project's environments and the assets published for them. */
export function Project() {
  const { project: projectId } = useParams({ from: "/p/$project" });
  const project = useProject(projectId);
  const environments = useEnvironments(projectId);
  const [creating, setCreating] = useState(false);
  if (project.error && ConnectError.from(project.error).code === Code.NotFound) return <Missing />;
  const error = project.error ?? environments.error;

  return (
    <Page>
      <PageHeader
        title={project.data?.name ?? "…"}
        actions={
          <Button size="sm" icon={Add01Icon} onClick={() => setCreating(true)}>
            New environment
          </Button>
        }
      />
      <ErrorText error={error ? errorMessage(error) : undefined} />
      {environments.data?.length === 0 ? (
        <EmptyState>
          <p>
            No environments yet. Create one, such as staging, then run{" "}
            <code {...stylex.props(text.mono)}>chunk deploy --env staging</code> in the game's project, as the{" "}
            <DeployGuideLink /> shows.
          </p>
        </EmptyState>
      ) : (
        <Panel title="Environments">
          {environments.data ? (
            <EnvironmentTable label="Environments" environments={environments.data} />
          ) : (
            <PanelNote>{environments.error ? "Environments could not be loaded." : "Loading…"}</PanelNote>
          )}
        </Panel>
      )}
      <AssetRevisions key={projectId} projectId={projectId} />
      {creating && <CreateEnvironmentDialog projectId={projectId} onClose={() => setCreating(false)} />}
    </Page>
  );
}
