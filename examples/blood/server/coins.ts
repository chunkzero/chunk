import { mutation, query, v } from "#chunk";

const player = v.object({ session: v.session(), app: v.string(), player: v.player() });

export const balance = query({
  args: {},
  returns: v.integer(),
  handler: ({ db, caller }) =>
    db
      .query("wallets")
      .withIndex("by_player", (q) => q.eq("player", player.parse(caller).player))
      .unique()?.coins ?? 0,
});

export const earn = mutation({
  args: { amount: v.integer() },
  returns: v.integer(),
  handler: ({ db, caller }, { amount }) => {
    if (amount < 1 || amount > 64) throw new Error("No block pays that much");
    const id = player.parse(caller).player;
    const wallet = db
      .query("wallets")
      .withIndex("by_player", (q) => q.eq("player", id))
      .unique();
    if (!wallet) {
      db.insert("wallets", { player: id, coins: amount });
      return amount;
    }
    db.patch(wallet._id, { coins: wallet.coins + amount });
    return wallet.coins + amount;
  },
});
