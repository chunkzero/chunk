import { defineApp, v } from "#chunk";

const config = v.object({ block: v.enum("stone", "deepslate"), pay: v.integer() });

export default defineApp({
  id: "mine",
  runtime: { maxPlayers: 16 },
  implementations: { quarry: { config } },
  destinations: {
    stone: { implementation: "quarry", key: "stone", emptyTimeoutSeconds: 30, config: { block: "stone", pay: 1 } },
    deep: { implementation: "quarry", key: "deep", emptyTimeoutSeconds: 30, config: { block: "deepslate", pay: 3 } },
  },
});
