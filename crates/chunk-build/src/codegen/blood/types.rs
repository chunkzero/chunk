//! Blood types for the contract's schemas, which `std.Json` reads and writes as core does.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    io,
};

use chunk_contract::{Field, Schema};

use super::{
    DERIVE, collision, literal,
    names::{escape, quote, snake, type_name},
};

#[derive(Default)]
pub struct Types {
    /// In the order they were needed.
    pub declarations: Vec<(String, String)>,
    names: BTreeSet<String>,
}

impl Types {
    /// The type for `schema`, which is called `name` if it needs a declaration.
    pub fn of(&mut self, schema: &Schema, name: &str) -> io::Result<String> {
        Ok(match schema {
            Schema::Boolean => "bool".into(),
            Schema::Number => "f64".into(),
            Schema::Integer => "i64".into(),
            Schema::String | Schema::Id { .. } | Schema::Player | Schema::Session => "str".into(),
            Schema::Null => "std.json.Value".into(),
            Schema::Literal { value } => match value.as_str() {
                Some(value) => self.choice(&[value], name, "std.json.Value")?,
                None => "std.json.Value".into(),
            },
            Schema::Enum { values } => {
                self.choice(&values.iter().map(String::as_str).collect::<Vec<_>>(), name, "str")?
            }
            Schema::Nullable { value } => format!("Option<{}>", self.of(value, name)?),
            Schema::Array { items } => format!("Vec<{}>", self.of(items, &format!("{name}Item"))?),
            Schema::Object { fields } => {
                self.reserve(name)?;
                let mut source = format!("\n{DERIVE}pub struct {name} {{\n");
                for (attribute, field) in self.fields(fields, name)? {
                    let _ = writeln!(source, "    {attribute}pub {field}");
                }
                self.declare(name, source + "}\n")
            }
            Schema::Union { variants } => {
                self.reserve(name)?;
                let mut source = format!("\n{DERIVE}@std.Json(tag: \"type\")\npub enum {name} {{\n");
                let mut names = BTreeSet::new();
                for (tag, schema) in variants {
                    let variant = type_name(tag);
                    if !names.insert(variant.clone()) {
                        return Err(collision(tag, &variant));
                    }
                    let _ = write!(source, "    @std.Json(rename: {}) {variant}", literal(tag)?);
                    if let Schema::Object { fields } = schema
                        && !fields.is_empty()
                    {
                        let fields = self.fields(fields, &format!("{name}{variant}"))?;
                        let fields: Vec<_> = fields.into_iter().map(|(a, field)| a + &field).collect();
                        let _ = write!(source, " {{ {} }}", fields.join(", "));
                    }
                    source.push('\n');
                }
                self.declare(name, source + "}\n")
            }
        })
    }

    /// Keeps a schema's type from being called this.
    pub fn reserve(&mut self, name: &str) -> io::Result<()> {
        if self.names.insert(name.into()) { Ok(()) } else { Err(collision(name, name)) }
    }

    /// `ty` as it is called from another namespace.
    pub fn qualified(&self, ty: &str, namespace: &str) -> String {
        let start = ty.rfind('<').map_or(0, |at| at + 1);
        let end = ty.find('>').unwrap_or(ty.len());
        if self.names.contains(&ty[start..end]) {
            format!("{}{namespace}{}", &ty[..start], &ty[start..])
        } else {
            ty.into()
        }
    }

    fn declare(&mut self, name: &str, source: String) -> String {
        self.declarations.push((name.into(), source));
        name.into()
    }

    /// An enum of strings, or `otherwise` if they don't make distinct names.
    fn choice(&mut self, values: &[&str], name: &str, otherwise: &str) -> io::Result<String> {
        let variants: BTreeMap<_, _> =
            values.iter().filter_map(|value| Some((type_name(value), quote(value)?))).collect();
        if variants.len() != values.len() {
            return Ok(otherwise.into());
        }
        self.reserve(name)?;
        let mut source = "\n@derive(std.Json, Copy, Eq)\n".to_owned();
        let _ = writeln!(source, "pub enum {name} {{");
        for (variant, value) in variants {
            let _ = writeln!(source, "    @std.Json(rename: {value}) {variant}");
        }
        Ok(self.declare(name, source + "}\n"))
    }

    /// Each field's attribute and declaration.
    fn fields(&mut self, fields: &BTreeMap<String, Field>, owner: &str) -> io::Result<Vec<(String, String)>> {
        let mut names = BTreeSet::new();
        let mut declared = Vec::new();
        for (raw, field) in fields {
            let name = snake(raw);
            if !names.insert(name.clone()) {
                return Err(collision(raw, &name));
            }
            let ty = self.of(&field.schema, &format!("{owner}{}", type_name(raw)))?;
            let mut attributes = Vec::new();
            if name != *raw {
                attributes.push(format!("rename: {}", literal(raw)?));
            }
            if field.optional {
                attributes.push("omit_empty".into());
            }
            let attribute =
                if attributes.is_empty() { String::new() } else { format!("@std.Json({}) ", attributes.join(", ")) };
            let ty = if field.optional { format!("Option<{ty}>") } else { ty };
            declared.push((attribute, format!("{}: {ty}", escape(&name))));
        }
        Ok(declared)
    }
}
