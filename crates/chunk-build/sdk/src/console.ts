// The `console` backend code sees: the build points every global `console` reference here, so each line keeps its
// level in the backend's log.
import { host } from "./bridge.ts";

type Level = "debug" | "info" | "log" | "warn" | "error";

function format(value: unknown): string {
  if (typeof value === "string") return value;
  if (value instanceof Error) return String(value.stack ?? value);
  try {
    return JSON.stringify(value) ?? String(value);
  } catch {
    return String(value);
  }
}

function logger(level: Level) {
  return (...values: unknown[]): void => {
    host("log", JSON.stringify({ level, message: values.map(format).join(" ") }));
  };
}

export const console = Object.freeze({
  debug: logger("debug"),
  info: logger("info"),
  log: logger("log"),
  warn: logger("warn"),
  error: logger("error"),
});
