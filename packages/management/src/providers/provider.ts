/**
 * A hosting backend that runs machines for environments: the Docker/Podman provider here, or a hosted install's own.
 * Only the management service calls it; environments never hold provider credentials. Every method is idempotent, so
 * a reconciler can repeat a step after a crash.
 *
 * A provider only touches machines and volumes this install created, which it marks with ownership labels. Anything
 * else under a name it is asked about fails with `OwnershipError` and is left alone.
 *
 * A create can finish after the request it was for was released or its environment deleted, so the reconciler lists
 * the machines and volumes this install owns and destroys those nothing tracks by name.
 *
 * The reconciler bounds how long it waits for each call. One it gave up on may still finish later, even while it repeats
 * that call or makes another for the same machine, so every method must stay correct under that overlap: one name never
 * holds two machines, and IDs are never reused.
 */
export interface Provider {
  /**
   * Creates a machine without starting it. A machine that already exists under `spec.name` is returned as it is when
   * this install created it with the same labels. Throws `NoCapacityError`, having created nothing, when there is no
   * room for it right now; starting a created machine never needs more room.
   */
  create(spec: MachineSpec): Promise<Machine>;
  /**
   * Replaces the machine under `spec.name` with one that runs `spec`, keeping its volumes and its addresses, and returns
   * the new machine running. Does nothing but start a machine that already runs `spec`, and creates a missing one. The
   * machine is down as briefly as the provider can make it: whatever can fail or takes long, such as fetching the image,
   * comes before the old one stops. Repeating a call that was cut short anywhere finishes it. The old machine is asked to
   * exit and has stopped before the new one starts, so the two never use the volumes at once.
   *
   * Optional: without it, cells on another image are drained instead, which restarts their cores elsewhere. When a
   * machine can't keep its IP address, its cores' JVMs are replaced and their players disconnected.
   */
  replace?(spec: MachineSpec): Promise<Machine>;
  /**
   * Starts or resumes the machine; a running machine stays running. IDs are never reused, so a start aimed at a
   * destroyed machine fails and starts nothing.
   */
  start(id: string): Promise<Machine>;
  /**
   * Suspends the machine, keeping its memory where the host can; a suspended machine stays suspended. Only JVM machines
   * are suspended; cells run until destroyed.
   */
  suspend(id: string): Promise<Machine>;
  /** Stops the machine, keeping its volumes; a stopped machine stays stopped. */
  stop(id: string): Promise<Machine>;
  /** The machine's current state; `missing` when it does not exist. */
  status(id: string): Promise<Machine>;
  /** The machine this install created under `name`, or undefined when there is none. */
  find(name: string): Promise<Machine | undefined>;
  /**
   * Removes the machine created under `name` and every volume created for it. Missing ones are not an error, and
   * volumes are removed even when the machine is already gone, so a retry finishes an interrupted removal.
   *
   * With `id`, removes them only when the machine now under `name` has that ID, and nothing otherwise, so a stale
   * caller cannot remove a replacement created under the same name since.
   */
  destroy(name: string, options?: { id: string }): Promise<void>;
  /**
   * Every machine this install created, with the name it was created under. A name only volumes are left under, such as
   * one whose create was cut short before its machine existed, is listed as a `missing` machine with no ID. Function
   * runners are the provider's own and not listed.
   */
  list(): Promise<Machine[]>;
  /**
   * Makes sure a function runner built from `spec` is running beside the cell machine named `cell`, in a machine of its
   * own where the cell's cores reach it, replacing one built from another spec, and returns its private endpoint, `http://<host>:<port>`. The provider names,
   * places and sizes runners, and may share one among many cells; it keeps each running for as long as it likes, and
   * must keep the endpoint it returns for a cell stable, since cores read it only when they start.
   */
  ensureRunner(cell: string, spec: RunnerSpec): Promise<string>;
}

/** A function runner: the environment image's `chunk-runner`, which serves cores on `port`. */
export interface RunnerSpec {
  image: string;
  command: string[];
  env: Record<string, string>;
  port: number;
}

export interface MachineSpec {
  /** Unique per provider: lowercase letters, digits and `-`, so it is also a valid hostname. */
  name: string;
  image: string;
  /** Overrides the image's command. */
  command?: string[];
  env: Record<string, string>;
  memoryMib: number;
  cpus: number;
  /** Ownership labels; `create` adopts an existing machine only when they match. */
  labels: Record<string, string>;
  /** Named volumes that live as long as the machine. */
  volumes: { name: string; path: string }[];
  /** Whether the host restarts the machine after it exits; stateless machines are replaced instead. */
  restart: boolean;
}

export type MachineState = "stopped" | "running" | "suspended" | "missing";

export interface Machine {
  id: string;
  name: string;
  state: MachineState;
  /**
   * Hosts other machines and gateways reach the machine at, without ports, the most stable first. Some may change
   * whenever the machine starts.
   */
  addresses: string[];
}

/** Something exists under a name this install uses, but this install did not create it. */
export class OwnershipError extends Error {
  constructor(what: string) {
    super(`${what} exists but was not created by this chunk install; refusing to touch it`);
    this.name = "OwnershipError";
  }
}

/**
 * No room for a new machine right now, such as when every host is full. The reconciler retries with backoff, and fails
 * the request only once there has been no room for a while. The Docker provider never throws it.
 */
export class NoCapacityError extends Error {
  constructor(message = "no capacity for a new machine right now") {
    super(message);
    this.name = "NoCapacityError";
  }
}

/** One vCPU per 2 GiB of memory, at least one. */
export function cpusFor(memoryMib: number): number {
  return Math.max(1, Math.floor(memoryMib / 2048));
}
