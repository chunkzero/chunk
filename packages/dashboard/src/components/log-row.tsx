import * as stylex from "@stylexjs/stylex";
import { memo, type ReactNode, useEffect, useLayoutEffect, useRef, useState } from "react";

import { type LogEntry, LogSeverity } from "../gen/chunk/management/v1/common_pb.ts";
import { formatCount } from "../lib/format.ts";
import { messageParts, sourceName, timeOf } from "../lib/log-lines.ts";
import { colors, fonts, fontSizes, radii, space } from "../tokens.stylex.ts";
import { Copy } from "./copy.tsx";
import { text } from "./styles.ts";
import { Button } from "./ui/button.tsx";

const wide = "@media (min-width: 48rem)";
/** Fixed, so the list knows its height without laying out rows out of view. */
const rowHeight = { default: "1.75rem", [wide]: "1.375rem" };

const styles = stylex.create({
  item: {
    borderInlineStartWidth: "3px",
    borderInlineStartStyle: "solid",
    borderInlineStartColor: "transparent",
  },
  line: {
    display: "flex",
    alignItems: "center",
    gap: { default: space.s2, [wide]: space.s3 },
    height: rowHeight,
    paddingInlineStart: space.s1_5,
    paddingInlineEnd: space.s4,
    whiteSpace: "nowrap",
    cursor: "pointer",
    backgroundColor: { default: null, ":hover": colors.subtle, ":focus-within": colors.accent },
  },
  toggle: {
    flexShrink: 0,
    width: space.s4,
    height: space.s4,
    lineHeight: "1rem",
    textAlign: "center",
    borderRadius: radii.sm,
    cursor: "pointer",
    color: colors.mutedForeground,
    outline: { default: "none", ":focus-visible": `2px solid ${colors.ring}` },
    transform: "rotate(0deg)",
  },
  turned: { transform: "rotate(90deg)" },
  time: { flexShrink: 0, fontVariantNumeric: "tabular-nums" },
  source: {
    flexShrink: 0,
    width: { default: null, [wide]: "calc(var(--log-source) * 1ch)" },
    maxWidth: { default: "8ch", [wide]: "none" },
  },
  // A column where there is room; on phones only lines with a label take space for it.
  severity: { flexShrink: 0, width: { default: null, [wide]: "5ch" } },
  wideOnly: { display: { default: "none", [wide]: "inline" } },
  message: { minWidth: 0, overflow: "hidden", textOverflow: "ellipsis" },
  field: { marginInlineStart: "0.75ch" },
  chip: {
    flexShrink: 0,
    paddingInline: space.s1_5,
    borderRadius: radii.sm,
    backgroundColor: colors.subtle,
    lineHeight: "1rem",
  },
  details: {
    display: "flex",
    flexDirection: "column",
    gap: space.s3,
    paddingBlock: space.s3,
    paddingInlineStart: { default: space.s4, [wide]: `calc(${space.s6} + ${space.s2_5})` },
    paddingInlineEnd: space.s4,
    borderBlockWidth: "1px",
    borderBlockStyle: "solid",
    borderBlockColor: colors.border,
    backgroundColor: colors.background,
  },
  whole: {
    maxHeight: "24rem",
    overflow: "auto",
    fontFamily: fonts.mono,
    whiteSpace: "pre-wrap",
    overflowWrap: "anywhere",
  },
  selectAll: { userSelect: "all" },
  facts: {
    display: "grid",
    gridTemplateColumns: "max-content minmax(0, 1fr)",
    columnGap: space.s4,
    rowGap: space.s1,
    fontFamily: fonts.sans,
    fontSize: fontSizes.xs,
  },
  copy: { alignSelf: "flex-start", fontFamily: fonts.sans },
});

// Labels mix in the text color, since small text needs more contrast than an edge.
const tones = stylex.create({
  error: {
    borderInlineStartColor: colors.destructive,
    backgroundColor: `color-mix(in oklab, ${colors.destructive} 7%, transparent)`,
  },
  warning: { borderInlineStartColor: colors.warning },
  errorLabel: { fontWeight: 600, color: `color-mix(in oklab, ${colors.destructive} 80%, ${colors.foreground})` },
  warningLabel: { fontWeight: 600, color: `color-mix(in oklab, ${colors.warning} 70%, ${colors.foreground})` },
});

const labels: Partial<Record<LogSeverity, { short: string; style: stylex.StyleXStyles }>> = {
  [LogSeverity.DEBUG]: { short: "debug", style: text.muted },
  [LogSeverity.WARN]: { short: "warn", style: tones.warningLabel },
  [LogSeverity.ERROR]: { short: "error", style: tones.errorLabel },
};

const two = (value: number) => String(value).padStart(2, "0");
const clockOf = (time: Date) => `${two(time.getHours())}:${two(time.getMinutes())}:${two(time.getSeconds())}`;
const exact = new Intl.DateTimeFormat("en", {
  year: "numeric",
  month: "short",
  day: "numeric",
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  fractionalSecondDigits: 3,
  hourCycle: "h23",
  timeZoneName: "short",
});

