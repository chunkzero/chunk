import { defineSchema, defineTable, v } from "#chunk/schema";

export default defineSchema({
  wallets: defineTable({ player: v.player(), coins: v.integer() }).index("by_player", ["player"]),
});
