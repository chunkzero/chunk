declare function call(op: string, request: string, response: Uint8Array): number;
declare function read(out: Uint8Array): number;
declare function output(body: string): number;

const buffer = new Uint8Array(65536);
const decoder = new TextDecoder();

function message(): string {
  return decoder.decode(buffer.subarray(0, read(buffer)));
}

export function invoke(): number {
  const name = message();
  const args = JSON.parse(message()) as { who: string };
  const length = call("greet", args.who, buffer);
  if (length < 0) return 1;
  const reply = decoder.decode(buffer.subarray(0, length));
  output(JSON.stringify({ name, reply }));
  return 0;
}

export function describe(): number {
  output("{}");
  return 0;
}
