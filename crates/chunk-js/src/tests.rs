mod deployment;
use super::*;
use deployment::Deployment;
use serde_json::{Value, json};
use std::time::Duration;

struct Snapshot;
impl ReadHost for Snapshot {
    fn get(&mut self, _: &Key) -> Result<Option<Value>, String> {
        Ok(Some(json!({"coins": 3})))
    }
    fn scan(&mut self, _: &str, _: Option<&str>, _: Option<&str>) -> Result<Vec<(String, Value)>, String> {
        Ok(vec![])
    }
}

fn invocation() -> Invocation {
    Invocation {
        export: "default".into(),
        arguments: json!({"id":"player"}).into(),
        caller: json!({"player":"player"}).into(),
        mode: Mode::Mutation,
        timestamp: 1_700_000_000_000,
        seed: 7,
    }
}
fn deployment(body: &str, limits: Limits) -> Deployment {
    Deployment::new("build-a".into(), format!("export default async (ctx, args) => {{ {body} }}"), limits).unwrap()
}
fn call(deployment: &mut Deployment) -> Result<Execution, Error> {
    deployment.execute(invocation(), Box::new(Snapshot), &Cancellation::default())
}
fn run(body: &str) -> Result<Execution, Error> {
    call(&mut deployment(body, Limits::default()))
}

#[test]
fn deployment_reuses_module_state_but_isolates_snapshots_and_other_deployments() {
    let source = "let counter = 0; export default async (ctx, args) => { counter++; const p = ctx.db.get('profiles',args.id); ctx.db.put('profiles',args.id,{coins:p.coins+1}); return {counter, p:ctx.db.get('profiles',args.id),caller:ctx.caller.player}; }";
    let mut first = Deployment::new("build-a".into(), source.into(), Limits::default()).unwrap();
    assert_eq!(first.id(), "build-a");
    for counter in 1..=2 {
        let result = call(&mut first).unwrap();
        assert_eq!(value(&result), json!({"counter":counter,"p":{"coins":4},"caller":"player"}));
        assert_eq!(result.writes.len(), 1);
        assert_eq!(result.writes[0].value, Some(json!({"coins":4})));
    }
    // Separate owners also isolate environments that happen to use the same deployment ID.
    for id in ["build-b", "build-a"] {
        let mut other = Deployment::new(id.into(), source.into(), Limits::default()).unwrap();
        assert_eq!(value(&call(&mut other).unwrap())["counter"], json!(1));
        assert!(value(&call(&mut first).unwrap())["counter"].as_u64().unwrap() > 2);
    }
}

#[test]
fn retained_capabilities_cannot_access_later_transactions_or_callers() {
    let mut engine = deployment(
        r"
        if (!globalThis.old) { globalThis.old = ctx; return null; }
        let denied = 0;
        for (const op of [() => old.db.get('profiles','p'), () => old.db.scan('profiles'),
            () => old.db.put('profiles','p',{}), () => old.db.delete('profiles','p'),
            () => old.scheduler.cancel('job')]) {
            try { op(); } catch { denied++; }
        }
        return {denied, old:old.caller.player, current:ctx.caller.player, p:ctx.db.get('profiles','p')};
    ",
        Limits::default(),
    );
    call(&mut engine).unwrap();
    let mut next = invocation();
    next.caller = json!({"player":"other"}).into();
    let result = engine.execute(next, Box::new(Snapshot), &Cancellation::default()).unwrap();
    assert_eq!(value(&result), json!({"denied":5,"old":"player","current":"other","p":{"coins":3}}));
    assert!(result.writes.is_empty());
}

