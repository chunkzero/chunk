import { useNavigate } from "@tanstack/react-router";
import { useState } from "react";

import { api, refresh, useRequestId } from "../lib/client.ts";
import { ConfirmDialog } from "./confirm-dialog.tsx";
import { Field } from "./ui/field.tsx";
import { Input } from "./ui/input.tsx";

/** Creates an empty environment in a project and opens it. */
export function CreateEnvironmentDialog({ projectId, onClose }: { projectId: string; onClose: () => void }) {
  const [name, setName] = useState("");
  const navigate = useNavigate();
  const requestId = useRequestId(projectId, name);
  return (
    <ConfirmDialog
      title="New environment"
      description="An environment runs the game with its own data, secrets and address. It starts once something is deployed to it."
      confirmLabel="Create"
      disabled={!name}
      action={async () => {
        const { environment } = await api.projects.createEnvironment({ requestId, projectId, name });
        await refresh("environments");
        if (environment) {
          await navigate({
            to: "/p/$project/$environment",
            params: { project: projectId, environment: environment.id },
          });
        }
      }}
      onClose={onClose}
    >
      <Field id="environment-name" label="Name" hint="Lowercase letters, digits and hyphens.">
        <Input
          id="environment-name"
          aria-describedby="environment-name-hint"
          required
          autoFocus
          autoComplete="off"
          autoCapitalize="none"
          spellCheck={false}
          pattern="[a-z0-9]([a-z0-9\-]{0,61}[a-z0-9])?"
          title="1 to 63 lowercase letters, digits and hyphens, starting and ending with a letter or digit"
          placeholder="staging"
          value={name}
          onValueChange={setName}
        />
      </Field>
    </ConfirmDialog>
  );
}
