use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    fs, io,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    str::FromStr,
};

use chunk_contract::{DomainScope, domain_path};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ExportDefaultDeclarationKind, Expression, ObjectExpression, ObjectPropertyKind, PropertyKey,
    PropertyKind, Statement,
};
use oxc_parser::Parser;
use oxc_span::SourceType;

use super::{
    AppMetadata, Inventory, RuntimeRequirements,
    assets::{self, Pack, Root, World},
    children, invalid, require_file, valid_id,
};

pub(crate) struct Module {
    pub path: PathBuf,
    pub namespace: String,
    pub scope: String,
    pub app: bool,
    pub hooks: Vec<String>,
    pub commands: Vec<String>,
    pub destinations: BTreeMap<String, Destination>,
}

#[derive(serde::Serialize)]
pub(crate) struct Destination {
    pub implementation: String,
    pub key: String,
    pub machine_profile: Option<String>,
}

/// Parses every `app.ts` and `scope.ts` under `apps/`. The root scope is always present.
pub(crate) fn discover(root: &Path, require_sources: bool) -> io::Result<Inventory> {
    let mut inventory =
        Inventory { scopes: BTreeMap::from([(String::new(), DomainScope { parent: None })]), ..Inventory::default() };
    collect(root, &root.join("apps"), "", &mut inventory, 0, require_sources)?;
    inventory.apps.sort_by(|left, right| left.id.cmp(&right.id));
    let mut ids = BTreeSet::new();
    for app in &inventory.apps {
        if !ids.insert(app.id.to_ascii_lowercase()) {
            return Err(invalid(&root.join(&app.directory), "app IDs must be unique and must not differ only by case"));
        }
    }
    Ok(inventory)
}

fn collect(
    root: &Path,
    directory: &Path,
    relative: &str,
    inventory: &mut Inventory,
    depth: usize,
    require_sources: bool,
) -> io::Result<()> {
    if depth > 32 {
        return Err(invalid(directory, "app nesting limit"));
    }
    let scope_path = directory.join("scope.ts");
    let app_path = directory.join("app.ts");
    let has_scope = fs::symlink_metadata(&scope_path).is_ok();
    let has_app = fs::symlink_metadata(&app_path).is_ok();
    if has_app && relative.is_empty() {
        return Err(invalid(&app_path, "app.ts requires an app subdirectory"));
    }
    if has_scope || has_app {
        register_scope(directory, relative, inventory)?;
    }
    if has_scope {
        let assets = Root { directory: &root.join("assets"), prefix: "assets", require_sources };
        let declaration = parse(&scope_path, false, &assets)?;
        if !declaration.packs.is_empty() {
            inventory.packs.insert(relative.into(), declaration.packs);
        }
        inventory.modules.push(Module {
            path: scope_path,
            namespace: if relative.is_empty() { "scopes".into() } else { format!("scopes/{relative}") },
            scope: relative.into(),
            app: false,
            hooks: declaration.hooks,
            commands: declaration.commands,
            destinations: declaration.destinations,
        });
    }
    if has_app {
        let prefix = format!("apps/{relative}/assets");
        let assets = Root { directory: &directory.join("assets"), prefix: &prefix, require_sources };
        let declaration = parse(&app_path, true, &assets)?;
        let id = declaration.id.ok_or_else(|| invalid(&app_path, "app.ts requires an explicit literal id"))?;
        let blood = fs::symlink_metadata(directory.join("package.blood")).is_ok();
        let gradle = directory.join("build.gradle.kts");
        if !blood {
            require_file(&gradle)?;
        } else if fs::symlink_metadata(&gradle).is_ok() {
            return Err(invalid(directory, "an app has either a build.gradle.kts or a package.blood, not both"));
        }
        inventory.modules.push(Module {
            path: app_path,
            namespace: format!("apps/{id}/app"),
            scope: relative.into(),
            app: true,
            hooks: declaration.hooks,
            commands: declaration.commands,
            destinations: declaration.destinations,
        });
        inventory.apps.push(AppMetadata {
            id,
            directory: format!("apps/{relative}"),
            gradle_project: (!blood).then(|| format!(":apps:{}", relative.replace('/', ":"))),
            domain: relative.into(),
            runtime: declaration.runtime,
            sessions: declaration.sessions,
            worlds: declaration.worlds,
            packs: declaration.packs,
        });
    }
    for child in children(directory, "app", |name| {
        ["node_modules", "_generated", "build", "src", "server"].contains(&name) || name.starts_with('.')
    })?
    .into_iter()
    .filter(|child| child.kind.is_dir())
    {
        let relative = if relative.is_empty() { child.name } else { format!("{relative}/{}", child.name) };
        collect(root, &child.path, &relative, inventory, depth + 1, require_sources)?;
    }
    Ok(())
}