#[test]
fn hosts_learn_when_the_caller_or_time_is_read() {
    struct Tracked(std::rc::Rc<std::cell::Cell<u32>>);
    impl ReadHost for Tracked {
        fn read_caller(&mut self) {
            self.0.set(self.0.get() + 1);
        }
        fn read_time(&mut self) {
            self.0.set(self.0.get() + 100);
        }
        fn get(&mut self, key: &Key) -> Result<Option<Value>, String> {
            Snapshot.get(key)
        }
        fn scan(&mut self, _: &str, _: Option<&str>, _: Option<&str>) -> Result<Vec<(String, Value)>, String> {
            Ok(vec![])
        }
    }
    let mut engine = deployment(
        "if (args.id === 'caller') throw new Error(ctx.caller.player + ctx.caller.player); if (args.id === 'time') return new Date().getTime(); return ctx.db.get('profiles','p');",
        Limits::default(),
    );
    let reads = std::rc::Rc::new(std::cell::Cell::new(0));
    engine.execute(invocation(), Box::new(Tracked(reads.clone())), &Cancellation::default()).unwrap();
    assert_eq!(reads.get(), 0);
    let mut read = invocation();
    read.arguments = json!({"id":"caller"}).into();
    assert!(engine.execute(read, Box::new(Tracked(reads.clone())), &Cancellation::default()).is_err());
    assert_eq!(reads.get(), 1);
    let mut time = invocation();
    time.arguments = json!({"id":"time"}).into();
    engine.execute(time, Box::new(Tracked(reads.clone())), &Cancellation::default()).unwrap();
    assert_eq!(reads.get(), 101);
}

#[test]
fn failed_call_discards_writes_and_retains_module_state() {
    let mut engine = deployment(
        "globalThis.count = (globalThis.count || 0) + 1; if (args.fail) { ctx.db.put('profiles','p',{}); throw Error('rollback'); } return count;",
        Limits::default(),
    );
    assert_eq!(value(&call(&mut engine).unwrap()), json!(1));
    let mut fail = invocation();
    fail.arguments = json!({"fail":true}).into();
    assert!(engine.execute(fail, Box::new(Snapshot), &Cancellation::default()).is_err());
    let result = call(&mut engine).unwrap();
    assert_eq!(value(&result), json!(3));
    assert!(result.writes.is_empty());
}

#[test]
fn ambient_apis_and_query_writes_are_denied() {
    let result = run("return [typeof Deno, typeof __bootstrap, typeof __infra, typeof fetch, typeof process, typeof Intl, typeof SharedArrayBuffer, typeof WebAssembly];").unwrap();
    assert_eq!(value(&result), json!(vec!["undefined"; 8]));
    assert!(run("return await import('ext:core/mod.js');").is_err());
    assert!(run("return await import('file:///etc/passwd');").is_err());
    assert!(run("return NaN;").is_err());
    assert!(run("Promise.reject(Error('unhandled')); return 42;").is_err());
    let mut engine = deployment("ctx.db.put('profiles','p',{}); return null;", Limits::default());
    assert_eq!(call(&mut engine).unwrap().writes.len(), 1);
    let mut query = invocation();
    query.mode = Mode::Query;
    assert!(engine.execute(query, Box::new(Snapshot), &Cancellation::default()).is_err());
}

#[test]
fn loops_pending_promises_and_heap_exhaustion_recycle_the_engine() {
    for body in ["while(true) {}", "await new Promise(() => {});", "while(true) { await Promise.resolve(); }"] {
        let mut engine = deployment(
            &format!("if(args.fail) {{ {body} }} return 42;"),
            Limits { execution: Duration::from_millis(100), ..Limits::default() },
        );
        let mut fail = invocation();
        fail.arguments = json!({"fail":true}).into();
        assert!(engine.execute(fail, Box::new(Snapshot), &Cancellation::default()).is_err(), "{body}");
        assert_eq!(value(&call(&mut engine).unwrap()), json!(42));
    }
    let mut engine = deployment(
        "if(args.fail) { const a=[]; while(true) a.push(new Array(10000).fill('xxxxxxxx')); } return 42;",
        Limits { execution: Duration::from_secs(5), heap_bytes: 16 * 1024 * 1024 },
    );
    let mut fail = invocation();
    fail.arguments = json!({"fail":true}).into();
    let result = engine.execute(fail, Box::new(Snapshot), &Cancellation::default());
    assert!(matches!(result, Err(Error::Heap)), "{result:?}");
    assert_eq!(value(&call(&mut engine).unwrap()), json!(42));
    assert!(
        Deployment::new(
            "bad".into(),
            "while(true) {}".into(),
            Limits { execution: Duration::from_millis(100), ..Limits::default() }
        )
        .is_err()
    );
}

