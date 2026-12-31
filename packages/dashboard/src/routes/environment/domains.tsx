import { Add01Icon } from "@hugeicons/core-free-icons";
import * as stylex from "@stylexjs/stylex";
import { useMutation } from "@tanstack/react-query";
import { useParams } from "@tanstack/react-router";
import { useState } from "react";

import { ConfirmDialog } from "../../components/confirm-dialog.tsx";
import { Copy } from "../../components/copy.tsx";
import { ErrorText } from "../../components/page.tsx";
import { listStyles, Panel, PanelNote } from "../../components/panel.tsx";
import { Status } from "../../components/status.tsx";
import { text } from "../../components/styles.ts";
import { Button } from "../../components/ui/button.tsx";
import { Field } from "../../components/ui/field.tsx";
import { Input } from "../../components/ui/input.tsx";
import { type DnsRecord, type Domain as DomainData, DomainState } from "../../gen/chunk/management/v1/domains_pb.ts";
import { api, errorMessage, refresh } from "../../lib/client.ts";
import { domainStatus } from "../../lib/format.ts";
import { useDomains } from "../../lib/queries.ts";
import { colors, fonts, radii, space } from "../../tokens.stylex.ts";

const wide = "@media (min-width: 40rem)";

const styles = stylex.create({
  error: { padding: space.s4 },
  mono: { fontFamily: fonts.mono },
  domain: {
    display: "flex",
    flexDirection: "column",
    gap: space.s3,
    paddingInline: space.s4,
    paddingBlock: space.s2_5,
  },
  heading: { display: "flex", flexWrap: "wrap", alignItems: "center", columnGap: space.s4, rowGap: space.s1 },
  hostname: { flex: 1, minWidth: { default: "100%", [wide]: 0 }, fontWeight: 500 },
  buttons: { display: "flex", gap: space.s1, marginInlineStart: "auto" },
  steps: { display: "flex", flexDirection: "column", gap: space.s4, paddingBlockEnd: space.s2 },
  step: { display: "grid", gridTemplateColumns: "auto minmax(0, 1fr)", columnGap: space.s3 },
  number: {
    display: "grid",
    placeItems: "center",
    width: "1.25rem",
    height: "1.25rem",
    borderRadius: "9999px",
    backgroundColor: colors.accent,
    color: colors.accentForeground,
  },
  content: { display: "flex", flexDirection: "column", alignItems: "flex-start", gap: space.s2 },
  records: {
    width: "100%",
    borderWidth: "1px",
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: radii.md,
  },
  record: {
    display: "grid",
    gridTemplateColumns: { default: "minmax(0, 1fr)", [wide]: "4rem minmax(0, 1fr)" },
    columnGap: space.s3,
    rowGap: space.s1,
    paddingInline: space.s3,
    paddingBlock: space.s2_5,
  },
  purpose: { marginBlockStart: space.s1 },
  parts: { display: "grid", gridTemplateColumns: "3rem minmax(0, 1fr)", columnGap: space.s3, rowGap: space.s1 },
});

type Dialog = { kind: "add" } | { kind: "remove"; domain: DomainData } | null;

/** The hostnames of the owner's that players can join through. */
export function Domains() {
  const { environment } = useParams({ from: "/p/$project/$environment" });
  const domains = useDomains(environment);
  const [dialog, setDialog] = useState<Dialog>(null);
  const close = () => setDialog(null);

  return (
    <Panel
      title="Domains"
      action={
        <Button size="sm" variant="outline" icon={Add01Icon} onClick={() => setDialog({ kind: "add" })}>
          Add domain
        </Button>
      }
    >
      <ErrorText error={domains.error ? errorMessage(domains.error) : undefined} style={styles.error} />
      {domains.isPending && <PanelNote>Loading…</PanelNote>}
      {domains.data?.length === 0 && (
        <PanelNote>No custom domains yet. Add one to let players join through a hostname of your own.</PanelNote>
      )}
      <ul>
        {domains.data?.map((domain) => (
          <Domain key={domain.id} domain={domain} onRemove={() => setDialog({ kind: "remove", domain })} />
        ))}
      </ul>
      {dialog?.kind === "add" && <AddDomainDialog environment={environment} onClose={close} />}
      {dialog?.kind === "remove" && (
        <ConfirmDialog
          title="Remove domain"
          description={
            <>
              Players can no longer join through <span {...stylex.props(styles.mono)}>{dialog.domain.hostname}</span>.
            </>
          }
          confirmLabel="Remove"
          destructive
          action={async () => {
            await api.domains.removeDomain({ domainId: dialog.domain.id });
            await refresh("domains");
          }}
          onClose={close}
        />
      )}
    </Panel>
  );
}

