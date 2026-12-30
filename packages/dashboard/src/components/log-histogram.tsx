import * as stylex from "@stylexjs/stylex";
import { type KeyboardEvent, type PointerEvent, useEffect, useId, useMemo, useRef, useState } from "react";

import type { LogEntry } from "../gen/chunk/management/v1/common_pb.ts";
import { formatCount } from "../lib/format.ts";
import { type Bucket, bucketLines } from "../lib/log-lines.ts";
import { timeTicks } from "../lib/scale.ts";
import { colors, radii, space } from "../tokens.stylex.ts";
import { text } from "./styles.ts";

const barsHeight = 44;
const axisHeight = 18;
/** The narrowest a bar and its gap get. */
const pitch = 8;
/** Keeps one error visible beside hundreds of other lines. */
const leastHeight = 3;

const styles = stylex.create({
  frame: {
    flexShrink: 0,
    paddingInline: space.s4,
    paddingBlockStart: space.s2_5,
    paddingBlockEnd: space.s1,
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
  },
  caption: {
    display: "flex",
    flexWrap: "wrap",
    justifyContent: "space-between",
    columnGap: space.s4,
    marginBlockEnd: space.s2,
  },
  legend: { display: "flex", gap: space.s3 },
  key: { display: "inline-flex", alignItems: "center", gap: space.s1_5 },
  swatch: { flexShrink: 0, width: space.s2, height: space.s2, borderRadius: radii.xs },
  plot: {
    position: "relative",
    height: `${barsHeight + axisHeight}px`,
    cursor: "pointer",
    borderRadius: radii.xs,
    outline: { default: "none", ":focus-visible": `2px solid ${colors.ring}` },
    outlineOffset: "2px",
  },
  svg: { width: "100%", height: "100%", overflow: "visible" },
  base: { stroke: colors.border, strokeWidth: 1, shapeRendering: "crispEdges" },
  tick: { fill: colors.mutedForeground, fontSize: "11px", fontVariantNumeric: "tabular-nums" },
  picked: { fill: `color-mix(in oklab, ${colors.mutedForeground} 16%, transparent)` },
  tooltip: {
    position: "absolute",
    top: `${barsHeight + 4}px`,
    zIndex: 10,
    display: "flex",
    flexDirection: "column",
    gap: space.s1,
    minWidth: "11rem",
    padding: space.s2,
    borderWidth: "1px",
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: radii.md,
    backgroundColor: colors.card,
    boxShadow: "0 6px 20px rgb(0 0 0 / 0.12)",
    pointerEvents: "none",
    whiteSpace: "nowrap",
  },
  from: (left: number) => ({ left: `${left}px` }),
  until: (right: number) => ({ right: `${right}px` }),
  value: { marginInlineStart: "auto", paddingInlineStart: space.s3, fontWeight: 600 },
});

const neutral = `color-mix(in oklab, ${colors.mutedForeground} 50%, ${colors.card})`;
const fills = stylex.create({
  errors: { fill: colors.destructive, backgroundColor: colors.destructive },
  warnings: { fill: colors.warning, backgroundColor: colors.warning },
  other: { fill: neutral, backgroundColor: neutral },
});

/** From the baseline up. */
const parts = [
  { id: "errors", label: "Errors" },
  { id: "warnings", label: "Warnings" },
  { id: "other", label: "Other" },
] as const;

const dayMs = 86_400_000;
const formatters = {
  day: new Intl.DateTimeFormat("en", { month: "short", day: "numeric" }),
  minutes: new Intl.DateTimeFormat("en", { hour: "2-digit", minute: "2-digit", hourCycle: "h23" }),
  seconds: new Intl.DateTimeFormat("en", { timeStyle: "medium", hourCycle: "h23" }),
};

/** Two times with their days, the second one's only where it differs. */
function formatSpan(start: number, end: number, seconds: boolean) {
  const time = seconds ? formatters.seconds : formatters.minutes;
  const [startDay, endDay] = [formatters.day.format(start), formatters.day.format(end)];
  const from = `${startDay}, ${time.format(start)}`;
  if (startDay !== endDay) return `${from} – ${endDay}, ${time.format(end)}`;
  return time.format(start) === time.format(end) ? from : `${from} – ${time.format(end)}`;
}

const total = (bucket: Bucket) => bucket.errors + bucket.warnings + bucket.other;