#[test]
fn invocation_time_and_randomness_are_deterministic_without_removing_date_behavior() {
    let mut engine = Deployment::new(
        "clock".into(),
        r"
        const epoch = new Date(0);
        const bytes = new Uint8Array([1, 2, 3]);
        class GameDate extends Date {}
        export default () => ({
          now: Date.now(), constructed: +new Date(), called: Date(),
          inherited: +new GameDate(), epoch: +epoch,
          parsed: Date.parse('1970-01-01T00:00:00.000Z'),
          utc: Date.UTC(1970, 0, 1), instance: epoch instanceof Date,
          subclass: new GameDate() instanceof GameDate,
          restored: +new (epoch.constructor)(),
          bytes: Array.from(bytes), random: [Math.random(), Math.random()]
        });
        "
        .into(),
        Limits::default(),
    )
    .unwrap();
    let first = value(&call(&mut engine).unwrap());
    assert_eq!(value(&call(&mut engine).unwrap()), first);
    for key in ["now", "constructed", "inherited", "restored"] {
        assert_eq!(first[key], json!(invocation().timestamp));
    }
    assert_eq!(first["epoch"], json!(0));
    assert_eq!(first["parsed"], json!(0));
    assert_eq!(first["utc"], json!(0));
    assert_eq!(first["instance"], json!(true));
    assert_eq!(first["subclass"], json!(true));
    assert_eq!(first["bytes"], json!([1, 2, 3]));
    let mut next = invocation();
    next.timestamp += 1;
    next.seed += 1;
    let second = engine.execute(next, Box::new(Snapshot), &Cancellation::default()).unwrap();
    assert_ne!(first["now"], value(&second)["now"]);
    assert_ne!(first["random"], value(&second)["random"]);
    for value in value(&second)["random"].as_array().unwrap() {
        assert!((0.0..1.0).contains(&value.as_f64().unwrap()));
    }
}

#[test]
fn initialization_cannot_observe_invocation_time_or_randomness() {
    for expression in ["Date.now()", "new Date()", "Date()", "Math.random()", "new Date(0).constructor.now()"] {
        assert!(
            Deployment::new(
                "clock".into(),
                format!("const value = {expression}; export default () => value;"),
                Limits::default(),
            )
            .is_err(),
            "{expression}"
        );
    }
    let mut engine = deployment("return Date.now();", Limits::default());
    let mut invalid = invocation();
    invalid.timestamp = i64::MAX;
    assert!(matches!(engine.execute(invalid, Box::new(Snapshot), &Cancellation::default()), Err(Error::Invalid(_))));
}

#[test]
fn buffer_budget_bounds_total_retained_allocations_and_recycles_after_exhaustion() {
    let mut engine = deployment(
        "if (args.fail) { globalThis.buffers = []; for(let i=0; i<16; i++) buffers.push(new Uint8Array(2 * 1024 * 1024)); } return 42;",
        Limits { execution: Duration::from_secs(5), heap_bytes: 16 * 1024 * 1024 },
    );
    let mut fail = invocation();
    fail.arguments = json!({"fail": true}).into();
    let result = engine.execute(fail, Box::new(Snapshot), &Cancellation::default());
    assert!(matches!(result, Err(Error::Heap)), "{result:?}");
    assert_eq!(value(&call(&mut engine).unwrap()), json!(42));
    assert!(run("return new ArrayBuffer(1, {maxByteLength: 1024}).resizable;").is_err());
    // Reading options once and omitting them from native construction prevents
    // a getter from sneaking a resizable allocation past the wrapper's check.
    assert_eq!(
        value(&run("let reads=0; return new ArrayBuffer(1, {get maxByteLength() { return reads++ ? 1024 : undefined; }}).resizable;").unwrap()),
        json!(false)
    );
    assert!(run("return new (new Uint8Array(1).buffer.constructor)(1, {maxByteLength: 1024}).resizable;").is_err());
}

#[test]
fn cancellation_interrupts_execution_and_discards_speculative_writes() {
    let mut engine =
        deployment("if(args.fail) { ctx.db.put('profiles','p',{}); while(true) {} } return 42;", Limits::default());
    let cancellation = Cancellation::default();
    let trigger = cancellation.clone();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        trigger.cancel();
    });
    let mut fail = invocation();
    fail.arguments = json!({"fail":true}).into();
    let result = engine.execute(fail, Box::new(Snapshot), &cancellation);
    thread.join().unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    let result = call(&mut engine).unwrap();
    assert_eq!(value(&result), json!(42));
    assert!(result.writes.is_empty());
}

