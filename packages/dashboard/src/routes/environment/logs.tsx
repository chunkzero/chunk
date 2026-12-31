import * as stylex from "@stylexjs/stylex";
import { useNavigate, useParams, useSearch } from "@tanstack/react-router";
import { type ReactNode, useDeferredValue, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";

import { LogFilters } from "../../components/log-filters.tsx";
import { LogHistogram } from "../../components/log-histogram.tsx";
import { LogList, type LogListHandle } from "../../components/log-list.tsx";
import { ErrorText } from "../../components/page.tsx";
import { Panel } from "../../components/panel.tsx";
import { text } from "../../components/styles.ts";
import { Button } from "../../components/ui/button.tsx";
import { type LogEntry, LogSeverity, LogSource } from "../../gen/chunk/management/v1/common_pb.ts";
import { sourceId, spanOf } from "../../lib/log-lines.ts";
import { type LogSearch, severityChoices } from "../../lib/log-search.ts";
import { useLogStream } from "../../lib/logs.ts";
import { colors, space } from "../../tokens.stylex.ts";

const styles = stylex.create({
  page: { display: "flex", flexDirection: "column", gap: space.s3, minHeight: "26rem" },
  height: (top: number, bottom: number) => ({ height: `calc(100dvh - ${top + bottom}px)` }),
  panel: { display: "flex", flexDirection: "column", flex: 1, minHeight: 0 },
  error: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: space.s3,
    paddingInline: space.s4,
    paddingBlock: space.s2,
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
  },
  note: {
    display: "flex",
    flexDirection: "column",
    flex: 1,
    alignItems: "center",
    justifyContent: "center",
    gap: space.s3,
    padding: space.s8,
    textAlign: "center",
  },
});

const fixedSources = [
  { value: "all", label: "All sources" },
  { value: "core", label: "core" },
  { value: "gateway", label: "gateway" },
];

/** What an environment's processes logged: when, how severe, and each line. */
export function Logs() {
  const { environment } = useParams({ from: "/p/$project/$environment" });
  const search = useSearch({ from: "/p/$project/$environment/logs" });
  const navigate = useNavigate({ from: "/p/$project/$environment/logs" });
  const setSearch = (change: { [Name in keyof LogSearch]: LogSearch[Name] | undefined }) =>
    void navigate({ search: (current: LogSearch) => ({ ...current, ...change }) as LogSearch, replace: true });

  const severity = severityChoices.find((choice) => choice.value === search.severity) ?? severityChoices[0];
  const source = search.source ?? "all";
  const follow = search.follow ?? true;
  const [query, setQuery] = useQueryText(search.q ?? "", (q) => setSearch({ q: q || undefined }));

  const stream = useLogStream(environment, severity.min, follow);
  const entries = useDeferredValue(stream.entries);
  // Lines that arrived are drawn a moment later.
  const loading = stream.loading || entries !== stream.entries;
  const needle = useDeferredValue(query.trim().toLowerCase());
  const matches = useMemo(
    () => (entry: LogEntry) =>
      (source === "all" || sourceId(entry) === source) && (!needle || entry.message.toLowerCase().includes(needle)),
    [source, needle],
  );
  const shown = useMemo(() => entries.filter(matches), [entries, matches]);
  const span = useMemo(() => spanOf(entries), [entries]);
  const sources = useMemo(() => sourceChoices(entries, source), [entries, source]);

  const list = useRef<LogListHandle>(null);
  const page = useRef<HTMLDivElement>(null);
  const [top, bottom] = useRoomAround(page);

  const clear = () => {
    setQuery("");
    setSearch({ q: undefined, source: undefined });
  };
  return (
    <div ref={page} {...stylex.props(styles.page, styles.height(top, bottom))}>
      <LogFilters
        search={query}
        onSearch={setQuery}
        severity={severity.value}
        onSeverity={(value) => setSearch({ severity: value === "all" ? undefined : value })}
        source={source}
        sources={sources}
        onSource={(value) => setSearch({ source: value === "all" ? undefined : value })}
        follow={follow}
        onFollow={(on) => {
          setSearch({ follow: on ? undefined : false });
          if (on) list.current?.goToLatest();
        }}
        shown={shown.length}
        loaded={entries.length}
      />
      <Panel style={styles.panel}>
        {stream.error !== undefined && (
          <div {...stylex.props(styles.error)}>
            <ErrorText error={stream.error} />
            <Button size="xs" variant="outline" onClick={stream.retry}>
              Retry
            </Button>
          </div>
        )}
        {span && <LogHistogram entries={shown} span={span} onPick={(time) => list.current?.goTo(time)} />}
        {shown.length > 0 ? (
          <LogList
            key={`${environment} ${severity.value}`}
            ref={list}
            entries={shown}
            newest={entries.at(-1)}
            countSince={(entry) => entries.slice(entries.lastIndexOf(entry) + 1).filter(matches).length}
          />
        ) : entries.length > 0 ? (
          <Note action={<Button size="sm" variant="outline" onClick={clear} children="Clear search and source" />}>
            None of the {entries.length.toLocaleString("en")} loaded lines match.
          </Note>
        ) : loading ? (
          <Note>Loading logs…</Note>
        ) : stream.error !== undefined ? (
          <Note>The logs could not be loaded.</Note>
        ) : severity.min === LogSeverity.UNSPECIFIED ? (
          <Note>Nothing logged yet.{follow && " New lines appear here."}</Note>
        ) : (
          <Note
            action={
              <Button size="sm" variant="outline" onClick={() => setSearch({ severity: undefined })}>
                Show all severities
              </Button>
            }
          >
            {severity.min === LogSeverity.ERROR
              ? "No errors logged."
              : severity.min === LogSeverity.WARN
                ? "No warnings or errors logged."
                : "Nothing logged at this severity."}
          </Note>
        )}
      </Panel>
    </div>
  );
}

