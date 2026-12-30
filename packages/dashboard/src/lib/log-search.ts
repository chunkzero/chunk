import { LogSeverity } from "../gen/chunk/management/v1/common_pb.ts";

/** The severities a reader can start from, by their ID in the address. */
export const severityChoices = [
  { value: "all", label: "All severities", min: LogSeverity.UNSPECIFIED },
  { value: "info", label: "Info and up", min: LogSeverity.INFO },
  { value: "warnings", label: "Warnings and up", min: LogSeverity.WARN },
  { value: "errors", label: "Errors", min: LogSeverity.ERROR },
] as const;

/** The logs page's filters in the address; each is absent at its default. */
export interface LogSearch {
  q?: string;
  severity?: string;
  source?: string;
  follow?: false;
}

/** Reads the filters, whose bare numbers the router has parsed. */
export function logSearch(search: Record<string, unknown>): LogSearch {
  const { q, severity, source, follow } = search;
  return {
    ...((typeof q === "string" || typeof q === "number") && q !== "" && { q: String(q) }),
    ...(typeof severity === "string" && severity !== "all" && { severity }),
    ...(typeof source === "string" && source !== "all" && { source }),
    ...(follow === false && { follow }),
  };
}