fn register_scope(directory: &Path, relative: &str, inventory: &mut Inventory) -> io::Result<()> {
    if !domain_path(relative) {
        return Err(invalid(directory, "invalid static scope path"));
    }
    let mut current = String::new();
    for segment in relative.split('/').filter(|segment| !segment.is_empty()) {
        let ancestor = current.clone();
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(segment);
        if inventory.scopes.keys().any(|path| path != &current && path.eq_ignore_ascii_case(&current)) {
            return Err(invalid(directory, "case-colliding static scope path"));
        }
        inventory.scopes.entry(current.clone()).or_insert_with(|| DomainScope { parent: Some(ancestor) });
    }
    if inventory.scopes.len() > 256 {
        return Err(invalid(directory, "too many scopes"));
    }
    Ok(())
}

struct Declaration {
    id: Option<String>,
    runtime: RuntimeRequirements,
    sessions: BTreeMap<String, RuntimeRequirements>,
    hooks: Vec<String>,
    commands: Vec<String>,
    destinations: BTreeMap<String, Destination>,
    worlds: BTreeMap<String, World>,
    packs: BTreeMap<String, Pack>,
}

fn parse(path: &Path, app: bool, root: &Root<'_>) -> io::Result<Declaration> {
    require_file(path)?;
    let bytes = crate::read_limited(path, 65_536).map_err(|error| invalid(path, error))?;
    let source = std::str::from_utf8(&bytes).map_err(|error| invalid(path, error))?;
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::ts()).parse();
    if let Some(error) = parsed.diagnostics.first() {
        return Err(invalid(path, error));
    }
    let expected = if app { "defineApp" } else { "defineScope" };
    let call = parsed
        .program
        .body
        .iter()
        .find_map(|statement| match statement {
            Statement::ExportDefaultDeclaration(declaration) => match &declaration.declaration {
                ExportDefaultDeclarationKind::CallExpression(call) => Some(call),
                _ => None,
            },
            _ => None,
        })
        .ok_or_else(|| invalid(path, format!("requires export default {expected}({{...}})")))?;
    if !matches!(&call.callee, Expression::Identifier(identifier) if identifier.name == expected)
        || call.arguments.len() != 1
    {
        return Err(invalid(path, format!("requires export default {expected}({{...}})")));
    }
    let Argument::ObjectExpression(object) = &call.arguments[0] else {
        return Err(invalid(path, "declaration must be an object literal"));
    };
    let fields = properties(path, object)?;
    let allowed = if app {
        &["id", "runtime", "implementations", "destinations", "worlds", "packs", "hooks", "commands"][..]
    } else {
        &["packs", "hooks", "commands"][..]
    };
    if let Some(name) = fields.keys().find(|name| !allowed.contains(name)) {
        return Err(invalid(path, format!("unsupported {expected} field {name:?}")));
    }
    let id = fields.get("id").map(|value| literal_string(path, value)).transpose()?;
    if id.as_ref().is_some_and(|id| !valid_id(id)) {
        return Err(invalid(path, "app id must be an ASCII identifier of at most 128 characters"));
    }
    let runtime = fields.get("runtime").map(|value| runtime_requirements(path, value)).transpose()?.unwrap_or_default();
    let sessions =
        fields.get("implementations").map(|value| implementations(path, value)).transpose()?.unwrap_or_default();
    let destinations = destinations(path, fields.get("destinations").copied(), &sessions)?;
    let worlds = fields.get("worlds").map(|value| assets::worlds(path, value, root)).transpose()?.unwrap_or_default();
    let packs = fields.get("packs").map(|value| assets::packs(path, value, root)).transpose()?.unwrap_or_default();
    Ok(Declaration {
        id,
        runtime,
        sessions,
        destinations,
        worlds,
        packs,
        hooks: descriptor_names(path, fields.get("hooks").copied())?,
        commands: descriptor_names(path, fields.get("commands").copied())?,
    })
}

