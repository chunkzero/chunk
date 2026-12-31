use super::*;
use serde_json::{Value, json};

#[test]
fn actions_compile_and_block_on_their_effects() {
    let project = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    fs::create_dir_all(project.path().join("server/schema")).unwrap();
    fs::write(
        project.path().join("server/schema/index.ts"),
        "import {defineSchema} from '#chunk/schema'; export default defineSchema({});",
    )
    .unwrap();
    fs::write(project.path().join("server/tasks.ts"), "import {action,v} from '#chunk'; export const work=action({args:{},returns:v.string(),handler:(ctx)=>{ ctx.sleep(1); return ctx.invocationId; }});").unwrap();
    compile(project.path(), output.path()).unwrap();
    let contract: BackendMetadata =
        serde_json::from_slice(&fs::read(output.path().join("contract.json")).unwrap()).unwrap();
    let function = &contract.functions["shared/tasks/work"];
    assert_eq!(function.kind, chunk_contract::FunctionKind::Action);
    let slept = std::sync::Arc::new(std::sync::Mutex::new(None));
    let record = slept.clone();
    let result = guest::invoke(output.path(), &function.export, &json!({}), move |op, request| match op {
        "invocation" => Some(json!("accepted-id")),
        "sleep" => {
            *record.lock().unwrap() = Some(request);
            Some(Value::Null)
        }
        _ => None,
    });
    assert_eq!(result.unwrap(), "accepted-id");
    assert_eq!(*slept.lock().unwrap(), Some(json!({"milliseconds": 1})));
}

/// Builds a project whose only backend file is `functions`, returning the build's error.
fn build_error(functions: &str) -> String {
    let project = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    fs::create_dir_all(project.path().join("server/schema")).unwrap();
    fs::write(
        project.path().join("server/schema/index.ts"),
        "import {defineSchema} from '#chunk/schema'; export default defineSchema({});",
    )
    .unwrap();
    fs::write(project.path().join("server/functions.ts"), functions).unwrap();
    compile(project.path(), output.path()).unwrap_err().to_string()
}

#[test]
fn top_level_code_runs_once_in_the_build_and_every_call_starts_from_there() {
    let project = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    fs::create_dir_all(project.path().join("server/schema")).unwrap();
    fs::write(
        project.path().join("server/schema/index.ts"),
        "import {defineSchema} from '#chunk/schema'; export default defineSchema({});",
    )
    .unwrap();
    fs::write(
        project.path().join("server/functions.ts"),
        "import {query,v} from '#chunk'; const seen=new Map([['started', 1]]); console.log('starting'); \
         export const count=query({args:{},returns:v.integer(),handler:()=>{ \
           const next=(seen.get('started') ?? 0)+1; seen.set('started', next); return next; }});",
    )
    .unwrap();
    compile(project.path(), output.path()).unwrap();
    let contract: BackendMetadata =
        serde_json::from_slice(&fs::read(output.path().join("contract.json")).unwrap()).unwrap();
    let export = &contract.functions["shared/functions/count"].export;
    for _ in 0..2 {
        let result = guest::invoke(output.path(), export, &json!({}), |op, _| {
            assert_ne!(op, "log", "top-level code ran again");
            None
        });
        assert_eq!(result.unwrap(), 2);
    }
    let built = fs::read(output.path().join("backend.wasm")).unwrap();
    for cached in [true, false] {
        if !cached {
            fs::remove_file(project.path().join(".chunk/scriptc/backend/initialized")).unwrap();
        }
        compile(project.path(), output.path()).unwrap();
        assert!(fs::read(output.path().join("backend.wasm")).unwrap() == built, "a rebuild changed the module");
    }
}

#[test]
fn top_level_randomness_fails_the_build() {
    let error = build_error(
        "import {query,v} from '#chunk'; const salt=Math.random(); \
         export const salted=query({args:{},returns:v.number(),handler:()=>salt});",
    );
    assert!(error.contains("Top-level code can't use randomness; use it inside a handler"), "{error}");
}

#[test]
fn top_level_logging_past_an_invocations_budget_fails_the_build() {
    let error = build_error(
        "import {query,v} from '#chunk'; for (let line=0; line<33; line++) console.log('line', line); \
         export const quiet=query({args:{},returns:v.null(),handler:()=>null});",
    );
    assert!(error.contains("Invocation log limit exceeded"), "{error}");
}

