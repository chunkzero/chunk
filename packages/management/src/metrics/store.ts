import { create } from "@bufbuild/protobuf";
import { sql } from "drizzle-orm";

import { type Db, fetchRows } from "../db.ts";
import { type MetricSeries, MetricSeriesSchema } from "../gen/chunk/management/v1/metrics_pb.ts";
import { timestamp } from "../rpc/validate.ts";
import { metricSeries } from "../schema.ts";

/** What a metric describes. */
export type Subject = { environmentId: string } | { cellId: string };

export interface Sample {
  instance_id: string;
  name: string;
  labels: Record<string, string>;
  /** ISO 8601. */
  time: string;
  value: number;
}

/** Recent history is kept in short steps, and all of it in long ones. */
const short = { step: 30, keepSeconds: 6 * 3600 };
const long = { step: 300, keepSeconds: 30 * 86_400 };

export const defaultWindowSeconds = 3600;
export const maxWindowSeconds = long.keepSeconds;
/** About how many points a series is read as, whatever the window. */
const targetPoints = 120;

const columns = (subject: Subject) =>
  "environmentId" in subject
    ? { environment: subject.environmentId, cell: null }
    : { environment: null, cell: subject.cellId };

/** Adds samples to their series' history. A sample reported twice only weighs more in its span's mean. */
export async function recordSamples(db: Db, subject: Subject, samples: Sample[]): Promise<void> {
  if (samples.length === 0) return;
  const { environment, cell } = columns(subject);
  const rows = sql`jsonb_to_recordset(${JSON.stringify(samples)}::text::jsonb)
    as s(instance_id text, name text, labels jsonb, time timestamptz, value double precision)`;
  // Inserted in one order, so concurrent reports of the same series don't deadlock.
  await db.execute(sql`
    insert into metric_series (environment_id, cell_id, instance_id, name, labels)
    select distinct ${environment}::text, ${cell}::text, instance_id, name, labels from ${rows}
    order by instance_id, name, labels
    on conflict do nothing`);
  await db.execute(sql`
    insert into metric_points (series_id, step, time, count, sum, max, last_time)
    select m.id, k.step, date_bin(make_interval(secs => k.step), s.time, 'epoch'), count(*), sum(s.value), max(s.value),
      max(s.time)
    from ${rows}
    join metric_series m on m.environment_id is not distinct from ${environment}::text
      and m.cell_id is not distinct from ${cell}::text
      and m.instance_id = s.instance_id and m.name = s.name and m.labels = s.labels
    cross join (values (${short.step}::int), (${long.step}::int)) k(step)
    group by 1, 2, 3
    order by 1, 2, 3
    on conflict (series_id, step, time) do update set
      count = metric_points.count + excluded.count,
      sum = metric_points.sum + excluded.sum,
      max = greatest(metric_points.max, excluded.max),
      last_time = greatest(metric_points.last_time, excluded.last_time)`);
}

/** The span each point of a window covers: a whole number of the finest stored steps that reach back far enough. */
function stepOf(windowSeconds: number): { stored: number; step: number } {
  const { step: stored } = windowSeconds <= short.keepSeconds ? short : long;
  return { stored, step: Math.max(1, Math.ceil(windowSeconds / targetPoints / stored)) * stored };
}

/**
 * Reads the metrics named, over the last `windowSeconds`. Instances are joined by name and labels: a gauge is the mean
 * of what they reported, and a counter (`_total`) all their increases per second.
 */
export async function readMetrics(
  db: Db,
  subject: Subject,
  names: string[],
  windowSeconds: number,
): Promise<{ stepSeconds: number; series: MetricSeries[] }> {
  const { environment, cell } = columns(subject);
  const { stored, step } = stepOf(windowSeconds);
  const wanted = sql`(select jsonb_array_elements_text(${JSON.stringify(names)}::text::jsonb))`;
  const start = sql`date_bin(make_interval(secs => ${step}), now() - make_interval(secs => ${windowSeconds}), 'epoch')`;
  // Reads a little before the window, so counters have a value to grow from in its first span.
  const rows = await fetchRows<{
    name: string;
    labels: Record<string, string>;
    times: number[];
    values: number[];
    peaks: number[];
  }>(
    db,
    sql`
    with points as (
      select m.name, m.labels, m.name like '%\\_total' as counter, p.*,
        lag(p.max) over earlier as previous, lag(p.last_time) over earlier as previous_time
      from metric_series m join metric_points p on p.series_id = m.id
      where m.environment_id is not distinct from ${environment}::text
        and m.cell_id is not distinct from ${cell}::text
        and m.name in ${wanted}
        and p.step = ${stored} and p.time >= ${start} - make_interval(secs => ${stored * 2})
      window earlier as (partition by p.series_id order by p.time)
    ),
    joined as (
      select name, labels, date_bin(make_interval(secs => ${step}), time, 'epoch') as span,
        case when counter
          -- A counter below its last value started again from zero.
          then sum(case when max < previous then max else max - previous end)
            / extract(epoch from max(last_time) - min(previous_time))::float8
          else sum(sum) / sum(count)
        end as value,
        max(max) as highest, counter
      from points
      where time >= ${start} and (not counter or previous_time < last_time)
      group by name, labels, counter, span
    )
    select name, labels,
      jsonb_agg(extract(epoch from span)::float8 order by span) as times,
      jsonb_agg(value order by span) as values,
      jsonb_agg(case when counter then value else highest end order by span) as peaks
    from joined
    group by name, labels
    order by name, labels`,
  );
  return {
    stepSeconds: step,
    series: rows.map(({ name, labels, times, values, peaks }) =>
      create(MetricSeriesSchema, {
        name,
        labels,
        points: times.map((time, index) => ({
          time: timestamp(new Date(time * 1000)),
          value: values[index] ?? 0,
          peak: peaks[index] ?? 0,
        })),
      }),
    ),
  };
}

/** Deletes history past its keep, and series nothing is left of. */
export async function pruneMetrics(db: Db): Promise<void> {
  for (const { step, keepSeconds } of [short, long]) {
    // Reads reach back to the start of the window's first span, and a little further.
    await db.execute(sql`
      delete from metric_points
      where step = ${step} and time < now() - make_interval(secs => ${keepSeconds + step * 100})`);
  }
  // A series is created just before its first point.
  await db.delete(metricSeries).where(sql`
    ${metricSeries.create_time} < now() - interval '1 hour'
    and not exists (select 1 from metric_points p where p.series_id = ${metricSeries.id})`);
}
