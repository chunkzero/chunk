import { Add01Icon, Delete02Icon, EditIcon } from "@hugeicons/core-free-icons";
import * as stylex from "@stylexjs/stylex";
import { useParams } from "@tanstack/react-router";
import { Fragment, useState } from "react";

import { ConfirmDialog } from "../../components/confirm-dialog.tsx";
import { Time } from "../../components/deployment-parts.tsx";
import { ErrorText } from "../../components/page.tsx";
import { Panel, PanelFooter, PanelNote } from "../../components/panel.tsx";
import { text } from "../../components/styles.ts";
import { Cell, Row, Table } from "../../components/table.tsx";
import { Button } from "../../components/ui/button.tsx";
import { Field } from "../../components/ui/field.tsx";
import { fieldStyles, Input } from "../../components/ui/input.tsx";
import { api, errorMessage, refresh, useRequestId } from "../../lib/client.ts";
import { timeAgo } from "../../lib/format.ts";
import { useSecrets } from "../../lib/queries.ts";
import { fonts, space } from "../../tokens.stylex.ts";

const styles = stylex.create({
  error: { padding: space.s4 },
  name: { overflowWrap: "break-word" },
  mono: { fontFamily: fonts.mono },
  buttons: { display: "flex", justifyContent: "flex-end" },
  value: { paddingBlock: space.s2, fontFamily: fonts.mono },
});

type Dialog = { kind: "set"; name?: string } | { kind: "delete"; name: string } | null;

/** The environment's secrets, whose values only ever go in. */
export function Secrets() {
  const { environment } = useParams({ from: "/p/$project/$environment" });
  const secrets = useSecrets(environment);
  const [dialog, setDialog] = useState<Dialog>(null);
  const close = () => setDialog(null);

  return (
    <Panel
      title="Secrets"
      action={
        <Button size="sm" variant="outline" icon={Add01Icon} onClick={() => setDialog({ kind: "set" })}>
          Add secret
        </Button>
      }
    >
      <ErrorText error={secrets.error ? errorMessage(secrets.error) : undefined} style={styles.error} />
      {secrets.isPending && <PanelNote>Loading…</PanelNote>}
      {secrets.data?.length === 0 && (
        <PanelNote>No secrets yet. Add the ones the game's chunk.toml requires, such as API keys.</PanelNote>
      )}
      {secrets.data && secrets.data.length > 0 && (
        <Table
          label="Secrets"
          columns={[
            { label: "Name" },
            { label: "Version", end: true },
            { label: "Updated" },
            { label: "Actions", hidden: true },
          ]}
        >
          {secrets.data.map((secret) => (
            <Row key={secret.name}>
              <Cell style={styles.name}>
                <span {...stylex.props(text.mono)}>
                  {secret.name.split(/(?<=_)/).map((part, index) => (
                    <Fragment key={index}>
                      {part}
                      <wbr />
                    </Fragment>
                  ))}
                </span>
              </Cell>
              <Cell end>{secret.version.toString()}</Cell>
              <Cell style={text.muted}>
                {secret.updateTime && <Time time={secret.updateTime}>{timeAgo(secret.updateTime)}</Time>}
              </Cell>
              <Cell>
                <div {...stylex.props(styles.buttons)}>
                  <Button
                    size="icon-sm"
                    variant="ghost"
                    icon={EditIcon}
                    aria-label={`Replace ${secret.name}`}
                    title="Replace"
                    onClick={() => setDialog({ kind: "set", name: secret.name })}
                  />
                  <Button
                    size="icon-sm"
                    variant="ghost"
                    icon={Delete02Icon}
                    aria-label={`Delete ${secret.name}`}
                    title="Delete"
                    onClick={() => setDialog({ kind: "delete", name: secret.name })}
                  />
                </div>
              </Cell>
            </Row>
          ))}
        </Table>
      )}
      <PanelFooter>
        Values are write-only: they can be replaced but never read here. Running environments receive changes without a
        redeploy.
      </PanelFooter>
      {dialog?.kind === "set" && <SetSecretDialog environment={environment} name={dialog.name} onClose={close} />}
      {dialog?.kind === "delete" && (
        <ConfirmDialog
          title="Delete secret"
          description={
            <>
              The environment stops receiving <span {...stylex.props(styles.mono)}>{dialog.name}</span>.
            </>
          }
          confirmLabel="Delete"
          destructive
          action={async () => {
            await api.secrets.deleteSecret({ environmentId: environment, name: dialog.name });
            await refresh("secrets");
          }}
          onClose={close}
        />
      )}
    </Panel>
  );
}

function SetSecretDialog({
  environment,
  name: existing,
  onClose,
}: {
  environment: string;
  name: string | undefined;
  onClose: () => void;
}) {
  const [name, setName] = useState(existing ?? "");
  const [value, setValue] = useState("");
  const requestId = useRequestId(environment, name, value);

  return (
    <ConfirmDialog
      title={existing ? "Replace secret" : "Add secret"}
      description={existing ? "The new value becomes the next version." : undefined}
      confirmLabel="Save"
      action={async () => {
        await api.secrets.setSecret({
          requestId,
          environmentId: environment,
          name,
          value: new TextEncoder().encode(value),
        });
        await refresh("secrets");
      }}
      onClose={onClose}
    >
      <Field id="secret-name" label="Name">
        <Input
          id="secret-name"
          required
          pattern="[A-Za-z_][A-Za-z0-9_]{0,127}"
          title="Letters, digits and underscores, not starting with a digit"
          autoComplete="off"
          style={styles.mono}
          readOnly={existing !== undefined}
          autoFocus={existing === undefined}
          value={name}
          onValueChange={setName}
        />
      </Field>
      <Field id="secret-value" label="Value">
        <textarea
          id="secret-value"
          rows={4}
          autoComplete="off"
          spellCheck={false}
          autoFocus={existing !== undefined}
          {...stylex.props(fieldStyles.field, styles.value)}
          value={value}
          onChange={(event) => setValue(event.target.value)}
        />
      </Field>
    </ConfirmDialog>
  );
}