#[test]
fn a_top_level_message_past_an_invocations_limit_fails_the_build() {
    let error = build_error(
        "import {query,v} from '#chunk'; try { console.log('x'.repeat(3 * 1024 * 1024)); } catch {} \
         export const quiet=query({args:{},returns:v.null(),handler:()=>null});",
    );
    assert!(error.contains("exceeded the call's byte limit"), "{error}");
}

#[test]
fn scheduled_internal_actions_compile_from_a_fresh_project_without_generated_references() {
    let project = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    fs::create_dir_all(project.path().join("server/schema")).unwrap();
    fs::write(
        project.path().join("server/schema/index.ts"),
        "import {defineSchema} from '#chunk/schema'; export default defineSchema({});",
    )
    .unwrap();
    fs::write(project.path().join("server/tasks.ts"),r"import {internalAction,mutation,v} from '#chunk';
        const args=v.object({name:v.string()});
        const reference={path:'shared/tasks/work',kind:'action' as const,arguments:args,result:v.null()};
        export const work=internalAction({args,returns:v.null(),handler:()=>null});
        export const enqueue=mutation({args:{at:v.integer()},returns:v.string(),handler:({scheduler},{at})=>scheduler.runAt(at,reference,{name:'alice'})});").unwrap();
    compile(project.path(), output.path()).unwrap();
    let contract: BackendMetadata =
        serde_json::from_slice(&fs::read(output.path().join("contract.json")).unwrap()).unwrap();
    let scheduled = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = scheduled.clone();
    let export = &contract.functions["shared/tasks/enqueue"].export;
    let result = guest::invoke(output.path(), export, &json!({"at":10}), move |op, request| {
        (op == "schedule").then(|| {
            record.lock().unwrap().push(request);
            json!("schedule-0")
        })
    });
    assert_eq!(result.unwrap(), "schedule-0");
    assert_eq!(
        *scheduled.lock().unwrap(),
        [json!({"kind":"run_at","at":10,"function":"shared/tasks/work","arguments":{"name":"alice"}})]
    );
}

#[test]
fn compilation_diagnostics_identify_invalid_schema_and_deployment() {
    let project = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    fs::create_dir_all(project.path().join("server/schema")).unwrap();
    let schema = project.path().join("server/schema/index.ts");
    fs::write(&schema, "import {defineTable,v} from '#chunk/schema'; export default defineTable({name:v.string()});")
        .unwrap();
    let error = compile(project.path(), output.path()).unwrap_err().to_string();
    assert!(
        error.contains("server/schema/index.ts must default-export a schema created with defineSchema()"),
        "{error}"
    );
    fs::write(&schema, "import {defineSchema} from '#chunk/schema'; export default defineSchema({});").unwrap();
    fs::write(
        project.path().join("server/invalid-name.ts"),
        "import {query,v} from '#chunk'; export const value=query({args:{},returns:v.null(),handler:()=>null});",
    )
    .unwrap();
    let error = compile(project.path(), output.path()).unwrap_err().to_string();
    assert!(error.contains("invalid function path"), "{error}");
    assert!(error.contains(&project.path().canonicalize().unwrap().display().to_string()), "{error}");
    assert!(!error.contains('\u{1b}'), "{error}");
}

#[test]
fn clean_typescript_compilation_produces_deterministic_executable_contracts() {
    let project = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    fs::create_dir_all(project.path().join("server/schema")).unwrap();
    fs::create_dir_all(project.path().join("apps/duels/server")).unwrap();
    fs::write(
        project.path().join("apps/duels/app.ts"),
        "import {defineApp} from '#chunk'; export default defineApp({id:'duels'});",
    )
    .unwrap();
    fs::write(project.path().join("apps/duels/build.gradle.kts"), "").unwrap();
    fs::write(project.path().join("server/schema/index.ts"), "import {defineSchema,defineTable,v} from '#chunk/schema'; export default defineSchema({profiles:defineTable({player:v.player(),nick:v.string()}).index('by_player',['player'])});").unwrap();
    fs::write(project.path().join("apps/duels/server/match.ts"), "import {query,internalMutation,v} from '#chunk'; export function helper(n:number){return n+1} export const score=query({args:{value:v.integer()},returns:v.integer(),handler:(_,a)=>helper(a.value)}); export const hidden=internalMutation({args:{},returns:v.null(),handler:()=>null});").unwrap();
    for directory in [".chunk/generated", "server/.chunk/build", "apps/duels/server/.chunk/sdk", "server/_generated"] {
        fs::create_dir_all(project.path().join(directory)).unwrap();
        fs::write(project.path().join(directory).join("ignored.ts"), "invalid TypeScript").unwrap();
    }
    crate::migrations::create(
        crate::migrations::pending(project.path()).unwrap(),
        "init",
        &crate::migrations::Renames::new(),
    )
    .unwrap();
    fs::write(project.path().join("server/schema/index.ts"), "import {defineSchema,defineTable,v} from '#chunk/schema'; export default defineSchema({profiles:defineTable({player:v.player(),name:v.string()}).index('by_player',['player'])});").unwrap();
    let renames = [("profiles".into(), [("nick".into(), "name".into())].into())].into();
    crate::migrations::create(crate::migrations::pending(project.path()).unwrap(), "rename_nick", &renames).unwrap();
    compile(project.path(), output.path()).unwrap();
    assert_eq!(fs::read_dir(output.path()).unwrap().count(), 2);
    check_editor(project.path());
    fs::create_dir_all(project.path().join("apps/unregistered/server")).unwrap();
    fs::write(project.path().join("apps/unregistered/server/ignored.ts"), "invalid TypeScript").unwrap();
    let contract = fs::read(output.path().join("contract.json")).unwrap();
    let decoded: BackendMetadata = serde_json::from_slice(&contract).unwrap();
    assert_eq!(decoded.functions.len(), 2);
    assert_eq!(decoded.tables["profiles"].indexes["by_player"], ["player"]);
    let module = fs::read(output.path().join("backend.wasm")).unwrap();
    let score = &decoded.functions["apps/duels/match/score"].export;
    assert_eq!(guest::invoke(output.path(), score, &json!({"value":2}), |_, _| None).unwrap(), 3);
    let source_map = fs::read(project.path().join(".chunk/scriptc/backend/bundle.js.map")).unwrap();
    assert!(String::from_utf8_lossy(&source_map).contains("\"server/migrations/0002_rename_nick.ts\""));
    fs::remove_file(project.path().join(".chunk/generated/index.ts")).unwrap();
    fs::write(project.path().join(".chunk/sdk/functions.ts"), "stale SDK").unwrap();
    compile(project.path(), output.path()).unwrap();
    assert_eq!(contract, fs::read(output.path().join("contract.json")).unwrap());
    assert_eq!(module, fs::read(output.path().join("backend.wasm")).unwrap());
    let checkout = tempfile::tempdir().unwrap();
    for file in [
        "server/schema/index.ts",
        "apps/duels/server/match.ts",
        "apps/duels/app.ts",
        "apps/duels/build.gradle.kts",
        "server/migrations/0002_rename_nick.ts",
        "server/migrations/meta/journal.json",
        "server/migrations/meta/0001.snapshot.json",
        "server/migrations/meta/0002.snapshot.json",
    ] {
        let destination = checkout.path().join(file);
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::copy(project.path().join(file), destination).unwrap();
    }
    let rebuilt = checkout.path().join(".chunk/build");
    compile(checkout.path(), &rebuilt).unwrap();
    assert_eq!(contract, fs::read(rebuilt.join("contract.json")).unwrap());
    assert_eq!(module, fs::read(rebuilt.join("backend.wasm")).unwrap());
    fs::write(project.path().join("server/bad.ts"), "// @ts-ignore\nimport 'node:fs'; export const value=1;").unwrap();
    assert!(compile(project.path(), output.path()).is_err());
}

#[test]
fn generated_helpers_infer_the_live_schema_and_resolve_package_imports() {
    let project = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    fs::create_dir_all(project.path().join("server/schema")).unwrap();
    fs::create_dir_all(project.path().join("apps/duels/server")).unwrap();
    fs::write(
        project.path().join("apps/duels/app.ts"),
        "import {defineApp} from '#chunk'; export default defineApp({id:'duels'});",
    )
    .unwrap();
    fs::write(project.path().join("apps/duels/build.gradle.kts"), "").unwrap();
    let schema = project.path().join("server/schema/index.ts");
    let schema_source = "import {defineSchema,defineTable,v} from '#chunk/schema'; export default defineSchema({profiles:defineTable({wins:v.integer(),note:v.optional(v.string())}).index('by_wins',['wins']),matches:defineTable({score:v.integer()}).index('by_score',['score'])});";
    fs::write(&schema, schema_source).unwrap();
    fs::write(project.path().join("server/helpers.ts"), include_str!("helper-types.ts")).unwrap();
    fs::write(
        project.path().join("package.json"),
        r##"{"type":"module","imports":{"#helpers":"./server/helpers.ts"}}"##,
    )
    .unwrap();
    fs::write(project.path().join("apps/duels/server/profile.ts"), "import {query,v} from '#chunk'; import {getProfile} from '#helpers'; export const read=query({args:{id:v.id('profiles')},returns:v.integer(),handler:(ctx,{id})=>getProfile(ctx,id)?.wins??0});").unwrap();
    compile(project.path(), output.path()).unwrap();
    check_editor(project.path());
    let contract: BackendMetadata =
        serde_json::from_slice(&fs::read(output.path().join("contract.json")).unwrap()).unwrap();
    assert_eq!(contract.functions.len(), 5);
    assert_eq!(contract.functions["shared/helpers/internalWins"].visibility, chunk_contract::Visibility::Internal);

    let generated = project.path().join(".chunk/generated/index.ts");
    let timestamp = fs::metadata(&generated).unwrap().modified().unwrap();
    fs::write(&schema, schema_source.replace("wins:v.integer()", "wins:v.integer(),added:v.string()")).unwrap();
    fs::write(
        project.path().join("server/new-field.ts"),
        "import type {Doc} from '#chunk'; export const added=(doc:Doc<'profiles'>):string=>doc.added;",
    )
    .unwrap();
    let inventory = crate::project::load(project.path()).unwrap();
    let files = sources::discover(project.path(), &inventory).unwrap();
    let files: Vec<_> = files.iter().map(|file| file.path.as_path()).collect();
    // No generation between schema edits: TypeScript follows typeof schema.tables.
    let error = typecheck::check(&files, &generated, output.path()).unwrap_err().to_string();
    assert!(error.contains("added") && error.contains("missing"), "{error}");
    fs::write(
        project.path().join("server/helpers.ts"),
        include_str!("helper-types.ts").replace("{ wins: 1 }", "{ wins: 1, added: 'new' }"),
    )
    .unwrap();
    typecheck::check(&files, &generated, output.path()).unwrap();
    assert_eq!(fs::metadata(generated).unwrap().modified().unwrap(), timestamp);
}

#[test]
fn session_contracts_compile_from_authored_refs_before_jvm_outputs_exist() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::create_dir_all(root.join("server/schema")).unwrap();
    fs::create_dir_all(root.join("apps/duels/server")).unwrap();
    fs::write(
        root.join("apps/duels/app.ts"),
        "import {defineApp} from '#chunk'; export default defineApp({id:'duels'});",
    )
    .unwrap();
    fs::write(root.join("apps/duels/build.gradle.kts"), "").unwrap();
    fs::write(
        root.join("server/schema/index.ts"),
        "import {defineSchema} from '#chunk/schema'; export default defineSchema({});",
    )
    .unwrap();
    fs::write(root.join("apps/duels/server/methods.ts"), "import {sessionMethod,v} from '#chunk'; export const forfeit=sessionMethod({app:'duels',session:'default',name:'forfeit',args:{player:v.player()},returns:v.boolean()});").unwrap();
    fs::write(root.join("server/consumer.ts"), "import {forfeit} from '../apps/duels/server/methods.ts'; import type {SessionMethodReference,PlayerId} from '#chunk'; const reference:SessionMethodReference<{player:PlayerId},boolean>=forfeit; export function methodName(){return reference.name;}").unwrap();
    let output = root.join(".chunk/build/backend");
    compile(root, &output).unwrap();
    let contract: BackendMetadata = serde_json::from_slice(&fs::read(output.join("contract.json")).unwrap()).unwrap();
    assert!(contract.functions.is_empty());
    let methods = contract.contracts.session_methods.unwrap();
    assert_eq!(methods.methods.len(), 1);
    assert_eq!(methods.methods[0].app, "duels");
    crate::generate(
        &output.join("contract.json"),
        &root.join(".chunk/generated/jvm"),
        crate::GenerationTarget::Java { package: "example.generated" },
    )
    .unwrap();
    let source =
        fs::read_to_string(root.join(".chunk/generated/jvm/java/example/generated/SessionMethods.java")).unwrap();
    assert!(source.contains("Boolean forfeit(SessionMethods.Duels.Default.Forfeit.Args args)"), "{source}");
    check_editor(root);
    fs::write(root.join("server/invalid.ts"), "import {forfeit} from '../apps/duels/server/methods.ts'; import type {SessionMethodReference} from '#chunk'; const reference:SessionMethodReference<{player:number},boolean>=forfeit; export function value(){return reference.name;}").unwrap();
    assert!(compile(root, &output).unwrap_err().to_string().contains("number"));
}