/** One line, or the same one repeated from `first` to `last`, which opens to show all of it. */
export const LogRow = memo(function LogRow({
  id,
  first,
  last,
  count,
  open,
  onToggle,
}: {
  id: string;
  first: LogEntry;
  last: LogEntry;
  count: number;
  open: boolean;
  onToggle: (id: string) => void;
}) {
  const time = new Date(timeOf(last));
  const [line = "", ...rest] = last.message.trimEnd().split("\n");
  const label = labels[last.severity];
  const source = sourceName(last);
  return (
    <li
      data-line
      {...stylex.props(
        styles.item,
        last.severity === LogSeverity.ERROR && tones.error,
        last.severity === LogSeverity.WARN && tones.warning,
      )}
    >
      <div
        onClick={() => {
          // Selecting text ends in a click too.
          if (window.getSelection()?.isCollapsed !== false) onToggle(id);
        }}
        {...stylex.props(styles.line)}
      >
        <button
          type="button"
          tabIndex={-1}
          aria-expanded={open}
          aria-label={[clockOf(time), source, label?.short, line, count > 1 && `${count} times`]
            .filter(Boolean)
            .join(" ")}
          onClick={(event) => {
            event.stopPropagation();
            onToggle(id);
          }}
          {...stylex.props(styles.toggle, open && styles.turned)}
        >
          ›
        </button>
        <time dateTime={time.toISOString()} {...stylex.props(styles.time)}>
          {clockOf(time)}
          <span {...stylex.props(styles.wideOnly, text.muted)}>.{String(time.getMilliseconds()).padStart(3, "0")}</span>
        </time>
        <span title={source} {...stylex.props(text.truncate, styles.source, text.muted)}>
          {source}
        </span>
        <span {...stylex.props(styles.severity, label ? label.style : styles.wideOnly)}>{label?.short}</span>
        <Message line={line} quiet={last.severity === LogSeverity.DEBUG} />
        {rest.length > 0 && (
          <span {...stylex.props(styles.chip, text.muted)}>
            +{rest.length}
            <span {...stylex.props(styles.wideOnly)}>{rest.length === 1 ? " line" : " lines"}</span>
          </span>
        )}
        {count > 1 && (
          <span title={`Logged ${count} times in a row`} {...stylex.props(styles.chip, text.strong)}>
            ×{formatCount(count)}
          </span>
        )}
      </div>
      {open && <Details first={first} last={last} count={count} />}
    </li>
  );
});

function Message({ line, quiet }: { line: string; quiet: boolean }) {
  return (
    <span {...stylex.props(styles.message, quiet && text.muted)}>
      {messageParts(line).map((part, index) => (
        <span key={index}>
          {index > 0 && " "}
          {"key" in part ? (
            <span {...stylex.props(index > 0 && styles.field)}>
              <span {...stylex.props(text.muted)}>{part.key}=</span>
              {part.value}
            </span>
          ) : (
            part.text
          )}
        </span>
      ))}
    </span>
  );
}

function Details({ first, last, count }: { first: LogEntry; last: LogEntry; count: number }) {
  const element = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    // Newer browsers return a promise, which an effect must not.
    void element.current?.scrollIntoView({ block: "nearest" });
  }, []);
  return (
    <div ref={element} {...stylex.props(styles.details)}>
      <pre {...stylex.props(styles.whole, !navigator.clipboard && styles.selectAll)}>{last.message}</pre>
      <dl {...stylex.props(styles.facts)}>
        <Fact label="Time">{exact.format(timeOf(last))}</Fact>
        {count > 1 && (
          <Fact label="Repeated">
            {formatCount(count)} times since {exact.format(timeOf(first))}
          </Fact>
        )}
        {last.appId ? <Fact label="App">{last.appId}</Fact> : <Fact label="Source">{sourceName(last)}</Fact>}
        <Fact label="Instance">
          <Copy value={last.instanceId} label="instance ID" />
        </Fact>
        {last.deploymentId && (
          <Fact label="Deployment">
            <Copy value={last.deploymentId} label="deployment ID" />
          </Fact>
        )}
      </dl>
      {navigator.clipboard && <CopyMessage message={last.message} />}
    </div>
  );
}

function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <>
      <dt {...stylex.props(text.muted)}>{label}</dt>
      <dd {...stylex.props(text.number)}>{children}</dd>
    </>
  );
}

function CopyMessage({ message }: { message: string }) {
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(false), 1500);
    return () => clearTimeout(timer);
  }, [copied]);
  return (
    <Button
      size="xs"
      variant="outline"
      onClick={() => void navigator.clipboard.writeText(message).then(() => setCopied(true))}
      style={styles.copy}
    >
      {copied ? "Copied" : "Copy message"}
    </Button>
  );
}