function Note({ children, action }: { children: ReactNode; action?: ReactNode }) {
  return (
    <div {...stylex.props(styles.note, text.body, text.muted)}>
      <p>{children}</p>
      {action}
    </div>
  );
}

/** Core, the gateway, the apps that logged, and the chosen one even if it didn't. */
function sourceChoices(entries: LogEntry[], chosen: string) {
  const apps = new Set(entries.filter((entry) => entry.source === LogSource.JVM).map(sourceId));
  if (chosen.startsWith("app:")) apps.add(chosen);
  return [...fixedSources, ...[...apps].sort().map((value) => ({ value, label: value.slice("app:".length) || "jvm" }))];
}

/** Text typed here at once, and into the address after a pause. */
function useQueryText(saved: string, save: (query: string) => void) {
  const [query, setQuery] = useState(saved);
  const latest = useRef(saved);
  const saveLatest = useRef(save);
  useEffect(() => {
    saveLatest.current = save;
  });
  useEffect(() => {
    if (query === latest.current) return;
    const timer = setTimeout(() => {
      latest.current = query;
      saveLatest.current(query);
    }, 300);
    return () => clearTimeout(timer);
  }, [query]);
  // The address also changes from outside, such as by the Logs tab, which has no filters.
  useEffect(() => {
    if (saved === latest.current) return;
    latest.current = saved;
    setQuery(saved);
  }, [saved]);
  return [query, setQuery] as const;
}

/** The pixels of the page above an element, and its parent's padding below it. */
function useRoomAround(element: React.RefObject<HTMLElement | null>) {
  const [room, setRoom] = useState<[number, number]>([0, 0]);
  useLayoutEffect(() => {
    const parent = element.current?.parentElement;
    if (!parent) return;
    const measure = () => {
      if (!element.current) return;
      const top = Math.ceil(element.current.getBoundingClientRect().top + window.scrollY);
      const bottom = Math.ceil(Number.parseFloat(getComputedStyle(parent).paddingBottom));
      setRoom((current) => (current[0] === top && current[1] === bottom ? current : [top, bottom]));
    };
    measure();
    // The header above changes height as it loads and wraps, and the parent with it.
    const observer = new ResizeObserver(measure);
    observer.observe(parent);
    return () => observer.disconnect();
  }, [element]);
  return room;
}
