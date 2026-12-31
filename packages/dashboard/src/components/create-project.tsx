import { useNavigate } from "@tanstack/react-router";
import { useState } from "react";

import type { Owner } from "../gen/chunk/management/v1/auth_pb.ts";
import { api, refresh, useRequestId } from "../lib/client.ts";
import { ConfirmDialog } from "./confirm-dialog.tsx";
import { Field } from "./ui/field.tsx";
import { Input } from "./ui/input.tsx";
import { Select } from "./ui/select.tsx";

/** Creates a project; callers with several owners pick its owner, and the service picks the only one otherwise. */
export function CreateProjectDialog({ owners, onClose }: { owners: readonly Owner[]; onClose: () => void }) {
  const [name, setName] = useState("");
  const [ownerId, setOwnerId] = useState(owners.length > 1 ? (owners[0]?.id ?? "") : "");
  const navigate = useNavigate();
  const requestId = useRequestId(name, ownerId);
  return (
    <ConfirmDialog
      title="New project"
      description="A project holds a game's environments, such as staging and production."
      confirmLabel="Create"
      disabled={!name.trim()}
      action={async () => {
        const { project } = await api.projects.createProject({ requestId, name: name.trim(), ownerId });
        await refresh("projects");
        if (project) await navigate({ to: "/p/$project", params: { project: project.id } });
      }}
      onClose={onClose}
    >
      <Field id="project-name" label="Name" hint="Lowercase letters, digits and hyphens.">
        <Input
          id="project-name"
          aria-describedby="project-name-hint"
          required
          autoFocus
          autoComplete="off"
          placeholder="survival"
          value={name}
          onValueChange={setName}
        />
      </Field>
      {owners.length > 1 && (
        <Field id="project-owner" label="Owner">
          <Select
            id="project-owner"
            value={ownerId}
            onValueChange={setOwnerId}
            items={owners.map((owner) => ({ value: owner.id, label: owner.displayName }))}
          />
        </Field>
      )}
    </ConfirmDialog>
  );
}
