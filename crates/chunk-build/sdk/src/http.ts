import { actionContext, extendContext } from "./functions.ts";
import type { ActionContext, RawActionContext } from "./functions.ts";
import { argumentSchema, freeze, validator } from "./validators.ts";
import type { InferObject, JsonValue, ObjectValidator, Schema, Shape, Validator } from "./validators.ts";

type Method = "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS";
type Fields = Extract<Schema, { type: "object" }>["fields"];

export interface HttpRequest {
  readonly method: string;
  /** The path as sent, percent escapes included. */
  readonly path: string;
  /** The decoded path segments the route names with `:`. */
  readonly params: Readonly<Record<string, string>>;
  /** The decoded query parameters; of repeated ones, the last. */
  readonly query: Readonly<Record<string, string>>;
  /** Names are lowercase, and repeated headers are joined with commas. */
  readonly headers: Readonly<Record<string, string>>;
  /** The body exactly as sent, which is what a signature covers. */
  readonly body: string;
  /** Parses the body, answering 400 when it isn't JSON. */
  json(): unknown;
}

const response = Symbol.for("@chunk/http-response");
export interface HttpResponse {
  readonly [response]: true;
  readonly status: number;
  readonly headers: Readonly<Record<string, string>>;
  readonly body: string;
}

/** An action's context, whose `caller` is `{ kind: "http" }`: anyone may send a request, so check it before acting. */
export interface HttpContext extends ActionContext {
  readonly request: HttpRequest;
  /** An answer whose `body` is sent as text when it's a string and otherwise as JSON. */
  respond(status: number, body?: JsonValue, headers?: Readonly<Record<string, string>>): HttpResponse;
}

const definition = Symbol.for("@chunk/http-route");
const routes = Symbol.for("@chunk/http");
export interface HttpRoute {
  readonly [definition]: true;
  readonly contract: { readonly method: Method; readonly path: string };
  readonly handler: (ctx: HttpContext) => HttpResponse;
}
export interface HttpDefinition {
  readonly [routes]: true;
  readonly entries: Readonly<Record<string, HttpRoute>>;
}

interface RawOptions {
  readonly args?: never;
  readonly returns?: never;
  readonly handler: (ctx: HttpContext) => HttpResponse;
}
interface TypedOptions<S extends Shape, R> {
  readonly args: S | ObjectValidator<S>;
  readonly returns: Validator<R>;
  readonly handler: (ctx: HttpContext, args: InferObject<S>) => NoInfer<R> | HttpResponse;
}
interface RouteBuilder {
  /**
   * With `args` and `returns`, the values come from the path and then the query of a GET or DELETE, or the JSON body of
   * other methods, and the result is sent as JSON.
   */
  <const S extends Shape, R>(path: string, options: TypedOptions<S, R>): HttpRoute;
  /** Without them, the handler reads `ctx.request` and answers with `ctx.respond`. */
  (path: string, options: RawOptions): HttpRoute;
}

/** A request the route refuses with status 400 rather than fails on. */
class BadRequest extends Error {}

const reserved: ReadonlySet<string> = new Set([
  "connection",
  "content-length",
  "date",
  "keep-alive",
  "te",
  "trailer",
  "transfer-encoding",
  "upgrade",
]);

function respond(status: number, body?: unknown, headers: Readonly<Record<string, string>> = {}): HttpResponse {
  if (body === undefined) return answer(status, "", {}, headers);
  return typeof body === "string"
    ? answer(status, body, { "content-type": "text/plain; charset=utf-8" }, headers)
    : json(status, body, headers);
}

function json(status: number, body: unknown, headers: Readonly<Record<string, string>> = {}): HttpResponse {
  return answer(status, JSON.stringify(body), { "content-type": "application/json" }, headers);
}

