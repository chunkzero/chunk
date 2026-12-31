import * as stylex from "@stylexjs/stylex";
import {
  type KeyboardEvent,
  memo,
  type Ref,
  useCallback,
  useEffect,
  useId,
  useImperativeHandle,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";

import type { LogEntry } from "../gen/chunk/management/v1/common_pb.ts";
import { formatCount } from "../lib/format.ts";
import { groupLines, type LineGroup, lineId, sourceName, timeOf } from "../lib/log-lines.ts";
import { colors, fonts, fontSizes, radii, space } from "../tokens.stylex.ts";
import { LogRow } from "./log-row.tsx";
import { text } from "./styles.ts";
import { Button } from "./ui/button.tsx";

const styles = stylex.create({
  frame: { position: "relative", flex: 1, minHeight: 0 },
  list: {
    height: "100%",
    overflowY: "auto",
    overscrollBehavior: "contain",
    // Clears the day that sticks to the top.
    scrollPaddingTop: "1.75rem",
    borderEndStartRadius: radii.lg,
    borderEndEndRadius: radii.lg,
    fontFamily: fonts.mono,
    fontSize: fontSizes.xs,
    outline: { default: "none", ":focus-visible": `2px solid ${colors.ring}` },
    outlineOffset: "-2px",
  },
  chunk: (rows: number) => ({
    containIntrinsicBlockSize: {
      default: `auto calc(${rows} * 1.75rem)`,
      "@media (min-width: 48rem)": `auto calc(${rows} * 1.375rem)`,
    },
  }),
  skippable: { contentVisibility: "auto" },
  sourceWidth: (characters: number) => ({ "--log-source": characters }),
  day: {
    position: "sticky",
    top: 0,
    zIndex: 1,
    paddingInline: space.s4,
    paddingBlock: space.s1,
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
    backgroundColor: colors.subtle,
    fontFamily: fonts.sans,
    fontWeight: 500,
  },
  latest: {
    position: "absolute",
    bottom: space.s4,
    right: space.s4,
    zIndex: 2,
    boxShadow: "0 4px 16px rgb(0 0 0 / 0.2)",
  },
});

const dayName = new Intl.DateTimeFormat("en", { weekday: "long", month: "long", day: "numeric", year: "numeric" });
/** Rows the browser lays out, or skips while out of view, together. */
const chunkSize = 100;
/** How close to the end counts as being there. */
const nearEnd = 12;

export interface LogListHandle {
  /** Shows the first line at or after `time`. */
  goTo: (time: number) => void;
  goToLatest: () => void;
}

/** Lines that stay scrolled to the newest until the reader scrolls up. */
export function LogList({
  ref,
  entries,
  newest,
  countSince,
}: {
  ref: Ref<LogListHandle>;
  /** The lines to show, oldest first. */
  entries: LogEntry[];
  /** The newest line loaded, shown or not. */
  newest: LogEntry | undefined;
  /** How many lines to show came after one. */
  countSince: (entry: LogEntry) => number;
}) {
  const list = useRef<HTMLDivElement>(null);
  const hintId = useId();
  const [open, setOpen] = useState<ReadonlySet<string>>(new Set());
  // The newest line when the reader left the end of the list; undefined while there.
  const [leftAt, setLeftAt] = useState<LogEntry>();
  const atEnd = useRef(true);
  const days = useMemo(() => groupLines(entries), [entries]);
  const sourceWidth = useMemo(
    () => Math.min(16, Math.max(4, ...entries.map((entry) => sourceName(entry).length))),
    [entries],
  );

  const goToLatest = useCallback(() => {
    if (list.current) list.current.scrollTop = list.current.scrollHeight;
  }, []);
  const measure = () => {
    const element = list.current;
    if (!element) return;
    atEnd.current = element.scrollHeight - element.scrollTop - element.clientHeight < nearEnd;
    setLeftAt((current) => (atEnd.current ? undefined : (current ?? newest)));
  };
  useLayoutEffect(() => {
    if (atEnd.current) goToLatest();
    else measure();
  }, [days]);
  // Opening a line at the end moves it away from the end, and new lines shouldn't then pull the reader off it.
  useLayoutEffect(measure, [open]);
  useEffect(() => {
    if (!list.current) return;
    const observer = new ResizeObserver(() => atEnd.current && goToLatest());
    observer.observe(list.current);
    return () => observer.disconnect();
  }, [goToLatest]);

  const rows = () => [...(list.current?.querySelectorAll<HTMLElement>("[data-line]") ?? [])];
  useImperativeHandle(ref, () => ({
    goTo: (time) => {
      const index = days.flatMap((day) => day.groups).findIndex((group) => timeOf(group.last) >= time);
      const row = rows().at(index);
      row?.scrollIntoView({ block: "start" });
      row?.querySelector("button")?.focus({ preventScroll: true });
    },
    goToLatest,
  }));

  const toggle = useCallback((id: string) => {
    setOpen((current) => {
      const next = new Set(current);
      if (!next.delete(id)) next.add(id);
      return next;
    });
  }, []);

  const lastInView = () => {
    const { left, bottom } = list.current!.getBoundingClientRect();
    return document.elementFromPoint(left + 24, bottom - 16)?.closest<HTMLElement>("[data-line]");
  };
  // From the list itself, the arrows start at the last line in view.
  const onKeyDown = (event: KeyboardEvent) => {
    if (!["ArrowUp", "ArrowDown", "Home", "End"].includes(event.key)) return;
    const all = rows();
    const focused = all.findIndex((row) => row.contains(document.activeElement));
    const last = all.length - 1;
    const row =
      event.key === "Home"
        ? all[0]
        : event.key === "End"
          ? all[last]
          : focused < 0
            ? (lastInView() ?? all[last])
            : all[Math.min(last, Math.max(0, focused + (event.key === "ArrowUp" ? -1 : 1)))];
    if (!row) return;
    event.preventDefault();
    row.querySelector("button")?.focus({ preventScroll: true });
    row.firstElementChild?.scrollIntoView({ block: "nearest" });
  };

  const added = leftAt ? countSince(leftAt) : 0;
  return (
    <div {...stylex.props(styles.frame)}>
      <span id={hintId} hidden>
        Use the arrow keys to move between lines, and Enter to open one.
      </span>
      <div
        ref={list}
        role="region"
        tabIndex={0}
        aria-label="Log lines, oldest first"
        aria-describedby={hintId}
        onScroll={measure}
        onKeyDown={onKeyDown}
        {...stylex.props(styles.list, styles.sourceWidth(sourceWidth))}
      >
        {days.map((day, dayIndex) => (
          <section key={day.start}>
            <h2 {...stylex.props(styles.day, text.muted)}>{dayName.format(day.start)}</h2>
            {chunksOf(day.groups).map((groups, index, chunks) => (
              <Chunk
                key={index}
                groups={groups}
                growing={dayIndex === days.length - 1 && index === chunks.length - 1}
                open={open}
                onToggle={toggle}
              />
            ))}
          </section>
        ))}
      </div>
      {leftAt && (
        <Button size="sm" onClick={goToLatest} style={styles.latest}>
          Jump to latest{added > 0 && ` (${formatCount(added)} new)`}
        </Button>
      )}
    </div>
  );
}

function chunksOf(groups: LineGroup[]) {
  return Array.from({ length: Math.ceil(groups.length / chunkSize) }, (_, index) =>
    groups.slice(index * chunkSize, (index + 1) * chunkSize),
  );
}

interface ChunkProps {
  groups: LineGroup[];
  /** Whether new lines join it, which out of view would leave the browser with its old height. */
  growing: boolean;
  open: ReadonlySet<string>;
  onToggle: (id: string) => void;
}

/** Whether a chunk's lines are the same, though grouping them again made new objects. */
const sameChunk = (a: ChunkProps, b: ChunkProps) =>
  a.open === b.open &&
  a.growing === b.growing &&
  a.groups.length === b.groups.length &&
  a.groups.every((group, index) => {
    const other = b.groups[index]!;
    return group.first === other.first && group.last === other.last;
  });

const Chunk = memo(function Chunk({ groups, growing, open, onToggle }: ChunkProps) {
  return (
    <ol {...stylex.props(styles.chunk(groups.length), !growing && styles.skippable)}>
      {groups.map(({ first, last, count }) => {
        const id = lineId(first);
        return (
          <LogRow key={id} id={id} first={first} last={last} count={count} open={open.has(id)} onToggle={onToggle} />
        );
      })}
    </ol>
  );
}, sameChunk);