fn check_editor(project: &Path) {
    let result = std::process::Command::new(typecheck::executable().unwrap())
        .args(["--pretty", "false", "--project"])
        .arg(project.join("tsconfig.json"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

mod authoring;

/// Compiles a project whose backend is `files`, by path under `server/`, into `output`.
fn compile_files(files: &[(&str, &str)], output: &Path) -> io::Result<()> {
    let project = tempfile::tempdir().unwrap();
    let schema = ("schema/index.ts", "import {defineSchema} from '#chunk/schema'; export default defineSchema({});");
    for (name, source) in files.iter().chain([&schema]) {
        let path = project.path().join("server").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    compile(project.path(), output)
}

#[test]
fn crons_compile_into_scheduled_actions() {
    let output = tempfile::tempdir().unwrap();
    let crons = "import {cron,defineCrons} from '#chunk'; import {shared} from './more.ts'; export default defineCrons({ \
                 ...shared, often: cron.every({minutes:5}, (ctx) => ctx.sleep(7)), \
                 nightly: cron.daily({hour:4}, () => { throw new Error('nightly broke'); }) });";
    let more = "import {cron} from '#chunk'; export const shared = { weekly: cron('0 0 * * 1', () => {}) };";
    compile_files(&[("crons.ts", crons), ("more.ts", more)], output.path()).unwrap();
    let contract: BackendMetadata =
        serde_json::from_slice(&fs::read(output.path().join("contract.json")).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&contract.contracts.crons).unwrap(),
        json!({"weekly":{"expression":"0 0 * * 1"},"often":{"minutes":5},"nightly":{"expression":"0 4 * * *"}})
    );
    let run = |name: &str| {
        let export = &contract.functions[&chunk_contract::cron_function(name)].export;
        guest::invoke(output.path(), export, &json!({}), |op, request| match op {
            "invocation" => Some(json!("job")),
            "sleep" => {
                assert_eq!(request, json!({"milliseconds": 7}));
                Some(Value::Null)
            }
            _ => None,
        })
    };
    assert_eq!(run("often").unwrap(), Value::Null);
    assert!(format!("{:?}", run("nightly").unwrap_err()).contains("nightly broke"));
}

#[test]
fn misplaced_and_invalid_crons_fail_the_build() {
    let output = tempfile::tempdir().unwrap();
    let error = |name: &str, body: &str| {
        let source = format!("import {{cron,defineCrons}} from '#chunk'; {body}");
        compile_files(&[(name, &source)], output.path()).unwrap_err().to_string()
    };
    for (name, body, expected) in [
        (
            "crons.ts",
            "export default defineCrons({ bad: cron('0 0 30 2 *', () => {}) });",
            "cron expression never runs",
        ),
        ("crons.ts", "export const job = cron('0 0 * * *', () => {});", "must default-export defineCrons"),
        ("jobs.ts", "export default defineCrons({});", "defineCrons belongs in server/crons.ts: shared/jobs"),
    ] {
        let error = error(name, body);
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn http_routes_compile_into_actions_that_answer_requests() {
    let output = tempfile::tempdir().unwrap();
    let source = "import {defineHttp,hmacSha256,http,timingSafeEqual,v} from '#chunk'; export default defineHttp({ \
        find: http.get('/players/:id/items', { args: {id:v.integer(), kind:v.optional(v.string())}, returns: v.string(), \
            handler: (ctx, {id, kind}) => `${(ctx.caller as {kind: string}).kind} ${id + 1} ${kind}` }), \
        add: http.post('/items', { args: {count:v.integer()}, returns: v.object({count:v.integer()}), \
            handler: (ctx, {count}) => count === 0 ? ctx.respond(204) : {count} }), \
        hook: http.post('/hook', { handler: (ctx) => { \
            const signature = hmacSha256('key', ctx.request.body); \
            if (!timingSafeEqual(signature, ctx.request.headers['x-signature'])) return ctx.respond(401); \
            return ctx.respond(200, (ctx.request.json() as {text: string}).text, {'X-Seen': ctx.request.query.q}); } }) });";
    compile_files(&[("http.ts", source)], output.path()).unwrap();
    let contract: BackendMetadata =
        serde_json::from_slice(&fs::read(output.path().join("contract.json")).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&contract.contracts.http).unwrap(),
        json!({"find":{"method":"GET","path":"/players/:id/items"},"add":{"method":"POST","path":"/items"},
            "hook":{"method":"POST","path":"/hook"}})
    );
    let pairs = |pairs: &[(&str, &str)]| -> Value {
        pairs.iter().map(|(name, value)| json!({"name": name, "value": value})).collect()
    };
    let run = |name: &str, params: &[(&str, &str)], query: &[(&str, &str)], signature: &str, body: &str| {
        let export = &contract.functions[&chunk_contract::http_function(name)].export;
        let request = json!({"method": "", "path": "", "params": pairs(params), "query": pairs(query),
            "headers": pairs(&[("x-signature", signature)]), "body": body});
        let answer = guest::invoke(output.path(), export, &request, |op, _| match op {
            "invocation" => Some(json!("request")),
            "caller" => Some(json!({"kind": "http"})),
            _ => None,
        });
        let answer = answer.unwrap();
        (answer["status"].as_u64().unwrap(), answer["headers"].clone(), answer["body"].as_str().unwrap().to_owned())
    };
    let typed = pairs(&[("content-type", "application/json")]);
    let find = |id: &str, query: &[(&str, &str)]| run("find", &[("id", id)], query, "", "");
    assert_eq!(find("4", &[("other", "x")]), (200, typed.clone(), r#""http 5 undefined""#.into()));
    assert_eq!(find("4", &[("kind", "7")]).2, r#""http 5 7""#);
    let invalid = |field: &str| (400, typed.clone(), format!(r#"{{"error":"Invalid value for field: {field}"}}"#));
    assert_eq!(find("four", &[]), invalid("id"));

    let add = |body: &str| run("add", &[], &[], "", body);
    assert_eq!(add(r#"{"count":2}"#), (200, typed.clone(), r#"{"count":2}"#.into()));
    assert_eq!(add(r#"{"count":0}"#), (204, json!([]), String::new()));
    assert_eq!(add(r#"{"count":"2"}"#), invalid("count"));
    for (body, error) in [
        ("", "Missing field: count"),
        (r#"{"count":1,"x":1}"#, "Unknown field: x"),
        ("[]", "The request body must be a JSON object"),
        ("{", "The request body must be JSON"),
    ] {
        assert_eq!(add(body), (400, typed.clone(), json!({"error": error}).to_string()));
    }

    // From `printf '{"text":"hi"}' | openssl dgst -sha256 -hmac key`.
    let signature = "4991614ca6c44269ceb8b70b29c9f2f01e282054edd8c25ef406431d3cb6e36c";
    let seen = pairs(&[("content-type", "text/plain; charset=utf-8"), ("x-seen", "y")]);
    assert_eq!(run("hook", &[], &[("q", "y")], signature, r#"{"text":"hi"}"#), (200, seen, "hi".into()));
    assert_eq!(run("hook", &[], &[], signature, r#"{"text":"ho"}"#), (401, json!([]), String::new()));
}

#[test]
fn misplaced_and_invalid_http_routes_fail_the_build() {
    let output = tempfile::tempdir().unwrap();
    for (name, body, expected) in [
        (
            "http.ts",
            "export const route = http.get('/', {handler: ctx => ctx.respond(200)});",
            "must default-export defineHttp",
        ),
        ("routes.ts", "export default defineHttp({});", "defineHttp belongs in server/http.ts: shared/routes"),
        (
            "http.ts",
            "export default defineHttp({ a: http.get('/x/:a', {handler: ctx => ctx.respond(200)}), \
                b: http.get('/x/:b', {handler: ctx => ctx.respond(200)}) });",
            "HTTP routes a and b both answer GET /x/:b",
        ),
        (
            "http.ts",
            "export default defineHttp({ a: http.get('/', {args: {list: v.array(v.string())}, returns: v.null(), \
                handler: () => null}) });",
            "can't read list from its URL",
        ),
    ] {
        let source = format!("import {{defineHttp,http,v}} from '#chunk'; {body}");
        let error = compile_files(&[(name, &source)], output.path()).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
}
