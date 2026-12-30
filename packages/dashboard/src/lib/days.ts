const sameYear = new Intl.DateTimeFormat("en", { weekday: "long", month: "long", day: "numeric" });
const otherYear = new Intl.DateTimeFormat("en", { dateStyle: "long" });

/** Splits items in time order into runs that share a local day, each named relative to `now`. */
export function groupByDay<Item>(items: readonly Item[], timeOf: (item: Item) => Date, now: Date) {
  const today = now.toDateString();
  const yesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1).toDateString();
  const groups: { day: string; label: string; items: Item[] }[] = [];
  for (const item of items) {
    const time = timeOf(item);
    const day = time.toDateString();
    const last = groups.at(-1);
    if (last?.day === day) {
      last.items.push(item);
      continue;
    }
    const date = time.getFullYear() === now.getFullYear() ? sameYear : otherYear;
    const label = day === today ? "Today" : day === yesterday ? "Yesterday" : date.format(time);
    groups.push({ day, label, items: [item] });
  }
  return groups;
}