#[test]
fn absent_return_is_null_and_missing_exports_are_invalid() {
    assert_eq!(value(&run("").unwrap()), Value::Null);
    assert!(run("return { nested: undefined };").is_err());
    let mut engine = deployment("return 42;", Limits::default());
    let mut input = invocation();
    input.export = "missing".into();
    assert!(matches!(
        engine.execute(input, Box::new(Snapshot), &Cancellation::default()),
        Err(Error::Invalid("missing export"))
    ));
}

#[test]
fn engine_merges_puts_and_deletes_into_raw_snapshot_ranges() {
    struct Rows;
    impl ReadHost for Rows {
        fn get(&mut self, _: &Key) -> Result<Option<Value>, String> {
            Ok(None)
        }
        fn scan(&mut self, _: &str, _: Option<&str>, _: Option<&str>) -> Result<Vec<(String, Value)>, String> {
            Ok(vec![("a".into(), json!(1)), ("b".into(), json!(2))])
        }
    }
    let mut engine = deployment(
        "ctx.db.delete('p','a'); ctx.db.put('p','b',3); ctx.db.put('p','c',4); ctx.db.put('p','z',5); return ctx.db.scan('p','a','d');",
        Limits::default(),
    );
    let result = engine.execute(invocation(), Box::new(Rows), &Cancellation::default()).unwrap();
    assert_eq!(value(&result), json!([["b", 3], ["c", 4]]));
}

fn value(execution: &Execution) -> Value {
    serde_json::from_str(&execution.value).unwrap()
}

#[test]
fn json_boundary_preserves_unicode_and_rejects_non_json_results() {
    let mut engine = deployment("return {caller: ctx.caller, args};", Limits::default());
    let mut input = invocation();
    input.caller = json!({"name": "Alex 🦊"}).into();
    input.arguments = json!({"雪": [null, true, "\\\"\n"]}).into();
    let expected = json!({"caller": serde_json::from_str::<Value>(input.caller.as_str()).unwrap(), "args": serde_json::from_str::<Value>(input.arguments.as_str()).unwrap()});
    let result = engine.execute(input, Box::new(Snapshot), &Cancellation::default()).unwrap();
    assert_eq!(value(&result), expected);
    for expression in ["Infinity", "1n", "({bad: undefined})", "[Symbol()]"] {
        assert!(run(&format!("return {expression};")).is_err(), "{expression}");
    }
    assert!(run("return 'x'.repeat(1024 * 1024);").is_err());
}

#[test]
fn engine_switches_releases_and_recycles_independent_deployments() {
    let mut engine = Engine::new().unwrap();
    let ids = ["z", "a", "m"].map(|id| DeploymentId::new(id).unwrap());
    let source = "let n=0; export default (_, args) => { if(args.fail) throw Error('fail'); return ++n; };";
    for id in &ids {
        engine.register(id.clone(), source.into(), Limits::default()).unwrap();
    }
    assert!(engine.register(ids[0].clone(), source.into(), Limits::default()).is_err());
    let execute = |engine: &mut Engine, id: &DeploymentId, input| {
        engine.execute(id, input, Box::new(Snapshot), &Cancellation::default())
    };
    for expected in 1..=2 {
        for id in &ids {
            assert_eq!(value(&execute(&mut engine, id, invocation()).unwrap()), json!(expected));
        }
    }
    assert!(engine.release(&ids[0]));
    assert!(!engine.release(&ids[0]));
    assert!(matches!(execute(&mut engine, &ids[0], invocation()), Err(Error::UnknownDeployment)));
    let bad = DeploymentId::new("bad").unwrap();
    assert!(engine.register(bad, "throw Error('init');".into(), Limits::default()).is_err());
    let mut fail = invocation();
    fail.arguments = json!({"fail": true}).into();
    assert!(execute(&mut engine, &ids[1], fail).is_err());
    assert_eq!(value(&execute(&mut engine, &ids[1], invocation()).unwrap()), json!(3));
    assert_eq!(value(&execute(&mut engine, &ids[2], invocation()).unwrap()), json!(3));
    for _ in 4..10_000 {
        execute(&mut engine, &ids[1], invocation()).unwrap();
    }
    assert_eq!(value(&execute(&mut engine, &ids[1], invocation()).unwrap()), json!(1));
    assert_eq!(value(&execute(&mut engine, &ids[2], invocation()).unwrap()), json!(4));
    // Remaining runtimes drop in map order, not reverse creation order.
}