/// An app's `implementations`: at least one, each a valid ID unique regardless of case, at most 128.
fn implementations(path: &Path, expression: &Expression<'_>) -> io::Result<BTreeMap<String, RuntimeRequirements>> {
    let mut sessions = BTreeMap::new();
    for (name, value) in object_fields(path, expression)? {
        if !valid_id(name)
            || sessions.len() >= 128
            || sessions.keys().any(|existing: &String| existing.eq_ignore_ascii_case(name))
        {
            return Err(invalid(path, "implementations requires at most 128 valid implementation IDs"));
        }
        let fields = object_fields(path, value)?;
        if fields.keys().any(|name| !["runtime", "config", "reconnect"].contains(name)) {
            return Err(invalid(path, "unsupported implementation field"));
        }
        let mut requirements =
            fields.get("runtime").map(|value| runtime_requirements(path, value)).transpose()?.unwrap_or_default();
        requirements.reconnect =
            fields.get("reconnect").map(|value| literal_boolean(path, "reconnect", value)).transpose()?;
        sessions.insert(name.into(), requirements);
    }
    if sessions.is_empty() {
        return Err(invalid(path, "implementations must declare at least one implementation"));
    }
    Ok(sessions)
}

fn destinations(
    path: &Path,
    expression: Option<&Expression<'_>>,
    sessions: &BTreeMap<String, RuntimeRequirements>,
) -> io::Result<BTreeMap<String, Destination>> {
    let mut destinations = BTreeMap::new();
    if let Some(value) = expression {
        for (name, value) in object_fields(path, value)? {
            if !valid_id(name) {
                return Err(invalid(path, "destination keys must be ASCII identifiers"));
            }
            let options = object_fields(path, value)?;
            if options.keys().any(|key| {
                !["implementation", "key", "machineProfile", "maxPlayers", "config", "overflow", "emptyTimeoutSeconds"]
                    .contains(key)
            }) {
                return Err(invalid(path, "unsupported destination option"));
            }
            let implementation = options
                .get("implementation")
                .map(|value| literal_string(path, value))
                .transpose()?
                .ok_or_else(|| invalid(path, "destination requires a literal implementation"))?;
            if !(sessions.contains_key(&implementation) || sessions.is_empty() && implementation == "default") {
                return Err(invalid(path, "destination references an undeclared implementation"));
            }
            let key = options
                .get("key")
                .map(|value| literal_string(path, value))
                .transpose()?
                .ok_or_else(|| invalid(path, "destination requires a literal key"))?;
            let machine_profile = options.get("machineProfile").map(|value| literal_string(path, value)).transpose()?;
            destinations.insert(name.into(), Destination { implementation, key, machine_profile });
        }
    }
    Ok(destinations)
}

fn descriptor_names(path: &Path, expression: Option<&Expression<'_>>) -> io::Result<Vec<String>> {
    let Some(expression) = expression else {
        return Ok(Vec::new());
    };
    object_fields(path, expression)?
        .into_keys()
        .map(|name| {
            if !valid_id(name) {
                return Err(invalid(path, "hook and command keys must be ASCII identifiers"));
            }
            Ok(name.into())
        })
        .collect()
}

