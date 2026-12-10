import { mutation, query, v } from "#chunk";

// Used only to size and verify the cell benchmark's cold-store fixture.
export const add = mutation({
  args: { part: v.integer() },
  returns: v.null(),
  handler: ({ db }, { part }) => {
    db.insert("ballast", { part, payload: "x".repeat(256 * 1024) });
    return null;
  },
});

export const check = query({
  args: { part: v.integer() },
  returns: v.integer(),
  handler: ({ db }, { part }) => {
    const found = db
      .query("ballast")
      .withIndex("by_part", (q) => q.eq("part", part))
      .unique();
    return found?.payload.length ?? 0;
  },
});
