use std::{collections::BTreeSet, fs, path::Path};

use super::{SUPPORT_NAMES, type_name};
use crate::codegen::{GenerationTarget, generate};

/// The capitalized identifiers `source` declares as types, and those it uses unqualified. Strings, imports and comments
/// are skipped.
fn identifiers(source: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut declared, mut used) = (BTreeSet::new(), BTreeSet::new());
    for line in
        source.lines().filter(|line| !["import ", "package ", "//", "/*"].iter().any(|skip| line.starts_with(skip)))
    {
        let code: String = line.replace("\\\\", "").replace("\\\"", "").split('"').step_by(2).collect();
        let (mut previous, mut qualified) = ("", false);
        let mut rest = code.as_str();
        while let Some(start) = rest.find(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            qualified |= rest[..start].ends_with('.');
            let word = &rest[start..];
            let word = &word[..word.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(word.len())];
            if word.starts_with(|c: char| c.is_ascii_uppercase()) {
                if ["class", "enum", "interface", "record"].contains(&previous) {
                    declared.insert(word.to_owned());
                } else if !qualified {
                    used.insert(word.to_owned());
                }
            }
            (previous, qualified) = (word, false);
            rest = &rest[start + word.len()..];
        }
    }
    (declared, used)
}

#[test]
fn generated_types_cannot_shadow_the_names_generated_code_uses() {
    let root = tempfile::tempdir().unwrap();
    let contract = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../jvm/backend-api/src/test/resources/contract.json");
    generate(&contract, root.path(), GenerationTarget::Kotlin { package: "example" }).unwrap();
    for file in [
        "java/example/BackendTypes.java",
        "java/example/SessionConfigs.java",
        "java/example/SessionMethods.java",
        "java-client/example/BackendClient.java",
        "java-session/duels/example/DuelsSessionProviders.java",
        "kotlin/example/CoroutineBackendClient.kt",
    ] {
        let (declared, used) = identifiers(&fs::read_to_string(root.path().join(file)).unwrap());
        assert!(!declared.is_empty() && !used.is_empty(), "{file}");
        for name in used.difference(&declared) {
            // Constants and type parameters are all capitals. A trailing underscore marks a name already renamed.
            if name.contains(|c: char| c.is_ascii_lowercase()) && !name.ends_with('_') {
                assert!(SUPPORT_NAMES.contains(&name.as_str()), "{file} uses {name}, which SUPPORT_NAMES lacks");
            }
        }
    }
    assert_eq!(type_name("override", &[]), "Override_");
}