#[test]
fn host_runs_on_the_callers_thread_without_send_or_locks() {
    use std::{cell::Cell, rc::Rc, thread};
    struct LocalHost {
        calls: Rc<Cell<usize>>,
        owner: thread::ThreadId,
    }
    impl ReadHost for LocalHost {
        fn get(&mut self, _: &Key) -> Result<Option<Value>, String> {
            assert_eq!(thread::current().id(), self.owner);
            self.calls.set(self.calls.get() + 1);
            Ok(Some(json!(42)))
        }
        fn scan(&mut self, _: &str, _: Option<&str>, _: Option<&str>) -> Result<Vec<(String, Value)>, String> {
            unreachable!()
        }
    }
    let mut engine = Engine::new().unwrap();
    let id = DeploymentId::new("local").unwrap();
    engine.register(id.clone(), "export default ctx => ctx.db.get('p','1');".into(), Limits::default()).unwrap();
    let calls = Rc::new(Cell::new(0));
    let host = LocalHost { calls: calls.clone(), owner: thread::current().id() };
    let result = engine.execute(&id, invocation(), Box::new(host), &Cancellation::default()).unwrap();
    assert_eq!(value(&result), json!(42));
    assert_eq!(calls.get(), 1);
}

#[test]
fn storage_incompatible_results_fail_only_the_invocation() {
    for expression in ["Array.from({length:130}).reduce(v => [v], null)", r"'\ud800'"] {
        let mut engine = deployment(
            &format!("if(args.fail) {{ ctx.db.put('profiles','p',{{}}); return {expression}; }} return 42;"),
            Limits::default(),
        );
        let mut fail = invocation();
        fail.arguments = json!({"fail":true}).into();
        assert!(engine.execute(fail, Box::new(Snapshot), &Cancellation::default()).is_err());
        let result = call(&mut engine).unwrap();
        assert_eq!(value(&result), json!(42));
        assert!(result.writes.is_empty());
    }
}

#[test]
fn console_falls_back_to_strings_for_bigints_and_cycles() {
    let execution = run("const cycle = {}; cycle.self = cycle; console.log(10n, cycle); return 42;").unwrap();
    assert_eq!(value(&execution), json!(42));
    assert_eq!(execution.logs.len(), 1);
    assert_eq!(execution.logs[0].message, "10 [object Object]");
}

#[test]
fn fixed_web_apis_preserve_data_and_use_bounded_deterministic_capabilities() {
    let source = r"
        const encoded = new TextEncoder().encode('héllo 🌍');
        const url = new URL('../room?q=a+b&q=c', 'https://example.com/game/start');
        url.searchParams.append('x', 'a&b');
        const original = { map: new Map([['a', new Set([1,2])]]), bytes: encoded, date:new Date(123) };
        original.self = original;
        const copy = structuredClone(original);
        const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode('abc'));
        console.info('hello', {value:42});
        return {
          text:new TextDecoder().decode(encoded), url:url.href,
          params:Array.from(url.searchParams), base64:btoa(atob('YWJj')),
          cycle:copy.self===copy, set:Array.from(copy.map.get('a')), date:+copy.date,
          independent:copy.bytes !== encoded && copy.bytes.buffer !== encoded.buffer,
          hash:Array.from(new Uint8Array(digest), b=>b.toString(16).padStart(2,'0')).join(''),
          uuid:crypto.randomUUID(), random:Array.from(crypto.getRandomValues(new Uint16Array(4)))
        };
    ";
    let first = run(source).unwrap();
    let second = run(source).unwrap();
    let value = value(&first);
    assert_eq!(first.value, second.value);
    assert_eq!(value["text"], "héllo 🌍");
    assert_eq!(value["url"], "https://example.com/room?q=a+b&q=c&x=a%26b");
    assert_eq!(value["base64"], "YWJj");
    assert_eq!(value["cycle"], true);
    assert_eq!(value["independent"], true);
    assert_eq!(value["set"], json!([1, 2]));
    assert_eq!(value["date"], 123);
    assert_eq!(value["hash"], "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(first.logs.len(), 1);
    assert_eq!(first.logs[0].message, "hello {\"value\":42}");
    assert!(run("for(let i=0;i<33;i++) console.log('x'); return 1;").is_err());
    assert!(run("return crypto.getRandomValues(new Float32Array(1));").is_err());
    assert!(run("return import('ext:core/mod.js');").is_err());
    assert!(run("return import('ext:deno_web/02_timers.js');").is_err());
    assert!(run("return structuredClone({f(){}});").is_err());
    for expression in ["crypto.randomUUID()", "crypto.getRandomValues(new Uint8Array(0))", "console.log('x')"] {
        assert!(
            Deployment::new(
                "web-init".into(),
                format!("const x={expression}; export default () => 1;"),
                Limits::default()
            )
            .is_err()
        );
    }
}

