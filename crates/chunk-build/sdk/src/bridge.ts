// chunk-wasm's guest ABI. scriptc binds these declarations to the module's `chunk` imports; only the runtime uses
// them. The build compiles this module with types, and everything else as bundled JavaScript.
declare function call(op: string, request: string, response: Uint8Array): number;
declare function read(out: Uint8Array): number;
declare function output(body: string): number;

const buffer = new Uint8Array(64 * 1024);
const decoder = new TextDecoder();

function message(length: number): string {
  if (length <= buffer.length) return decoder.decode(buffer.subarray(0, length));
  const large = new Uint8Array(length);
  read(large);
  return decoder.decode(large);
}

/** The call's next input: the function's name, then its JSON arguments. */
export function input(): string {
  return message(read(buffer));
}

/** Sets the call's JSON result, or its error body. */
export function respond(body: string): void {
  output(body);
}

/** Calls host op `op` with a JSON request and returns its JSON reply, throwing the error a refusal names. */
export function host(op: string, request: string): string {
  const length = call(op, request, buffer);
  if (length >= 0) return message(length);
  const refusal = JSON.parse(message(-length - 1)) as { name: string; message: string };
  if (refusal.name === "RangeError") throw new RangeError(refusal.message);
  if (refusal.name === "TypeError") throw new TypeError(refusal.message);
  if (refusal.name === "SyntaxError") throw new SyntaxError(refusal.message);
  throw new Error(refusal.message);
}
