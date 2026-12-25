use std::{fmt::Write, io, path::Path};

use super::{error, sources::Source};
use crate::project::AppMetadata;
use crate::quote;

struct Descriptor {
    kind: &'static str,
    sdk: Option<&'static str>,
    export: Option<fn(name: &str, value: &str, binding: &str) -> String>,
    app: Option<fn(value: &str, app: &AppMetadata) -> String>,
    metadata: Vec<String>,
}

/// Function, session method, destination and app configuration descriptors collected from entry exports.
pub(super) struct Descriptors {
    functions: Descriptor,
    methods: Descriptor,
    destinations: Descriptor,
    configurations: Descriptor,
}

/// Joined metadata entries for each descriptor kind.
pub(super) struct Metadata {
    pub functions: String,
    pub methods: String,
    pub destinations: String,
    pub configurations: String,
}

impl Descriptors {
    fn each(&self) -> [&Descriptor; 4] {
        [&self.functions, &self.methods, &self.destinations, &self.configurations]
    }

    fn each_mut(&mut self) -> [&mut Descriptor; 4] {
        [&mut self.functions, &mut self.methods, &mut self.destinations, &mut self.configurations]
    }

    pub(super) fn new(sdk: &Path, source: &mut String) -> io::Result<Self> {
        let descriptor = |kind, sdk, export, app| Descriptor { kind, sdk, export, app, metadata: Vec::new() };
        let descriptors = Self {
            functions: descriptor(
                "Function",
                Some("functions.ts"),
                Some(|name, value, binding| {
                    format!("...(isFunction({value}) ? [[{name}, {{...{value}.contract, export:{binding}}}]] : [])")
                }),
                None,
            ),
            methods: descriptor(
                "SessionMethod",
                Some("sessions.ts"),
                Some(|_, value, _| format!("...(isSessionMethod({value}) ? [{value}.contract] : [])")),
                None,
            ),
            destinations: descriptor(
                "Destination",
                None,
                None,
                Some(|value, app| {
                    let defaults = serde_json::json!({
                        "machineProfile": app.runtime.machine_profile,
                        "maxPlayers": app.runtime.capacity,
                    });
                    format!("...appDestinations({value},{defaults})")
                }),
            ),
            configurations: descriptor(
                "Configuration",
                None,
                None,
                Some(|value, _| format!("...appConfigurations({value})")),
            ),
        };
        for descriptor in descriptors.each() {
            if let Some(module) = descriptor.sdk {
                writeln!(
                    source,
                    "import {{ is{} }} from {};",
                    descriptor.kind,
                    quote(sdk.join(module).to_string_lossy())
                )
                .map_err(error)?;
            }
        }
        Ok(descriptors)
    }

    pub(super) fn add_app(&mut self, value: &str, app: &AppMetadata) {
        for descriptor in self.each_mut() {
            if let Some(entry) = descriptor.app {
                descriptor.metadata.push(entry(value, app));
            }
        }
    }

    pub(super) fn add_export(&mut self, entry: &Source<'_>, exported: &str, value: &str, binding: &str) {
        let name = quote(format!("{}/{exported}", entry.namespace));
        for descriptor in self.each_mut() {
            if let Some(export) = descriptor.export {
                descriptor.metadata.push(export(&name, value, &quote(binding)));
            }
        }
    }

    pub(super) fn metadata(self) -> Metadata {
        let join = |descriptor: Descriptor| descriptor.metadata.join(",");
        Metadata {
            functions: join(self.functions),
            methods: join(self.methods),
            destinations: join(self.destinations),
            configurations: join(self.configurations),
        }
    }
}
