/** Ticks from zero to at least `max`, at round steps: of 1, 2 or 5 in `base` 10, or of powers of two in 1024. */
export function valueTicks(max: number, base: 10 | 1024, count = 4): number[] {
  if (max <= 0) return [0, 1];
  const rough = max / count;
  const magnitude = base ** Math.floor(Math.log(rough) / Math.log(base));
  const steps = base === 10 ? [1, 2, 5, 10] : [1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024];
  const step = (steps.find((candidate) => candidate * magnitude >= rough) ?? base) * magnitude;
  return Array.from({ length: Math.ceil(max / step - 1e-9) + 1 }, (_, index) => index * step);
}

const minute = 60_000;
const hour = 60 * minute;
const day = 24 * hour;
const timeSteps = [
  minute,
  5 * minute,
  10 * minute,
  15 * minute,
  30 * minute,
  hour,
  2 * hour,
  4 * hour,
  6 * hour,
  12 * hour,
  day,
  2 * day,
  5 * day,
  7 * day,
];

/** Round local times between `start` and `end`, at most `count` of them. */
export function timeTicks(start: number, end: number, count: number): number[] {
  const step = timeSteps.find((candidate) => (end - start) / candidate <= count) ?? 7 * day;
  const offset = new Date(end).getTimezoneOffset() * minute;
  const ticks = [];
  for (let tick = Math.ceil((start - offset) / step) * step + offset; tick <= end; tick += step) ticks.push(tick);
  return ticks;
}

/** `points` split where nothing was reported for longer than `gap`. */
export function runs<T extends { time: number }>(points: T[], gap: number): T[][] {
  const result: T[][] = [];
  let last: T | undefined;
  for (const point of points) {
    if (last && point.time - last.time <= gap) result.at(-1)?.push(point);
    else result.push([point]);
    last = point;
  }
  return result;
}
