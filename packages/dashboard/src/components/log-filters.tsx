import * as stylex from "@stylexjs/stylex";
import { useId } from "react";

import { formatCount } from "../lib/format.ts";
import { severityChoices } from "../lib/log-search.ts";
import { colors, space } from "../tokens.stylex.ts";
import { Dot } from "./status.tsx";
import { text } from "./styles.ts";
import { Button } from "./ui/button.tsx";
import { Input } from "./ui/input.tsx";
import { Select } from "./ui/select.tsx";

const wide = "@media (min-width: 48rem)";

const styles = stylex.create({
  bar: { display: "flex", flexWrap: "wrap", alignItems: "center", gap: space.s2, flexShrink: 0 },
  search: { flex: 1, minWidth: "8rem", maxWidth: { default: null, [wide]: "24rem" } },
  // On phones the choices share a second row, below the search and the toggle.
  choice: {
    order: { default: 1, [wide]: 0 },
    flexGrow: { default: 1, [wide]: 0 },
    flexBasis: { default: "40%", [wide]: "auto" },
    minWidth: 0,
    width: { default: null, [wide]: "10.5rem" },
  },
  count: {
    order: { default: 2, [wide]: 0 },
    flexBasis: { default: "100%", [wide]: "auto" },
    marginInlineStart: { default: 0, [wide]: "auto" },
  },
  follow: { height: "2.25rem", paddingInline: space.s3 },
  following: { backgroundColor: colors.accent, color: colors.accentForeground },
  hidden: { position: "absolute", width: "1px", height: "1px", overflow: "hidden", clipPath: "inset(50%)" },
});

export function LogFilters({
  search,
  onSearch,
  severity,
  onSeverity,
  source,
  sources,
  onSource,
  follow,
  onFollow,
  shown,
  loaded,
}: {
  search: string;
  onSearch: (search: string) => void;
  severity: string;
  onSeverity: (severity: string) => void;
  source: string;
  sources: { value: string; label: string }[];
  onSource: (source: string) => void;
  follow: boolean;
  onFollow: (follow: boolean) => void;
  shown: number;
  loaded: number;
}) {
  const id = useId();
  const noun = loaded === 1 ? "line" : "lines";
  return (
    <div role="search" aria-label="Filters" {...stylex.props(styles.bar)}>
      <Input
        type="search"
        aria-label="Search messages"
        placeholder="Search messages"
        value={search}
        onValueChange={onSearch}
        style={styles.search}
      />
      <div {...stylex.props(styles.choice)}>
        <label htmlFor={`${id}severity`} {...stylex.props(styles.hidden)}>
          Severity
        </label>
        <Select id={`${id}severity`} value={severity} onValueChange={onSeverity} items={severityChoices} />
      </div>
      <div {...stylex.props(styles.choice)}>
        <label htmlFor={`${id}source`} {...stylex.props(styles.hidden)}>
          Source
        </label>
        <Select id={`${id}source`} value={source} onValueChange={onSource} items={sources} />
      </div>
      <span role="status" {...stylex.props(styles.count, text.small, text.muted, text.number)}>
        {shown === loaded
          ? `${formatCount(loaded)} ${noun}`
          : `${formatCount(shown)} of ${formatCount(loaded)} ${noun}`}
      </span>
      <Button
        variant="outline"
        aria-pressed={follow}
        title={follow ? "New lines appear as they are logged" : "Show new lines as they are logged"}
        onClick={() => onFollow(!follow)}
        style={[styles.follow, follow && styles.following]}
      >
        <Dot tone={follow ? "success" : "muted"} />
        Follow
      </Button>
    </div>
  );
}