fn runtime_requirements(path: &Path, expression: &Expression<'_>) -> io::Result<RuntimeRequirements> {
    let mut runtime = RuntimeRequirements::default();
    for (name, value) in object_fields(path, expression)? {
        match name {
            "machineProfile" => runtime.machine_profile = Some(literal_string(path, value)?),
            "maxPlayers" => runtime.capacity = Some(literal_integer(path, name, value, 1..=128)?),
            "warm" => runtime.warm = Some(literal_integer(path, name, value, 0..=256)?),
            "oneSession" => runtime.one_session = Some(literal_boolean(path, name, value)?),
            _ => return Err(invalid(path, format!("unsupported runtime field {name:?}"))),
        }
    }
    Ok(runtime)
}

fn literal_integer<T: FromStr + PartialOrd + Display>(
    path: &Path,
    name: &str,
    expression: &Expression<'_>,
    range: RangeInclusive<T>,
) -> io::Result<T> {
    let Expression::NumericLiteral(number) = expression else {
        return Err(invalid(path, format!("{name} must be a literal integer")));
    };
    number.raw.as_ref().and_then(|raw| raw.parse().ok()).filter(|value| range.contains(value)).ok_or_else(|| {
        invalid(path, format!("{name} must be a decimal integer between {} and {}", range.start(), range.end()))
    })
}

fn literal_boolean(path: &Path, name: &str, expression: &Expression<'_>) -> io::Result<bool> {
    match expression {
        Expression::BooleanLiteral(value) => Ok(value.value),
        _ => Err(invalid(path, format!("{name} must be a literal boolean"))),
    }
}

pub(super) fn literal_string(path: &Path, expression: &Expression<'_>) -> io::Result<String> {
    match expression {
        Expression::StringLiteral(value) => Ok(value.value.to_string()),
        _ => Err(invalid(path, "metadata must use literal strings")),
    }
}

pub(super) fn object_fields<'a>(
    path: &Path,
    expression: &'a Expression<'a>,
) -> io::Result<BTreeMap<&'a str, &'a Expression<'a>>> {
    Ok(object_entries(path, expression)?.into_iter().collect())
}

/// An object literal's properties in declaration order.
pub(super) fn object_entries<'a>(
    path: &Path,
    expression: &'a Expression<'a>,
) -> io::Result<Vec<(&'a str, &'a Expression<'a>)>> {
    let Expression::ObjectExpression(object) = expression else {
        return Err(invalid(path, "metadata and descriptor maps must be object literals"));
    };
    entries(path, object)
}

fn properties<'a>(path: &Path, object: &'a ObjectExpression<'a>) -> io::Result<BTreeMap<&'a str, &'a Expression<'a>>> {
    Ok(entries(path, object)?.into_iter().collect())
}

fn entries<'a>(path: &Path, object: &'a ObjectExpression<'a>) -> io::Result<Vec<(&'a str, &'a Expression<'a>)>> {
    let mut fields = Vec::new();
    let mut names = BTreeSet::new();
    for property in &object.properties {
        let ObjectPropertyKind::ObjectProperty(property) = property else {
            return Err(invalid(path, "spreads are unsupported in statically discovered declarations"));
        };
        if property.computed || property.method || property.kind != PropertyKind::Init {
            return Err(invalid(path, "declaration keys must be static properties"));
        }
        let name = match &property.key {
            PropertyKey::StaticIdentifier(identifier) => identifier.name.as_str(),
            PropertyKey::StringLiteral(value) => value.value.as_str(),
            _ => return Err(invalid(path, "declaration keys must be literal names")),
        };
        if !names.insert(name) {
            return Err(invalid(path, format!("duplicate declaration key {name:?}")));
        }
        fields.push((name, &property.value));
    }
    Ok(fields)
}