#[test]
fn text_encoding_and_cloning_share_the_aggregate_buffer_budget() {
    for allocation in
        ["new TextEncoder().encode('x'.repeat(1024*1024))", "structuredClone(new Uint8Array(2*1024*1024))"]
    {
        let mut engine = deployment(
            &format!(
                "if(args.fail) {{ globalThis.buffers=[]; for(let i=0;i<32;i++) buffers.push({allocation}); }} return 42;"
            ),
            Limits::default(),
        );
        let mut input = invocation();
        input.arguments = json!({"fail":true}).into();
        assert!(matches!(engine.execute(input, Box::new(Snapshot), &Cancellation::default()), Err(Error::Heap)));
        assert_eq!(value(&call(&mut engine).unwrap()), json!(42));
    }
}

#[test]
fn structured_clone_ignores_host_object_brands_without_aborting() {
    let execution =
        run(r#"return structuredClone({ [Symbol.for("Deno.core.hostObject")]() { return { type: "missing" }; } });"#)
            .unwrap();
    assert_eq!(value(&execution), json!({}));
}

#[test]
fn structured_clone_reads_built_ins_by_brand_despite_modified_prototypes() {
    let execution = run(r#"
        Object.defineProperty(Array.prototype, "0", { get: () => "changed", set() {} });
        const map = Object.setPrototypeOf(new Map([["k", 42]]), null);
        const bytes = new Uint8Array([1, 2, 3, 4]);
        const copy = structuredClone({ map, view: new DataView(bytes.buffer, 1, 2), [Symbol("meta")]: 1 });
        const detached = new Uint8Array(4);
        detached.buffer.transfer();
        const detachedLater = (View) => {
          const buffer = new ArrayBuffer(8);
          const view = new View(buffer, 4, 1);
          return { buffer, get view() { buffer.transfer(); return view; } };
        };
        const errors = [detached, [1].values(), new Error("x"), detachedLater(Int32Array), detachedLater(DataView)]
          .map((value) => {
            try { structuredClone(value); } catch (e) { return e.name; }
          });
        const array = structuredClone(Object.setPrototypeOf([1, , 3], null));
        const views = structuredClone([new Uint8Array(bytes.buffer, 0, 2), new Uint16Array(bytes.buffer, 2, 1)]);
        const keyed = Object.defineProperty({
          get a() {
            Object.defineProperty(this, "b", { enumerable: false });
            Object.defineProperty(this, "c", { enumerable: true });
            return 1;
          },
          b: 2,
        }, "c", { value: 3, enumerable: false, configurable: true });
        return {
          map: Map.prototype.get.call(copy.map, "k"),
          view: copy.view.getUint16(0),
          symbols: Object.getOwnPropertySymbols(copy).length,
          errors,
          shared: views[0].buffer === views[1].buffer && views[0].buffer !== bytes.buffer,
          array: [Object.getPrototypeOf(array) === Array.prototype, array.length, Object.keys(array)],
          keys: Object.keys(structuredClone(keyed)),
        };
    "#)
    .unwrap();
    assert_eq!(
        value(&execution),
        json!({"map": 42, "view": 0x0203, "symbols": 0, "errors": vec!["DataCloneError"; 5], "shared": true, "array": [true, 3, ["0", "2"]], "keys": ["a", "b"]})
    );
}

#[test]
fn url_parse_survives_constructors_and_setters_that_parse_urls() {
    let execution = run(r#"
        class Nested extends URL { constructor(...args) { super(...args); new URL("HTTP://nested/"); } }
        const subclass = Nested.parse("HTTP://a/x");
        const brand = Object.getOwnPropertySymbols(new URL("http://a/"))[0];
        let nested = false;
        Object.defineProperty(URL.prototype, brand, {
          set(value) {
            Object.defineProperty(this, brand, { value });
            if (nested) return;
            nested = true;
            new URL("HTTP://nested/");
            nested = false;
          },
        });
        const Native = TypeError;
        globalThis.TypeError = function () { return {}; };
        let missing;
        try { URL.parse(); } catch (error) { missing = error instanceof Native; }
        return [subclass.href, subclass instanceof Nested, URL.parse("HTTP://b/").href, URL.parse("c", "HTTP://b/x/y").href, URL.parse("nope"), missing];
    "#)
    .unwrap();
    assert_eq!(value(&execution), json!(["http://a/x", false, "http://b/", "http://b/x/c", null, true]));
}

#[test]
fn stacks_are_strings_that_ignore_prepare_stack_trace() {
    let execution = run(r#"
        Error.prepareStackTrace = (_, frames) => frames;
        for (const index of [0, 1, 2]) Object.defineProperty(Array.prototype, index, { get() { throw 1; }, set() {} });
        return new Error("boom").stack;
    "#)
    .unwrap();
    let stack = value(&execution);
    assert!(
        stack.as_str().unwrap().starts_with("Error: boom\n    at default (chunk:deployment/build-a:4:16)"),
        "{stack}"
    );
    let Err(Error::JavaScript(thrown)) = run("Error.prepareStackTrace = () => 'custom'; throw new TypeError('boom');")
    else {
        panic!("expected a JavaScript error");
    };
    assert!(thrown.starts_with("TypeError: boom\n    at default (chunk:deployment/build-a:1:"), "{thrown}");
}

#[test]
fn imports_at_runtime_reject_without_aborting() {
    let execution = run("try { await import(import.meta.url); } catch (error) { return error.message; }").unwrap();
    assert_eq!(value(&execution), json!("Runtime imports are unavailable"));
    let source = r"
        import(import.meta.url).catch(() => {});
        await 0;
        Error.stackTraceLimit = 0;
        throw Object.assign(new Error('x'), { message: 42 });
        export default () => 1;
    ";
    assert!(matches!(Deployment::new("build-a".into(), source.into(), Limits::default()), Err(Error::JavaScript(_))));
}

#[test]
fn thrown_values_cannot_abort_or_stall_error_reporting() {
    let limits = Limits { execution: Duration::from_millis(200), ..Limits::default() };
    let values = [
        "Object.assign(new Error('keys'), { [Symbol.for('errorAdditionalPropertyKeys')]: new Array(2 ** 32 - 1) })",
        "Object.defineProperty(new Error('stalled'), 'message', { get() { for (;;); } })",
        "new Proxy({}, { get() { for (;;); } })",
    ];
    for thrown in values {
        for failure in [
            format!("throw {thrown};"),
            format!("queueMicrotask(() => {{ throw {thrown}; }});"),
            format!("Promise.reject({thrown});"),
        ] {
            let mut engine = deployment(&format!("if (args.fail) {{ {failure} await 0; }} return 42;"), limits);
            let mut fail = invocation();
            fail.arguments = json!({"fail": true}).into();
            let result = engine.execute(fail, Box::new(Snapshot), &Cancellation::default());
            assert!(matches!(result, Err(Error::JavaScript(_))), "{failure}: {result:?}");
            assert_eq!(value(&call(&mut engine).unwrap()), json!(42), "{failure}");
            let source = format!("{failure} export default () => 1;");
            let result = Deployment::new("build-a".into(), source, limits).map(|_| ());
            assert!(matches!(result, Err(Error::JavaScript(_))), "top-level {failure}: {result:?}");
        }
    }
    let Err(Error::JavaScript(thrown)) = run(&format!("throw {};", values[0])) else {
        panic!("expected a JavaScript error");
    };
    assert!(thrown.starts_with("Error: keys\n    at default (chunk:deployment/build-a:1:"), "{thrown}");
}

#[test]
fn termination_survives_error_prototypes_that_poison_conversion() {
    let poison = r"
        const keys = Symbol.for('errorAdditionalPropertyKeys');
        Error.prototype[keys] = new Array(2 ** 32 - 1);
        Error.prototype.cause = Object.assign(new Error('cause'), { [keys]: new Array(2 ** 32 - 1) });
        Object.defineProperty(Error.prototype, 'name', { get() { for (;;); } });
    ";
    let time = Limits { execution: Duration::from_millis(200), ..Limits::default() };
    let heap = Limits { execution: Duration::from_secs(5), heap_bytes: 16 * 1024 * 1024 };
    for (body, limits, expected) in [
        ("for (;;);", time, Error::Deadline),
        ("for (;;) await 0;", time, Error::Deadline),
        ("const a = []; for (;;) a.push(new Array(10000).fill('x'));", heap, Error::Heap),
    ] {
        let kind = |result: Result<(), Error>| std::mem::discriminant(&result.unwrap_err());
        let expected = std::mem::discriminant(&expected);
        let result = call(&mut deployment(&format!("{poison} {body}"), limits)).map(|_| ());
        assert_eq!(kind(result), expected, "{body}");
        let source = format!("{poison} {body} export default () => 1;");
        let result = Deployment::new("build-a".into(), source, limits).map(|_| ());
        assert_eq!(kind(result), expected, "top-level {body}");
    }
}

#[test]
fn failed_invocation_leaves_no_rejection_for_the_next_call() {
    let mut engine = deployment(
        r#"if (args.fail) { Promise.reject(new Error("leftover")); throw new Error("primary"); } return 42;"#,
        Limits::default(),
    );
    let mut fail = invocation();
    fail.arguments = json!({"fail": true}).into();
    let Err(Error::JavaScript(message)) = engine.execute(fail, Box::new(Snapshot), &Cancellation::default()) else {
        panic!("expected a JavaScript error");
    };
    assert!(message.starts_with("Error: primary"), "{message}");
    let mut pass = invocation();
    pass.arguments = json!({"fail": false}).into();
    let result = engine.execute(pass, Box::new(Snapshot), &Cancellation::default());
    assert_eq!(value(&result.unwrap()), json!(42));

    let mut engine = deployment(
        r#"
        globalThis.calls = (globalThis.calls ?? 0) + 1;
        if (args.fail) {
            queueMicrotask(() => { Promise.reject(new Error("leftover")); throw new Error("primary"); });
        }
        return calls;
        "#,
        Limits::default(),
    );
    let mut fail = invocation();
    fail.arguments = json!({"fail": true}).into();
    let Err(Error::JavaScript(message)) = engine.execute(fail, Box::new(Snapshot), &Cancellation::default()) else {
        panic!("expected a JavaScript error");
    };
    assert!(message.starts_with("Error: primary"), "{message}");
    for expected in [2, 3] {
        let mut pass = invocation();
        pass.arguments = json!({"fail": false}).into();
        let result = engine.execute(pass, Box::new(Snapshot), &Cancellation::default());
        assert_eq!(value(&result.unwrap()), json!(expected));
    }
}

#[test]
fn error_reports_are_bounded_before_formatting() {
    let started = std::time::Instant::now();
    let Err(Error::JavaScript(message)) = run(r#"
        throw new Error("€".repeat(4 * 1024 * 1024));
    "#) else {
        panic!("expected a JavaScript error");
    };
    let bound = 64 * 1024 + "… (truncated)".len();
    assert!(message.len() <= bound && message.capacity() <= bound, "{} {}", message.len(), message.capacity());
    assert!(message.starts_with("Error: €€€") && message.ends_with("… (truncated)"), "{}", &message[..20]);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
}

#[test]
fn reading_stack_in_a_function_that_hits_its_deadline_stays_bounded() {
    let limits = Limits { execution: Duration::from_millis(200), ..Limits::default() };
    let mut engine = deployment(
        r"
        if (args.fail) {
            const error = Object.defineProperty(new Error('x'), 'message', { get() { for (;;); } });
            error.stack;
            for (;;);
        }
        return 42;
        ",
        limits,
    );
    let mut fail = invocation();
    fail.arguments = json!({"fail": true}).into();
    let started = std::time::Instant::now();
    let result = engine.execute(fail, Box::new(Snapshot), &Cancellation::default());
    assert!(matches!(result, Err(Error::Deadline)), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    let mut pass = invocation();
    pass.arguments = json!({"fail": false}).into();
    let result = engine.execute(pass, Box::new(Snapshot), &Cancellation::default());
    assert_eq!(value(&result.unwrap()), json!(42));
}