/** One line for a verified domain, with its records on demand; the steps to verify it for any other. */
function Domain({ domain, onRemove }: { domain: DomainData; onRemove: () => void }) {
  const verified = domain.state === DomainState.VERIFIED;
  const [open, setOpen] = useState(false);
  return (
    <li {...stylex.props(listStyles.row, styles.domain, text.body)}>
      <div {...stylex.props(styles.heading)}>
        <span title={domain.hostname} {...stylex.props(text.truncate, styles.hostname)}>
          {domain.hostname}
        </span>
        <Status status={domainStatus[domain.state]} />
        <div {...stylex.props(styles.buttons)}>
          {verified && (
            <Button
              size="xs"
              variant="ghost"
              aria-expanded={open}
              aria-label={`${open ? "Hide " : ""}DNS records of ${domain.hostname}`}
              onClick={() => setOpen(!open)}
            >
              {open ? "Hide DNS records" : "DNS records"}
            </Button>
          )}
          <Button size="xs" variant="ghost" aria-label={`Remove ${domain.hostname}`} onClick={onRemove}>
            Remove
          </Button>
        </div>
      </div>
      {verified ? open && <Records records={domain.dnsRecords} /> : <Steps domain={domain} />}
    </li>
  );
}

function Steps({ domain }: { domain: DomainData }) {
  const verify = useMutation({
    mutationFn: async () => (await api.domains.verifyDomain({ domainId: domain.id })).domain,
    onSuccess: () => refresh("domains"),
  });
  const notFound = !verify.isPending && verify.data?.state === DomainState.PENDING_VERIFICATION;
  return (
    <ol {...stylex.props(styles.steps)}>
      <li {...stylex.props(styles.step)}>
        <span aria-hidden {...stylex.props(styles.number, text.small, text.strong)}>
          1
        </span>
        <div {...stylex.props(styles.content)}>
          <p>
            Create {domain.dnsRecords.length === 1 ? "this record" : "these records"} where the domain's DNS is managed.
          </p>
          <Records records={domain.dnsRecords} />
        </div>
      </li>
      <li {...stylex.props(styles.step)}>
        <span aria-hidden {...stylex.props(styles.number, text.small, text.strong)}>
          2
        </span>
        <div {...stylex.props(styles.content)}>
          <p>Verify the domain once DNS has them. Players can join through it from then on.</p>
          <Button size="sm" disabled={verify.isPending} onClick={() => verify.mutate()}>
            {verify.isPending ? "Checking…" : "Verify"}
          </Button>
          <div role="status">
            {notFound && (
              <p {...stylex.props(text.muted)}>
                The TXT record was not found yet. DNS changes can take a while to spread.
              </p>
            )}
          </div>
          <ErrorText error={verify.error ? errorMessage(verify.error) : undefined} />
        </div>
      </li>
    </ol>
  );
}

const purposes: Record<string, string> = {
  TXT: "Proves that the domain is yours.",
  SRV: "Sends players here. The value is its priority, weight, port and target, which some providers ask for one by one.",
  CNAME: "Sends players here.",
};

function Records({ records }: { records: DnsRecord[] }) {
  return (
    <ul {...stylex.props(styles.records)}>
      {records.map(({ type, name, value }) => (
        <li key={`${type} ${name} ${value}`} {...stylex.props(listStyles.row, styles.record)}>
          <span {...stylex.props(text.strong)}>{type}</span>
          <div>
            <dl {...stylex.props(styles.parts)}>
              <dt {...stylex.props(text.muted)}>Name</dt>
              <dd {...stylex.props(text.truncate)}>
                <Copy value={name} label={`${type} name`} />
              </dd>
              <dt {...stylex.props(text.muted)}>Value</dt>
              <dd {...stylex.props(text.truncate)}>
                <Copy value={value} label={`${type} value`} />
              </dd>
            </dl>
            {purposes[type] && <p {...stylex.props(styles.purpose, text.small, text.muted)}>{purposes[type]}</p>}
          </div>
        </li>
      ))}
    </ul>
  );
}

function AddDomainDialog({ environment, onClose }: { environment: string; onClose: () => void }) {
  const [hostname, setHostname] = useState("");
  return (
    <ConfirmDialog
      title="Add domain"
      description="Players join through this hostname once its DNS records are in place and verified."
      confirmLabel="Add"
      action={async () => {
        await api.domains.addDomain({ environmentId: environment, hostname: hostname.trim() });
        await refresh("domains");
      }}
      onClose={onClose}
    >
      <Field id="hostname" label="Hostname">
        <Input
          id="hostname"
          required
          autoFocus
          autoComplete="off"
          placeholder="play.example.com"
          style={styles.mono}
          value={hostname}
          onValueChange={setHostname}
        />
      </Field>
    </ConfirmDialog>
  );
}
