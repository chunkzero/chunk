import { sessionMethod, v } from "#chunk";

/** Shows a message to everyone in the caller's lobby, and says how many that were. */
export const announce = sessionMethod({
  app: "lobby",
  session: "default",
  name: "announce",
  args: { text: v.string() },
  returns: v.integer(),
});
