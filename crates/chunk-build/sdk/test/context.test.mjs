import assert from "node:assert/strict";
import test from "node:test";

import { defineFunctions, defineSchema, defineTable, internalQuery, query, v } from "../src/index.ts";

test("context providers are ordered and isolated for each invocation", () => {
  const calls = [];
  const enriched = query
    .withContext(({ caller }) => {
      calls.push(caller.player);
      return { player: { id: caller.player } };
    })
    .withContext(({ player }) => ({ greeting: `Hello, ${player.id}` }));
  const options = {
    args: { suffix: v.string() },
    returns: v.string(),
    handler: (ctx, args) => ctx.greeting + args.suffix,
  };
  const read = enriched(options);
  assert.deepEqual(read.contract, query(options).contract);
  assert.equal(read.handler({ caller: { player: "bob" }, db: {} }, { suffix: "?" }), "Hello, bob?");
  assert.equal(read.handler({ caller: { player: "alice" }, db: {} }, { suffix: "!" }), "Hello, alice!");
  assert.deepEqual(calls, ["bob", "alice"]);
  assert.equal(
    query({
      args: {},
      returns: v.boolean(),
      handler: (ctx) => "player" in ctx,
    }).handler({ caller: null, db: {} }, {}),
    false,
  );
});

test("context enrichment cannot overwrite existing fields or change caller identity", () => {
  const context = { caller: { player: "alice" }, db: {} };
  const options = { args: {}, returns: v.null(), handler: () => assert.fail("handler must not run") };
  for (const extra of [{ caller: { player: "bob" } }, { db: {} }, [], null, new Date(0)]) {
    const read = query.withContext(() => extra)(options);
    assert.throws(() => read.handler(context, {}), /Context/);
  }
  for (const key of ["toString", "constructor"]) {
    const read = query.withContext(() => ({ [key]: "custom" }))({
      args: {},
      returns: v.string(),
      handler: (ctx) => ctx[key],
    });
    assert.equal(read.handler(context, {}), "custom");
  }
  assert.throws(
    () =>
      query
        .withContext(({ caller }) => {
          caller.player = "bob";
          return {};
        })(options)
        .handler(context, {}),
    TypeError,
  );
  assert.throws(
    () =>
      query
        .withContext(() => ({ rank: "member" }))
        .withContext(() => ({ rank: "admin" }))(options)
        .handler(context, {}),
    /Context field already exists: rank/,
  );
  assert.deepEqual(context.caller, { player: "alice" });
});

test("schema-bound providers share the invocation reader or writer and may reject before the handler", () => {
  const typed = defineFunctions(defineSchema({ profiles: defineTable({ rank: v.string() }) }));
  const writes = [];
  const context = {
    caller: { player: "alice" },
    db: { get: () => ({ rank: "member" }), put: (...args) => writes.push(args) },
  };
  const loadProfile = ({ db }) => ({ profile: db.get("profiles:alice") });
  const options = { args: {}, returns: v.string(), handler: ({ profile }) => profile.rank };
  const read = typed.query.withContext(loadProfile).withContext(({ db }) => {
    assert.equal("patch" in db, false);
    return {};
  })(options);
  assert.equal(read.handler(context, {}), "member");
  const edit = typed.mutation.withContext(loadProfile)({
    args: {},
    returns: v.null(),
    handler: ({ db, profile }) => {
      db.patch(profile._id, { rank: "admin" });
      return null;
    },
  });
  edit.handler(context, {});
  assert.deepEqual(writes, [["profiles", "profiles:alice", { rank: "admin" }]]);
  const denied = internalQuery.withContext(() => {
    throw new Error("Player required");
  })({
    args: {},
    returns: v.null(),
    handler: () => assert.fail("handler must not run"),
  });
  assert.equal(denied.contract.visibility, "internal");
  assert.throws(() => denied.handler({ caller: null, db: {} }, {}), /Player required/);
});

test("wrappers read the caller only when the handler does", () => {
  const typed = defineFunctions(defineSchema({ profiles: defineTable({ rank: v.string() }) }));
  let reads = 0;
  const context = () => ({
    get caller() {
      reads++;
      return { player: "alice" };
    },
    db: {},
  });
  const builders = [query, typed.query, query.withContext(() => ({ extra: 1 })), typed.query.withContext(() => ({}))];
  for (const build of builders) {
    reads = 0;
    build({ args: {}, returns: v.null(), handler: () => null }).handler(context(), {});
    assert.equal(reads, 0);
    const read = build({ args: {}, returns: v.string(), handler: (ctx) => ctx.caller.player + ctx.caller.player });
    assert.equal(read.handler(context(), {}), "alicealice");
    assert.equal(reads, 1);
  }
});
