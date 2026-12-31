import * as stylex from "@stylexjs/stylex";
import { useState } from "react";

import { errorMessage } from "../lib/client.ts";
import { formatBytes, timeAgo } from "../lib/format.ts";
import { useAssetRevisions } from "../lib/queries.ts";
import { colors, radii, space } from "../tokens.stylex.ts";
import { Time } from "./deployment-parts.tsx";
import { ErrorText } from "./page.tsx";
import { Panel, PanelFooter, PanelNote } from "./panel.tsx";
import { ShortId } from "./release.tsx";
import { text } from "./styles.ts";
import { Cell, Row, Table } from "./table.tsx";
import { Button } from "./ui/button.tsx";

const styles = stylex.create({
  error: { padding: space.s4 },
  head: {
    marginInlineStart: space.s2,
    paddingInline: space.s1_5,
    paddingBlock: "0.125rem",
    borderRadius: radii.sm,
    backgroundColor: colors.accent,
    color: colors.accentForeground,
  },
});

const few = 5;

/** The project's published assets, newest first. */
export function AssetRevisions({ projectId }: { projectId: string }) {
  const { data, error } = useAssetRevisions(projectId);
  const [all, setAll] = useState(false);
  const revisions = data?.revisions ?? [];
  // Hiding a single row would take as much room as showing it.
  const many = revisions.length > few + 1;
  return (
    <Panel title="Asset revisions">
      <ErrorText error={error ? errorMessage(error) : undefined} style={styles.error} />
      {!data && !error && <PanelNote>Loading…</PanelNote>}
      {data && revisions.length === 0 && (
        <PanelNote>
          No assets yet. Run <code {...stylex.props(text.mono)}>chunk assets push</code> to publish them.
        </PanelNote>
      )}
      {revisions.length > 0 && (
        <Table
          label="Asset revisions"
          columns={[{ label: "Revision" }, { label: "Size", end: true }, { label: "Published", end: true }]}
        >
          {(many && !all ? revisions.slice(0, few) : revisions).map((revision) => (
            <Row key={revision.id}>
              <Cell>
                <ShortId id={revision.id} />
                {revision.id === data?.headId && (
                  <span title="What chunk assets pull fetches" {...stylex.props(styles.head, text.small, text.strong)}>
                    Head
                  </span>
                )}
              </Cell>
              <Cell end>{formatBytes(revision.sizeBytes)}</Cell>
              <Cell end style={text.muted}>
                {revision.createTime && <Time time={revision.createTime}>{timeAgo(revision.createTime)}</Time>}
              </Cell>
            </Row>
          ))}
        </Table>
      )}
      {many && (
        <PanelFooter>
          <Button size="xs" variant="ghost" aria-expanded={all} onClick={() => setAll(!all)}>
            {all ? "Show fewer" : `Show all ${revisions.length}`}
          </Button>
        </PanelFooter>
      )}
    </Panel>
  );
}
