import * as stylex from "@stylexjs/stylex";
import {
  type KeyboardEvent,
  type PointerEvent,
  type ReactNode,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from "react";

import type { Metrics, Point } from "../lib/metrics.ts";
import { runs, timeTicks, valueTicks } from "../lib/scale.ts";
import { colors, fontSizes, radii, series as hues, space } from "../tokens.stylex.ts";
import { Panel } from "./panel.tsx";
import { text } from "./styles.ts";

const height = 176;
const inset = { top: 18, right: 8, bottom: 22, left: 52 };

/** Half the width of the widest time label, which the last one keeps from the edge. */
const tickReach = 20;

const styles = stylex.create({
  panel: { display: "flex", flexDirection: "column" },
  /** At the bottom, so charts beside each other line up whether or not they have a legend. */
  frame: {
    display: "flex",
    flexDirection: "column",
    justifyContent: "flex-end",
    flex: 1,
    position: "relative",
    paddingInline: space.s3,
    paddingBlock: space.s3,
  },
  plot: {
    position: "relative",
    height: `${height}px`,
    borderRadius: radii.sm,
    outline: { default: "none", ":focus-visible": `2px solid ${colors.ring}` },
    transitionProperty: "opacity",
    transitionDuration: "150ms",
  },
  stale: { opacity: 0.5 },
  svg: { width: "100%", height: "100%", overflow: "visible" },
  grid: { stroke: colors.border, strokeWidth: 1, shapeRendering: "crispEdges" },
  tick: { fill: colors.mutedForeground, fontSize: "11px", fontVariantNumeric: "tabular-nums" },
  line: { fill: "none", strokeWidth: 2, strokeLinejoin: "round", strokeLinecap: "round" },
  area: { opacity: 0.1 },
  reference: { stroke: colors.mutedForeground, strokeWidth: 1.5, strokeDasharray: "4 4" },
  /** Its outline keeps it readable over a grid line. */
  referenceLabel: { stroke: colors.card, strokeWidth: 4, paintOrder: "stroke" },
  crosshair: { stroke: colors.mutedForeground, strokeWidth: 1, shapeRendering: "crispEdges" },
  marker: { strokeWidth: 2, stroke: colors.card },
  header: { display: "flex", alignItems: "baseline", gap: space.s3, minWidth: 0 },
  value: { fontSize: fontSizes.base, fontWeight: 600 },
  toggle: {
    cursor: "pointer",
    color: { default: colors.mutedForeground, ":hover": colors.foreground },
    borderRadius: radii.xs,
    outline: { default: "none", ":focus-visible": `2px solid ${colors.ring}` },
  },
  legend: {
    display: "flex",
    flexWrap: "wrap",
    columnGap: space.s4,
    rowGap: space.s1,
    paddingInlineStart: "52px",
    paddingBlockEnd: space.s2,
  },
  key: { display: "inline-flex", alignItems: "center", gap: space.s1_5 },
  swatch: { flexShrink: 0, width: "10px", height: "3px", borderRadius: "2px" },
  tooltip: (left: number) => ({ left: `${left}px` }),
  tooltipBox: {
    position: "absolute",
    top: 0,
    zIndex: 10,
    display: "flex",
    flexDirection: "column",
    gap: space.s1,
    minWidth: "9rem",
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
  before: { transform: "translateX(calc(-100% - 12px))" },
  after: { transform: "translateX(12px)" },
  tooltipRow: { display: "flex", alignItems: "center", gap: space.s1_5 },
  tooltipValue: { marginInlineStart: "auto", paddingInlineStart: space.s3, fontWeight: 600 },
  empty: {
    display: "flex",
    alignItems: "center",
    justifyContent: "center",
    height: `${height}px`,
    textAlign: "center",
  },
  scroll: { height: `${height}px`, overflowY: "auto" },
  table: { width: "100%", textAlign: "left" },
  cell: { paddingBlock: "2px", paddingInlineEnd: space.s3 },
});

export type Hue = "blue" | "orange" | "aqua";
const strokes = stylex.create({
  blue: { stroke: hues.blue },
  orange: { stroke: hues.orange },
  aqua: { stroke: hues.aqua },
});
const fills = stylex.create({
  blue: { fill: hues.blue, backgroundColor: hues.blue },
  orange: { fill: hues.orange, backgroundColor: hues.orange },
  aqua: { fill: hues.aqua, backgroundColor: hues.aqua },
});

export interface Line {
  label: string;
  hue: Hue;
  points: Point[];
}

interface ChartProps {
  title: string;
  /** Up to three lines on one axis. */
  lines: Line[];
  /** The metrics the lines come from, for their window; undefined while loading. */
  metrics: Metrics | undefined;
  format: (value: number) => string;
  /** 1024 for byte counts, whose ticks are powers of two. */
  base?: 10 | 1024;
  /** The least the axis reaches, such as 1 for a share of a limit. */
  reach?: number;
  /** A level to compare with, such as a limit. */
  reference?: { value: number; label: string } | undefined;
  /** The value now, beside the title. */
  now?: string | undefined;
  /** Whether other data is on its way, such as another range's. */
  stale?: boolean;
  /** Shown instead of a chart without points. */
  empty?: ReactNode;
}

const dayMs = 86_400_000;
const formatters = {
  time: new Intl.DateTimeFormat("en", { hour: "2-digit", minute: "2-digit", hourCycle: "h23" }),
  day: new Intl.DateTimeFormat("en", { month: "short", day: "numeric" }),
  full: new Intl.DateTimeFormat("en", {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
  }),
};

/** A panel with values over time, which also shows them as a table. */
export function Chart(props: ChartProps) {
  const { title, lines, metrics, now, stale = false, empty = "Nothing reported in this time." } = props;
  const [asTable, setAsTable] = useState(false);
  const drawn = lines.filter((line) => line.points.length > 0);
  return (
    <Panel
      title={title}
      style={styles.panel}
      action={
        <span {...stylex.props(styles.header)}>
          {now !== undefined && <span {...stylex.props(styles.value, text.number)}>{now}</span>}
          {drawn.length > 0 && (
            <button
              type="button"
              aria-pressed={asTable}
              aria-label={`Show ${title} as a table`}
              onClick={() => setAsTable((shown) => !shown)}
              {...stylex.props(styles.toggle, text.small)}
            >
              {asTable ? "Chart" : "Table"}
            </button>
          )}
        </span>
      }
    >
      <div {...stylex.props(styles.frame)}>
        {!metrics || drawn.length === 0 ? (
          <p {...stylex.props(styles.empty, text.body, text.muted)}>{metrics ? empty : "Loading…"}</p>
        ) : (
          <>
            {lines.length > 1 && (
              <div {...stylex.props(styles.legend, text.small, text.muted)}>
                {lines.map((line) => (
                  <span key={line.label} {...stylex.props(styles.key)}>
                    <span {...stylex.props(styles.swatch, fills[line.hue])} />
                    {line.label}
                  </span>
                ))}
              </div>
            )}
            {asTable ? (
              <PointTable {...props} lines={drawn} />
            ) : (
              <Plot {...props} lines={drawn} metrics={metrics} stale={stale} />
            )}
          </>
        )}
      </div>
    </Panel>
  );
}

/** The width of an element, as it changes. */
function useWidth() {
  const element = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(0);
  useEffect(() => {
    if (!element.current) return;
    const observer = new ResizeObserver(([entry]) => setWidth(entry?.contentRect.width ?? 0));
    observer.observe(element.current);
    return () => observer.disconnect();
  }, []);
  return { element, width };
}

function Plot({
  title,
  lines,
  metrics,
  format,
  base = 10,
  reach = 0,
  reference,
  stale,
}: ChartProps & { metrics: Metrics }) {
  const { element, width } = useWidth();
  const hintId = useId();
  const [hovered, setHovered] = useState<number>();
  const { start, end, step } = metrics;
  const times = useMemo(
    () => [...new Set(lines.flatMap((line) => line.points.map((point) => point.time)))].sort((a, b) => a - b),
    [lines],
  );
  const highest = Math.max(reach, reference?.value ?? 0, ...lines.flatMap((line) => line.points.map((p) => p.value)));
  const ticks = valueTicks(highest, base);
  const top = ticks.at(-1) ?? 1;
  const plotWidth = Math.max(0, width - inset.left - inset.right);
  const plotHeight = height - inset.top - inset.bottom;
  const x = (time: number) => inset.left + (Math.max(0, time - start) / (end - start)) * plotWidth;
  const y = (value: number) => inset.top + (1 - value / top) * plotHeight;
  const shown = hovered === undefined ? undefined : times[Math.min(hovered, times.length - 1)];

  const pick = (event: PointerEvent<HTMLDivElement>) => {
    const at =
      start +
      ((event.clientX - event.currentTarget.getBoundingClientRect().left - inset.left) / plotWidth) * (end - start);
    let nearest = 0;
    times.forEach((time, index) => {
      if (Math.abs(time - at) < Math.abs((times[nearest] ?? 0) - at)) nearest = index;
    });
    setHovered(nearest);
  };
  const move = (event: KeyboardEvent) => {
    const from = hovered ?? times.length - 1;
    const to = { ArrowLeft: from - 1, ArrowRight: from + 1, Home: 0, End: times.length - 1 }[event.key];
    if (to === undefined) return;
    event.preventDefault();
    setHovered(Math.min(times.length - 1, Math.max(0, to)));
  };

  return (
    <div
      ref={element}
      role="group"
      aria-label={`${title} over time`}
      aria-describedby={hintId}
      tabIndex={0}
      onPointerMove={pick}
      onPointerLeave={() => setHovered(undefined)}
      onFocus={(event) => event.currentTarget.matches(":focus-visible") && setHovered(times.length - 1)}
      onBlur={() => setHovered(undefined)}
      onKeyDown={move}
      {...stylex.props(styles.plot, stale && styles.stale)}
    >
      <span id={hintId} hidden>
        Use the arrow keys to read values.
      </span>
      {width > 0 && (
        <svg aria-hidden {...stylex.props(styles.svg)}>
          {ticks.map((tick) => (
            <g key={tick}>
              <line x1={inset.left} x2={width - inset.right} y1={y(tick)} y2={y(tick)} {...stylex.props(styles.grid)} />
              <text x={inset.left - 8} y={y(tick)} dy="0.32em" textAnchor="end" {...stylex.props(styles.tick)}>
                {format(tick)}
              </text>
            </g>
          ))}
          {timeTicks(start, end, Math.max(2, Math.floor(plotWidth / 70))).map((tick) => (
            <text
              key={tick}
              x={Math.min(x(tick), width - tickReach)}
              y={height - 5}
              textAnchor="middle"
              {...stylex.props(styles.tick)}
            >
              {(end - start > 2 * dayMs ? formatters.day : formatters.time).format(tick)}
            </text>
          ))}
          {reference && (
            <>
              <line
                x1={inset.left}
                x2={width - inset.right}
                y1={y(reference.value)}
                y2={y(reference.value)}
                {...stylex.props(styles.reference)}
              />
              <text
                x={width - inset.right}
                y={y(reference.value) - 6}
                textAnchor="end"
                {...stylex.props(styles.tick, styles.referenceLabel)}
              >
                {reference.label}
              </text>
            </>
          )}
          {lines.map((line) =>
            runs(line.points, step * 2.5).map((run) => {
              const path = run.map((point) => `${x(point.time).toFixed(1)},${y(point.value).toFixed(1)}`).join("L");
              const [first, last] = [run[0]!, run.at(-1)!];
              // A lone point has no length to draw, so give it one.
              const drawn = run.length === 1 ? `M${path}h0.01` : `M${path}`;
              return (
                <g key={`${line.label} ${first.time}`}>
                  {lines.length === 1 && (
                    <path
                      d={`M${x(first.time)},${y(0)}L${path}L${x(last.time)},${y(0)}Z`}
                      {...stylex.props(styles.area, fills[line.hue])}
                    />
                  )}
                  <path d={drawn} {...stylex.props(styles.line, strokes[line.hue])} />
                </g>
              );
            }),
          )}
          {shown !== undefined && (
            <>
              <line
                x1={x(shown)}
                x2={x(shown)}
                y1={inset.top}
                y2={height - inset.bottom}
                {...stylex.props(styles.crosshair)}
              />
              {lines.map((line) => {
                const point = line.points.find((candidate) => candidate.time === shown);
                return (
                  point && (
                    <circle
                      key={line.label}
                      cx={x(shown)}
                      cy={y(point.value)}
                      r={4.5}
                      {...stylex.props(styles.marker, fills[line.hue])}
                    />
                  )
                );
              })}
            </>
          )}
        </svg>
      )}
      {shown !== undefined && (
        <div
          role="status"
          {...stylex.props(
            styles.tooltipBox,
            styles.tooltip(x(shown)),
            x(shown) > width / 2 ? styles.before : styles.after,
            text.small,
          )}
        >
          <span {...stylex.props(text.muted)}>{formatters.full.format(shown)}</span>
          {lines.map((line) => {
            const point = line.points.find((candidate) => candidate.time === shown);
            return (
              <span key={line.label} {...stylex.props(styles.tooltipRow)}>
                <span {...stylex.props(styles.swatch, fills[line.hue])} />
                {line.label}
                <span {...stylex.props(styles.tooltipValue, text.number)}>{point ? format(point.value) : "–"}</span>
              </span>
            );
          })}
        </div>
      )}
    </div>
  );
}

function PointTable({ title, lines, format }: ChartProps) {
  const times = [...new Set(lines.flatMap((line) => line.points.map((point) => point.time)))].sort((a, b) => b - a);
  const values = lines.map((line) => new Map(line.points.map((point) => [point.time, point.value])));
  return (
    // Scrolls, so the keyboard has to reach it.
    <div tabIndex={0} role="region" aria-label={`${title} table`} {...stylex.props(styles.scroll)}>
      <table {...stylex.props(styles.table, text.small, text.number)}>
        <thead {...stylex.props(text.muted)}>
          <tr>
            <th scope="col" {...stylex.props(styles.cell)}>
              Time
            </th>
            {lines.map((line) => (
              <th key={line.label} scope="col" {...stylex.props(styles.cell)}>
                {line.label}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {times.map((time) => (
            <tr key={time}>
              <td {...stylex.props(styles.cell, text.muted)}>{formatters.full.format(time)}</td>
              {values.map((byTime, index) => {
                const value = byTime.get(time);
                return (
                  <td key={lines[index]?.label} {...stylex.props(styles.cell)}>
                    {value === undefined ? "–" : format(value)}
                  </td>
                );
              })}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

const grid = stylex.create({
  charts: {
    display: "grid",
    gridTemplateColumns: { default: "minmax(0, 1fr)", "@media (min-width: 64rem)": "repeat(2, minmax(0, 1fr))" },
    gap: space.s4,
  },
  three: {
    gridTemplateColumns: { default: "minmax(0, 1fr)", "@media (min-width: 72rem)": "repeat(3, minmax(0, 1fr))" },
  },
});

/** Charts side by side where they fit, two or three to a row. */
export function Charts({ columns = 2, children }: { columns?: 2 | 3; children: ReactNode }) {
  return <div {...stylex.props(grid.charts, columns === 3 && grid.three)}>{children}</div>;
}

const spark = stylex.create({
  svg: { width: "7.5rem", height: "1.75rem", overflow: "visible" },
  line: {
    fill: "none",
    strokeWidth: 1.5,
    stroke: hues.blue,
    strokeLinejoin: "round",
    vectorEffect: "non-scaling-stroke",
  },
});

/** A small line of a metric's course, for a table row; the numbers beside it say what matters. */
export function Sparkline({
  points,
  metrics,
  label,
}: {
  points: Point[];
  metrics: Metrics | undefined;
  label: string;
}) {
  if (!metrics || points.length < 2) return null;
  const top = Math.max(1, ...points.map((point) => point.value));
  const place = (point: Point) =>
    `${(((point.time - metrics.start) / (metrics.end - metrics.start)) * 120).toFixed(1)},${(26 - (point.value / top) * 24).toFixed(1)}`;
  return (
    <svg role="img" aria-label={label} viewBox="0 0 120 28" preserveAspectRatio="none" {...stylex.props(spark.svg)}>
      <title>{label}</title>
      {runs(points, metrics.step * 2.5).map((run) => (
        <path key={run[0]?.time} d={`M${run.map(place).join("L")}`} {...stylex.props(spark.line)} />
      ))}
    </svg>
  );
}
