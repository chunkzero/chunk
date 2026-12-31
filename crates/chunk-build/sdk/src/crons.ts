import { actionContext } from "./functions.ts";
import type { ActionContext, RawActionContext } from "./functions.ts";
import { freeze } from "./validators.ts";

/** The environment runs a cron's handler as an action, whose `caller` is `{ kind: "cron" }`. */
export type CronHandler = (ctx: ActionContext) => void;
export type CronInterval =
  | { readonly minutes: number; readonly hours?: never }
  | { readonly hours: number; readonly minutes?: never };
type Schedule = { readonly minutes: number } | { readonly expression: string };

const definition = Symbol.for("@chunk/cron");
const crons = Symbol.for("@chunk/crons");
export interface CronDefinition {
  readonly [definition]: true;
  readonly schedule: Schedule;
  readonly handler: CronHandler;
}
export interface CronsDefinition {
  readonly [crons]: true;
  readonly entries: Readonly<Record<string, CronDefinition>>;
}

function define(schedule: Schedule, handler: CronHandler): CronDefinition {
  if (typeof handler !== "function") throw new Error("A cron needs a handler");
  return freeze({ [definition]: true as const, schedule, handler });
}

function whole(value: number, minimum: number, maximum: number, name: string): number {
  if (!Number.isInteger(value) || value < minimum || value > maximum) {
    throw new Error(`Cron ${name} must be a whole number from ${minimum} to ${maximum}`);
  }
  return value;
}

/** Declares when a job runs, in UTC. `cron` itself takes a five-field cron expression. */
export const cron = Object.freeze(
  Object.assign((expression: string, handler: CronHandler): CronDefinition => define({ expression }, handler), {
    /** Runs at every multiple of the interval, so `{ minutes: 5 }` runs at :00, :05 and so on. */
    every(interval: CronInterval, handler: CronHandler): CronDefinition {
      const minutes =
        interval.hours === undefined
          ? whole(interval.minutes, 1, 527040, "minutes")
          : whole(interval.hours, 1, 8784, "hours") * 60;
      return define({ minutes }, handler);
    },
    daily(time: { readonly hour: number; readonly minute?: number }, handler: CronHandler): CronDefinition {
      const hour = whole(time.hour, 0, 23, "hour");
      return define({ expression: `${whole(time.minute ?? 0, 0, 59, "minute")} ${hour} * * *` }, handler);
    },
  }),
);

/** The environment's crons, by name: the default export of `server/crons.ts`. */
export function defineCrons(entries: Readonly<Record<string, CronDefinition>>): CronsDefinition {
  for (const [name, entry] of Object.entries(entries)) {
    if (entry === null || typeof entry !== "object" || entry[definition] !== true) {
      throw new Error(`Cron ${name} must be created with cron()`);
    }
  }
  return freeze({ [crons]: true as const, entries: { ...entries } });
}

export function isCrons(value: unknown): value is CronsDefinition {
  return value !== null && typeof value === "object" && crons in value && value[crons] === true;
}

/** Compiler adapter: the exports that run each cron. */
export function cronHandlers(value: CronsDefinition): Record<string, (ctx: RawActionContext) => null> {
  return Object.fromEntries(
    Object.entries(value.entries).map(([name, entry]) => [
      `cron_${name}`,
      (ctx: RawActionContext) => {
        entry.handler(actionContext(ctx));
        return null;
      },
    ]),
  );
}

/** Compiler adapter: the actions the contract lists for the crons, by path. */
export function cronFunctions(value: CronsDefinition): [string, object][] {
  return Object.keys(value.entries).map((name) => [
    `crons/${name}`,
    {
      kind: "action",
      visibility: "internal",
      export: `cron_${name}`,
      arguments: { type: "object", fields: {} },
      result: { type: "null" },
    },
  ]);
}

/** Compiler adapter: the contract's schedules, by cron name. */
export function cronSchedules(value: CronsDefinition): Record<string, Schedule> {
  return Object.fromEntries(Object.entries(value.entries).map(([name, entry]) => [name, entry.schedule]));
}
