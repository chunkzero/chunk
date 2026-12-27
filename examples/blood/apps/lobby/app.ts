import { command, defineApp } from "#chunk";

import { announce } from "../../server/session-methods.ts";

export default defineApp({
  id: "lobby",
  runtime: { maxPlayers: 50 },
  destinations: {
    main: { implementation: "default", key: "lobby" },
  },
  commands: {
    wave: command("wave", {
      handler: (ctx) => {
        const seen = ctx.session.call(announce, { text: "Someone waves" });
        ctx.player.message(`${seen} player(s) saw it`);
      },
    }),
  },
});