function answer(
  status: number,
  body: string,
  sent: Record<string, string>,
  headers: Readonly<Record<string, string>>,
): HttpResponse {
  if (!Number.isInteger(status) || status < 200 || status > 599) throw new Error("Invalid HTTP status");
  for (const [name, value] of Object.entries(headers)) {
    const key = name.toLowerCase();
    if (!/^[a-z0-9!#$%&'*+.^_`|~-]+$/.test(key) || reserved.has(key) || !/^[\t\x20-\x7e]*$/.test(value)) {
      throw new Error(`Invalid response header: ${name}`);
    }
    sent[key] = value;
  }
  return freeze({ [response]: true as const, status, headers: sent, body });
}

function isResponse(value: unknown): value is HttpResponse {
  return value !== null && typeof value === "object" && response in value && value[response] === true;
}

/** Whether a path or query string can spell every value of `schema`. */
function textual(schema: Schema): boolean {
  return !["null", "nullable", "array", "object", "union"].includes(schema.type);
}

function fromText(schema: Schema, text: string): unknown {
  switch (schema.type) {
    case "number":
    case "integer":
      return /^-?\d+(\.\d+)?$/.test(text) ? Number(text) : text;
    case "boolean":
      return text === "true" ? true : text === "false" ? false : text;
    case "literal":
      return text === String(schema.value) ? schema.value : text;
    default:
      return text;
  }
}

function argumentsOf(fields: Fields, method: Method, request: HttpRequest): Record<string, unknown> {
  const values: Record<string, unknown> = {};
  if (method === "GET" || method === "DELETE") {
    for (const [name, field] of Object.entries(fields)) {
      if (Object.hasOwn(request.query, name)) values[name] = fromText(field.schema, request.query[name]);
    }
  } else if (request.body !== "") {
    const body = request.json();
    if (body === null || typeof body !== "object" || Array.isArray(body)) {
      throw new BadRequest("The request body must be a JSON object");
    }
    Object.assign(values, body);
  }
  for (const [name, text] of Object.entries(request.params)) values[name] = fromText(fields[name].schema, text);
  for (const name of Object.keys(values)) {
    if (!Object.hasOwn(fields, name)) throw new BadRequest(`Unknown field: ${name.slice(0, 64)}`);
  }
  for (const [name, field] of Object.entries(fields)) {
    if (!Object.hasOwn(values, name)) {
      if (!field.optional) throw new BadRequest(`Missing field: ${name}`);
      continue;
    }
    try {
      validator(field.schema).parse(values[name]);
    } catch {
      throw new BadRequest(`Invalid value for field: ${name}`);
    }
  }
  return values;
}

function builder(method: Method): RouteBuilder {
  return <const S extends Shape, R>(path: string, options: RawOptions | TypedOptions<S, R>): HttpRoute => {
    if (typeof options.handler !== "function") throw new Error("An HTTP route needs a handler");
    const contract = { method, path };
    if (options.args === undefined || options.returns === undefined) {
      if (options.args !== undefined || options.returns !== undefined) {
        throw new Error(`HTTP route ${path} needs both args and returns, or neither`);
      }
      const { handler } = options as RawOptions;
      return freeze({ [definition]: true as const, contract, handler });
    }
    const { args, returns, handler } = options as TypedOptions<S, R>;
    const { fields } = argumentSchema(args) as Extract<Schema, { type: "object" }>;
    const names = path.split("/").flatMap((segment) => (segment.startsWith(":") ? [segment.slice(1)] : []));
    for (const name of names) {
      if (!Object.hasOwn(fields, name)) throw new Error(`HTTP route ${path} has no argument for :${name}`);
    }
    for (const [name, field] of Object.entries(fields)) {
      if ((method === "GET" || method === "DELETE" || names.includes(name)) && !textual(field.schema)) {
        throw new Error(`HTTP route ${path} can't read ${name} from its URL; use a string, number, boolean or enum`);
      }
    }
    return freeze({
      [definition]: true as const,
      contract,
      handler: (ctx: HttpContext) => {
        const result = handler(ctx, freeze(argumentsOf(fields, method, ctx.request)) as InferObject<S>);
        return isResponse(result) ? result : json(200, returns.parse(result));
      },
    });
  };
}

/** Builds an HTTP endpoint. A path segment that begins with `:` matches any one segment and names it. */
export const http = Object.freeze({
  /** Answers HEAD too. */
  get: builder("GET"),
  post: builder("POST"),
  put: builder("PUT"),
  patch: builder("PATCH"),
  delete: builder("DELETE"),
  options: builder("OPTIONS"),
});

/** The environment's HTTP routes, by the name logs give them: the default export of `server/http.ts`. */
export function defineHttp(entries: Readonly<Record<string, HttpRoute>>): HttpDefinition {
  const names = new Map<string, string>();
  for (const [name, entry] of Object.entries(entries)) {
    if (entry === null || typeof entry !== "object" || entry[definition] !== true) {
      throw new Error(`HTTP route ${name} must be created with http.get(), http.post() or another method`);
    }
    const { method, path } = entry.contract;
    const key = `${method} ${path.replaceAll(/\/:[^/]*/g, "/:")}`;
    const other = names.get(key);
    if (other !== undefined) throw new Error(`HTTP routes ${other} and ${name} both answer ${method} ${path}`);
    names.set(key, name);
  }
  return freeze({ [routes]: true as const, entries: { ...entries } });
}

export function isHttp(value: unknown): value is HttpDefinition {
  return value !== null && typeof value === "object" && routes in value && value[routes] === true;
}

type Pairs = readonly { readonly name: string; readonly value: string }[];
interface RawRequest {
  readonly method: string;
  readonly path: string;
  readonly params: Pairs;
  readonly query: Pairs;
  readonly headers: Pairs;
  readonly body: string;
}

function record(pairs: Pairs): Record<string, string> {
  return Object.fromEntries(pairs.map(({ name, value }) => [name, value]));
}

/** Compiler adapter: answers one request, as pairs since the contract has no type for a map. */
export function invokeHttp(route: HttpRoute, raw: RawActionContext, request: RawRequest): object {
  const { method, path, body } = request;
  const context: HttpContext = extendContext(actionContext(raw), {
    request: freeze({
      method,
      path,
      body,
      params: record(request.params),
      query: record(request.query),
      headers: record(request.headers),
      json: (): unknown => {
        try {
          return JSON.parse(body);
        } catch {
          throw new BadRequest("The request body must be JSON");
        }
      },
    }),
    respond,
  });
  let result: HttpResponse;
  try {
    result = route.handler(context);
  } catch (error) {
    if (!(error instanceof BadRequest)) throw error;
    result = json(400, { error: error.message });
  }
  if (!isResponse(result)) throw new Error("An HTTP handler must return ctx.respond(...)");
  return {
    status: result.status,
    headers: Object.entries(result.headers).map(([name, value]) => ({ name, value })),
    body: result.body,
  };
}

/** Compiler adapter: the exports that answer each route. */
export function httpHandlers(
  value: HttpDefinition,
): Record<string, (ctx: RawActionContext, request: RawRequest) => object> {
  return Object.fromEntries(
    Object.entries(value.entries).map(([name, route]) => [
      `http_${name}`,
      (ctx: RawActionContext, request: RawRequest) => invokeHttp(route, ctx, request),
    ]),
  );
}

/** Compiler adapter: the actions the contract lists for the routes, by path. */
export function httpFunctions(value: HttpDefinition): [string, object][] {
  const object = (fields: Record<string, object>) => ({
    type: "object",
    fields: Object.fromEntries(Object.entries(fields).map(([name, schema]) => [name, { schema }])),
  });
  const string = { type: "string" };
  const pairs = { type: "array", items: object({ name: string, value: string }) };
  return Object.keys(value.entries).map((name) => [
    `http/${name}`,
    {
      kind: "action",
      visibility: "internal",
      export: `http_${name}`,
      arguments: object({ method: string, path: string, params: pairs, query: pairs, headers: pairs, body: string }),
      result: object({ status: { type: "integer" }, headers: pairs, body: string }),
    },
  ]);
}

/** Compiler adapter: the contract's routes, by name. */
export function httpRoutes(value: HttpDefinition): Record<string, HttpRoute["contract"]> {
  return Object.fromEntries(Object.entries(value.entries).map(([name, route]) => [name, route.contract]));
}
