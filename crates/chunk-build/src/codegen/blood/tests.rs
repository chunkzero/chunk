use std::{collections::BTreeMap, path::Path};

use serde_json::json;

fn contract(change: impl FnOnce(&mut serde_json::Value)) -> crate::BackendMetadata {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../jvm/backend-api/src/test/resources/contract.json");
    let mut contract = serde_json::from_slice(&std::fs::read(fixture).unwrap()).unwrap();
    change(&mut contract);
    serde_json::from_value(contract).unwrap()
}

#[test]
fn bindings_follow_the_contract_and_escape_what_blood_reserves() {
    let apps = BTreeMap::from([("duels", vec!["default".into(), "ranked".into()])]);
    let files = super::sources(&contract(|_| ()), &apps).unwrap();
    if let Some(out) = std::env::var_os("BLOOD_BINDINGS") {
        for (name, source) in &files {
            std::fs::write(Path::new(&out).join(name), source).unwrap();
        }
    }
    let contains =
        |file: &str, text: &str| assert!(files[file].contains(text), "{file} lacks {text}:\n{}", files[file]);
    contains("shared.profile.blood", "namespace backend.shared.profile\n");
    contains(
        "shared.profile.blood",
        "pub fn record(session: chunk.Session, player: Option<bloodyhell.EntityId>, args: RecordArgs) -> chunk.CallId",
    );
    contains("shared.profile.blood", "@std.Json(omit_empty) pub note: Option<str>");
    contains("shared.profile.blood", "@std.Json(rename: \"waiting\") Waiting { reason: str }");
    contains("shared.names.blood", "pub fn class(");
    contains("shared.names.blood", "pub fn watch_class(");
    assert!(!files["shared.profile.blood"].contains("watch_record"), "only queries are watched");
    contains(
        "backend.blood",
        "SharedProfileRecord { result: Result<backend.shared.profile.RecordResult, chunk.Failure> }",
    );
    contains("backend.blood", "SameSameRead { result: Result<(), chunk.Failure> }");
    contains("apps.lobby.destinations.blood", "pub const MAIN: chunk.Destination");
    contains("apps.duels.blood", "    Default { config: DefaultConfig }\n    Ranked\n");
    assert!(files.values().all(|source| !source.contains("hidden")));
}

#[test]
fn an_apps_game_has_to_implement_the_session_methods_of_its_implementations() {
    let method = |session: &str, name: &str, arguments, result| json!({"app": "duels", "session": session, "name": name, "arguments": arguments, "result": result});
    let contract = contract(|contract| {
        let text = json!({"type": "object", "fields": {"text": {"schema": {"type": "string"}, "optional": false}}});
        let none = json!({"type": "object", "fields": {}});
        contract["session_methods"] = json!({"version": 1, "methods": [
            method("default", "sayAll", text, json!({"type": "boolean"})),
            method("ranked", "sayAll", none, json!({"type": "null"})),
        ]});
    });
    let apps = BTreeMap::from([("duels", vec!["default".into(), "ranked".into()]), ("lobby", vec!["default".into()])]);
    let files = super::sources(&contract, &apps).unwrap();
    let duels = &files["apps.duels.blood"];
    for text in [
        "pub trait DefaultMethods {\n",
        "fn say_all(mut g: Self, mut s: bloodyhell.Server, player: bloodyhell.EntityId, args: DefaultSayAllArgs) -> bool;",
        "pub trait RankedMethods {\n",
        "fn say_all(mut g: Self, mut s: bloodyhell.Server, player: bloodyhell.EntityId);",
        "pub fn call_method<G: DefaultMethods + RankedMethods>(",
        "\"ranked/sayAll\" => ",
    ] {
        assert!(duels.contains(text), "{text} is missing:\n{duels}");
    }
    assert!(files["apps.lobby.blood"].contains("pub fn call_method<G>("));
}

#[test]
fn names_that_become_the_same_are_refused() {
    let contract = contract(|contract| {
        contract["functions"]["shared/profile/re-ad"] = json!({
            "kind": "query", "visibility": "public", "export": "again",
            "arguments": {"type": "null"}, "result": {"type": "null"}
        });
        contract["functions"]["shared/profile/reAd"] = contract["functions"]["shared/profile/re-ad"].clone();
    });
    let error = super::sources(&contract, &BTreeMap::new()).unwrap_err();
    assert!(error.to_string().contains("backend.shared.profile.re_ad collides"), "{error}");
}