/** When lines were logged, by severity; picking a bar calls `onPick` with its time. */
export function LogHistogram({
  entries,
  span,
  onPick,
}: {
  entries: LogEntry[];
  span: { start: number; end: number };
  onPick: (time: number) => void;
}) {
  const element = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(0);
  useEffect(() => {
    if (!element.current) return;
    const observer = new ResizeObserver(([entry]) => setWidth(entry?.contentRect.width ?? 0));
    observer.observe(element.current);
    return () => observer.disconnect();
  }, []);

  const hintId = useId();
  // By time, so that new lines don't move it to another bar.
  const [pickedTime, setPickedTime] = useState<number>();
  const { step, buckets } = useMemo(
    () => bucketLines(entries, span, Math.max(20, Math.floor(width / pitch))),
    [entries, span, width],
  );
  const start = buckets[0]!.start;
  const end = start + buckets.length * step;
  const barWidth = width / buckets.length;
  const highest = Math.max(1, ...buckets.map(total));
  const filled = buckets.filter((bucket) => total(bucket) > 0);
  const picked =
    pickedTime === undefined
      ? undefined
      : buckets.find(({ start }) => pickedTime < start + step && pickedTime >= start);
  const totals = parts.map((part) => ({
    ...part,
    count: buckets.reduce((sum, bucket) => sum + bucket[part.id], 0),
  }));

  const at = (event: { clientX: number; currentTarget: Element }) => {
    const index = Math.floor((event.clientX - event.currentTarget.getBoundingClientRect().left) / barWidth);
    return buckets[Math.min(buckets.length - 1, Math.max(0, index))]!.start;
  };
  const onKeyDown = (event: KeyboardEvent) => {
    if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      if (picked) onPick(picked.start);
      return;
    }
    const to = {
      ArrowLeft: filled.findLast((bucket) => bucket.start < (pickedTime ?? Infinity)) ?? filled[0],
      ArrowRight: filled.find((bucket) => bucket.start > (pickedTime ?? -Infinity)) ?? filled.at(-1),
      Home: filled[0],
      End: filled.at(-1),
    }[event.key];
    if (!to) return;
    event.preventDefault();
    setPickedTime(to.start);
  };

  return (
    <div {...stylex.props(styles.frame)}>
      <div {...stylex.props(styles.caption, text.small, text.muted, text.number)}>
        <span>{formatSpan(span.start, span.end, span.end - span.start < 600_000)}</span>
        <span {...stylex.props(styles.legend)}>
          {totals.map(
            ({ id, label, count }) =>
              count > 0 && (
                <span key={id} {...stylex.props(styles.key)}>
                  <span {...stylex.props(styles.swatch, fills[id])} />
                  {label} {formatCount(count)}
                </span>
              ),
          )}
        </span>
      </div>
      <div
        ref={element}
        role="group"
        aria-label="Lines over time"
        aria-describedby={hintId}
        tabIndex={0}
        onPointerMove={(event: PointerEvent<HTMLDivElement>) => setPickedTime(at(event))}
        onPointerLeave={() => setPickedTime(undefined)}
        onClick={(event) => onPick(at(event))}
        onFocus={(event) => event.currentTarget.matches(":focus-visible") && setPickedTime(filled.at(-1)?.start)}
        onBlur={() => setPickedTime(undefined)}
        onKeyDown={onKeyDown}
        {...stylex.props(styles.plot)}
      >
        <span id={hintId} hidden>
          Use the arrow keys to read counts, and Enter to go to the lines.
        </span>
        {width > 0 && (
          <svg aria-hidden {...stylex.props(styles.svg)}>
            {picked && (
              <rect
                x={((picked.start - start) / step) * barWidth}
                width={barWidth}
                height={barsHeight}
                {...stylex.props(styles.picked)}
              />
            )}
            {buckets.map((bucket, index) => (
              <Bar key={bucket.start} bucket={bucket} x={index * barWidth} width={barWidth} highest={highest} />
            ))}
            <line x1={0} x2={width} y1={barsHeight + 0.5} y2={barsHeight + 0.5} {...stylex.props(styles.base)} />
            {timeTicks(start, end, Math.max(2, Math.floor(width / 90))).map((tick) => {
              const x = ((tick - start) / (end - start)) * width;
              return (
                x > 16 &&
                x < width - 16 && (
                  <text key={tick} x={x} y={barsHeight + 14} textAnchor="middle" {...stylex.props(styles.tick)}>
                    {(end - start > 2 * dayMs ? formatters.day : formatters.minutes).format(tick)}
                  </text>
                )
              );
            })}
          </svg>
        )}
        {picked && <Tooltip bucket={picked} step={step} x={((picked.start - start) / step) * barWidth} width={width} />}
      </div>
    </div>
  );
}

function Bar({ bucket, x, width, highest }: { bucket: Bucket; x: number; width: number; highest: number }) {
  const gap = width > 6 ? 2 : 1;
  let y = barsHeight;
  return parts.map(({ id }) => {
    if (bucket[id] === 0) return null;
    const height = Math.max(leastHeight, (bucket[id] / highest) * barsHeight);
    y -= height;
    // The gap above each part tells it from the next where colors don't.
    return (
      <rect
        key={id}
        x={x + gap / 2}
        y={Math.max(0, y)}
        width={width - gap}
        height={height - (id === "other" ? 0 : 1)}
        {...stylex.props(fills[id])}
      />
    );
  });
}

function Tooltip({ bucket, step, x, width }: { bucket: Bucket; step: number; x: number; width: number }) {
  return (
    <div
      role="status"
      {...stylex.props(
        styles.tooltip,
        x > width / 2 ? styles.until(Math.max(0, width - x - 24)) : styles.from(Math.max(0, x - 16)),
        text.small,
        text.number,
      )}
    >
      <span {...stylex.props(text.muted)}>
        {step >= dayMs
          ? formatters.day.format(bucket.start)
          : formatSpan(bucket.start, bucket.start + step, step < 60_000)}
      </span>
      {total(bucket) === 0 && <span>No lines</span>}
      {total(bucket) > 0 &&
        parts.map(({ id, label }) => (
          <span key={id} {...stylex.props(styles.key)}>
            <span {...stylex.props(styles.swatch, fills[id])} />
            {label}
            <span {...stylex.props(styles.value)}>{formatCount(bucket[id])}</span>
          </span>
        ))}
    </div>
  );
}
