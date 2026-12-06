// A guest that calls the backend's ops directly, standing in for the SDK.
declare function call(op: string, request: string, response: Uint8Array): number;
declare function read(out: Uint8Array): number;
declare function output(body: string): number;

const buffer = new Uint8Array(65536);
const decoder = new TextDecoder();

function message(length: number): string {
  if (length <= buffer.length) return decoder.decode(buffer.subarray(0, length));
  const large = new Uint8Array(length);
  read(large);
  return decoder.decode(large);
}

function host(op: string, request: string): string {
  const length = call(op, request, buffer);
  if (length < 0) throw new Error(op + ": " + message(-length - 1));
  return message(length);
}

interface Counter {
  value: number;
}

interface Link {
  url: string;
}

interface Outcome {
  state: string;
  body: string;
}

function counter(): number {
  const document = host("read", JSON.stringify({ kind: "get", table: "counters", id: "a" }));
  return document === "null" ? 0 : (JSON.parse(document) as Counter).value;
}

function rows(): number {
  const scanned = host("read", JSON.stringify({ kind: "scan", table: "counters", start: null, end: null }));
  return (JSON.parse(scanned) as unknown[]).length;
}

function increment(): number {
  const value = counter() + 1;
  host("write", JSON.stringify({ kind: "put", key: { table: "counters", id: "a" }, value: { value } }));
  return value;
}

function bump(url: string): string {
  const count = host("mutation", JSON.stringify({ function: "increment", arguments: null }));
  const outcome = JSON.parse(host("fetch", JSON.stringify({ url }))) as Outcome;
  return count + " " + outcome.state + " " + outcome.body;
}

function env(): string {
  const token = host("secret", JSON.stringify({ name: "TOKEN" }));
  return host("env", "null") + " " + host("secrets", "null") + " " + token;
}

function run(name: string, args: string): string {
  if (name === "count") return JSON.stringify(counter() + "/" + rows());
  if (name === "increment") return JSON.stringify(increment());
  if (name === "bump") return JSON.stringify(bump((JSON.parse(args) as Link).url));
  if (name === "nap") return host("sleep", JSON.stringify({ milliseconds: 10000 }));
  if (name === "env" || name === "secretEnv") return JSON.stringify(env());
  throw new Error("unknown function " + name);
}

export function invoke(): number {
  const name = message(read(buffer));
  const args = message(read(buffer));
  try {
    output(run(name, args));
    return 0;
  } catch (error) {
    output(String(error));
    return 1;
  }
}
