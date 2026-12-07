// Runs one call of a compiled backend: builds the raw context its kind of function gets from the host's ops, and
// reports its JSON result or error. The generated entry hands `serve` the module's exported functions.
import { host, input, respond } from "./bridge.ts";
import type { RawActionContext, RawMutationContext } from "./functions.ts";
import type { JsonValue } from "./validators.ts";

type Exported = (ctx: never, args: never) => unknown;

// Shallow, so freezing a context never runs its getters.
function freeze<T>(value: T): T {
  return Object.freeze(value);
}

function call(op: string, request: unknown = null): unknown {
  return JSON.parse(host(op, JSON.stringify(request)));
}

/** A query or mutation's context. Reading `caller` makes the result depend on who called. */
function transaction(): RawMutationContext {
  let caller: JsonValue = null;
  let callerRead = false;
  let env: RawMutationContext["env"] | undefined;
  const fields = {
    scheduler: freeze({
      runAt: (at: number, path: string, args: unknown) =>
        call("schedule", { kind: "run_at", at, function: path, arguments: args }) as string,
      cancel: (id: string) => {
        call("schedule", { kind: "cancel", id });
      },
      retry: (id: string, at: number, acknowledgePossibleEffects: boolean) => {
        call("schedule", { kind: "retry", id, at, acknowledge_possible_effects: acknowledgePossibleEffects });
      },
    }),
    db: freeze({
      get: (table: string, id: string) => call("read", { kind: "get", table, id }) as JsonValue,
      scan: (table: string, start: string | null = null, end: string | null = null) =>
        call("read", { kind: "scan", table, start, end }) as [string, JsonValue][],
      scanIndex: (query: unknown) => call("read", { kind: "index", query }) as [string, JsonValue][],
      put: (table: string, id: string, value: JsonValue) => {
        call("write", { kind: "put", key: { table, id }, value });
      },
      delete: (table: string, id: string) => {
        call("write", { kind: "delete", key: { table, id } });
      },
    }),
  };
  return freeze(
    Object.defineProperties(fields, {
      caller: {
        enumerable: true,
        get: () => {
          if (!callerRead) {
            callerRead = true;
            caller = call("caller") as JsonValue;
          }
          return caller;
        },
      },
      env: { enumerable: true, get: () => (env ??= freeze(call("env") as RawMutationContext["env"])) },
    }),
  ) as RawMutationContext;
}

/** An action's context. A secret's value enters the guest only when the action reads it. */
function action(invocationId: string): RawActionContext {
  let env: RawActionContext["env"] | undefined;
  const environment = () => {
    if (env) return env;
    const values = call("env") as Record<string, unknown>;
    for (const name of call("secrets") as string[]) {
      let value: string | undefined;
      Object.defineProperties(values, {
        [name]: { enumerable: true, get: () => (value ??= (call("secret", { name }) as string | null) ?? undefined) },
      });
    }
    return (env = freeze(values) as RawActionContext["env"]);
  };
  const fields = {
    caller: call("caller") as JsonValue,
    invocationId,
    fetch: (request: unknown) => call("fetch", request) as ReturnType<RawActionContext["fetch"]>,
    platform: (request: unknown) => call("platform", request),
    runQuery: (path: string, args: unknown) => call("query", { function: path, arguments: args }),
    runMutation: (path: string, args: unknown) => call("mutation", { function: path, arguments: args }),
    sleep: (milliseconds: number) => {
      if (!Number.isSafeInteger(milliseconds) || milliseconds < 0) throw new Error("Invalid sleep duration");
      call("sleep", { milliseconds });
    },
  };
  return freeze(Object.defineProperties(fields, { env: { enumerable: true, get: environment } })) as RawActionContext;
}

function serialize(value: unknown): string {
  return JSON.stringify(value === undefined ? null : value, (_, item: unknown) => {
    if (
      item === undefined ||
      typeof item === "function" ||
      typeof item === "symbol" ||
      (typeof item === "number" && !Number.isFinite(item))
    )
      throw new Error("Result must be JSON");
    return item;
  });
}

// Error bodies stay well under the call's message limit; the host truncates them further for reports.
const FAILURE_LENGTH = 128 * 1024;

function failure(error: unknown): string {
  const text =
    error instanceof Error && typeof error.stack === "string" && error.stack !== "" ? error.stack : String(error);
  return text.length > FAILURE_LENGTH ? text.slice(0, FAILURE_LENGTH) : text;
}

/** Runs the function the call names with its arguments, returning chunk-wasm's status. */
export function serve(functions: Readonly<Record<string, Exported>>): number {
  const name = input();
  const args = input();
  try {
    if (!Object.hasOwn(functions, name)) throw new Error(`Unknown export: ${name}`);
    const invocationId = call("invocation");
    const ctx = typeof invocationId === "string" ? action(invocationId) : transaction();
    respond(serialize((functions[name] as (ctx: unknown, args: unknown) => unknown)(ctx, JSON.parse(args))));
    return 0;
  } catch (error) {
    respond(failure(error));
    return 1;
  }
}

/** Reports the deployment's contract, which the build reads once. */
export function describe(contract: () => unknown): number {
  try {
    respond(serialize(contract()));
    return 0;
  } catch (error) {
    respond(failure(error));
    return 1;
  }
}
