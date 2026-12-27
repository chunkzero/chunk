use proc_macro2::{Literal, TokenStream};
use quote::quote;
use serde_json::Value;

use super::{PacketSpec, Result, ident, string, tagged};

pub(super) fn fields(
    spec: &PacketSpec,
    fields: &[Value],
    path: &str,
    parent: &str,
    definitions: &mut TokenStream,
) -> Result<TokenStream> {
    let mut output = TokenStream::new();
    let mut names = std::collections::HashSet::new();
    for (index, field) in fields.iter().enumerate() {
        if field.as_object().is_none_or(|field| field.len() != 2) {
            return Err(format!("unsupported container field {field}").into());
        }
        let source = string(&field["name"])?;
        let path = if path.is_empty() { source.into() } else { format!("{path}.{source}") };
        let rename = spec.fields.iter().find(|field| field.path == path).and_then(|field| field.rename);
        let name = field_name(rename.unwrap_or(source))?;
        if !names.insert(name.clone()) {
            return Err(format!("duplicate field name {name}").into());
        }
        let ty = wire_type(spec, &path, &field["type"], &format!("{parent}{}", pascal_case(&name)), definitions)
            .map_err(|error| format!("{path}: {error}"))?;
        if consumes_remainder(&field["type"]) && index + 1 != fields.len() {
            return Err(format!("{path}: restBuffer must be the last field").into());
        }
        let name = ident(&name)?;
        output.extend(quote! { pub #name: #ty, });
    }
    Ok(output)
}

/// The `Eq` derive, for a type without floats.
pub(super) fn eq(contains_float: bool) -> Option<TokenStream> {
    (!contains_float).then(|| quote! { Eq, })
}

pub(super) fn contains_float(schema: &Value) -> bool {
    match schema[0].as_str() {
        Some("option") => contains_float(&schema[1]),
        Some("container") => {
            schema[1].as_array().is_some_and(|fields| fields.iter().any(|field| contains_float(&field["type"])))
        }
        Some("array" | "mapper") => contains_float(&schema[1]["type"]),
        _ => schema == "f32" || schema == "f64",
    }
}

fn consumes_remainder(schema: &Value) -> bool {
    match schema[0].as_str() {
        Some("option") => consumes_remainder(&schema[1]),
        Some("container") => {
            schema[1].as_array().is_some_and(|fields| fields.iter().any(|field| consumes_remainder(&field["type"])))
        }
        Some("array") => consumes_remainder(&schema[1]["type"]),
        _ => schema == "restBuffer",
    }
}

fn limit(spec: &PacketSpec, path: &str) -> Result<Literal> {
    spec.fields
        .iter()
        .find(|field| field.path == path)
        .and_then(|field| field.limit)
        .map(Literal::usize_unsuffixed)
        .ok_or_else(|| "missing limit".into())
}

fn wire_type(
    spec: &PacketSpec,
    path: &str,
    schema: &Value,
    name: &str,
    definitions: &mut TokenStream,
) -> Result<TokenStream> {
    if let Some(primitive) = schema.as_str() {
        return Ok(match primitive {
            "varint" => quote! { VarInt },
            "u8" | "i8" | "u16" | "i32" | "u32" | "i64" | "f32" | "f64" | "bool" => {
                let primitive = ident(primitive)?;
                quote! { #primitive }
            }
            "MovementFlags" => quote! { u8 },
            "PositionUpdateRelatives" => quote! { u32 },
            "UUID" => quote! { Uuid },
            "ByteArray" => {
                let limit = limit(spec, path)?;
                quote! { ByteArray<#limit> }
            }
            "string" => {
                let limit = limit(spec, path)?;
                quote! { McString<#limit> }
            }
            "restBuffer" => {
                let limit = limit(spec, path)?;
                quote! { RemainingBytes<#limit> }
            }
            other => return Err(format!("unsupported wire type {other}").into()),
        });
    }
    let parts = schema.as_array().filter(|parts| parts.len() == 2).ok_or("expected a two-part schema type")?;
    let tag = string(&parts[0])?;
    let args = &parts[1];
    match tag {
        "buffer" if args.as_object().is_some_and(|args| args.len() == 1) && args["countType"] == "varint" => {
            let limit = limit(spec, path)?;
            Ok(quote! { ByteArray<#limit> })
        }
        "buffer" if args.as_object().is_some_and(|args| args.len() == 1) && args["count"].is_u64() => {
            let count = Literal::usize_unsuffixed(usize::try_from(args["count"].as_u64().ok_or("invalid count")?)?);
            Ok(quote! { [u8; #count] })
        }
        "option" => {
            let value = wire_type(spec, path, args, name, definitions)?;
            Ok(quote! { Option<#value> })
        }
        "array" if args.as_object().is_some_and(|args| args.len() == 2) && args["countType"] == "varint" => {
            let count = limit(spec, path)?;
            if consumes_remainder(&args["type"]) {
                return Err("restBuffer cannot be an array element".into());
            }
            let element_path = if args["type"][0] == "container" { path.into() } else { format!("{path}[]") };
            let element = wire_type(spec, &element_path, &args["type"], &format!("{name}Entry"), definitions)?;
            Ok(quote! { BoundedArray<#element, #count> })
        }
        "container" => {
            let body = fields(spec, args.as_array().ok_or("expected container fields")?, path, name, definitions)?;
            let eq = eq(contains_float(schema));
            let name = ident(name)?;
            definitions.extend(quote! {
                #[derive(Debug, Clone, PartialEq, #eq Encode, Decode)]
                pub struct #name { #body }
            });
            Ok(quote! { #name })
        }
        "mapper" => mapper(schema, name, definitions),
        _ => Err(format!("unsupported schema shape {schema}").into()),
    }
}

fn mapper(schema: &Value, name: &str, definitions: &mut TokenStream) -> Result<TokenStream> {
    let args = tagged(schema, "mapper")?;
    let byte = match args["type"].as_str() {
        Some("varint") => false,
        Some("u8") => true,
        _ => return Err("unsupported enum wire type".into()),
    };
    if args.as_object().is_none_or(|args| args.len() != 2) {
        return Err("unsupported enum mapper".into());
    }
    let mappings = args["mappings"].as_object().filter(|entries| !entries.is_empty()).ok_or("missing enum mappings")?;
    let mut variants = Vec::new();
    let mut values = Vec::new();
    let mut names = std::collections::HashSet::new();
    let mut ids = std::collections::HashSet::new();
    for (id, label) in mappings {
        let id: i32 = id.parse()?;
        if byte {
            u8::try_from(id)?;
        }
        let variant = pascal_case(&field_name(string(label)?)?);
        let variant = ident(&variant)?;
        if !names.insert(variant.clone()) || !ids.insert(id) {
            return Err("duplicate enum variant or ID".into());
        }
        variants.push(variant);
        values.push(Literal::i32_unsuffixed(id));
    }
    let encoded = quote! { match self { #(Self::#variants => #values,)* } };
    let (encoded, decoded) = if byte {
        (quote! { (#encoded as u8) }, quote! { i32::from(u8::decode(input)?) })
    } else {
        (quote! { VarInt(#encoded) }, quote! { VarInt::decode(input)?.0 })
    };
    let name = ident(name)?;
    definitions.extend(quote! {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum #name { #(#variants,)* }
        impl Encode for #name {
            fn encode(&self, output: &mut Vec<u8>) -> ::chunk_protocol::Result<()> {
                #encoded.encode(output)
            }
        }
        impl Decode for #name {
            fn decode(input: &mut &[u8]) -> ::chunk_protocol::Result<Self> {
                match #decoded {
                    #(#values => Ok(Self::#variants),)*
                    _ => Err(::chunk_protocol::Error::InvalidEnumValue),
                }
            }
        }
    });
    Ok(quote! { #name })
}

fn field_name(source: &str) -> Result<String> {
    let mut name = String::new();
    for character in source.chars() {
        if character.is_ascii_uppercase() {
            name.push('_');
            name.push(character.to_ascii_lowercase());
        } else if character.is_ascii_lowercase() || character == '_' || (!name.is_empty() && character.is_ascii_digit())
        {
            name.push(character);
        } else {
            return Err(format!("unsupported field name {source}").into());
        }
    }
    ident(&name).map_err(|_| format!("unsupported Rust field name {name}"))?;
    Ok(name)
}

fn pascal_case(name: &str) -> String {
    let mut output = String::new();
    for part in name.split('_').filter(|part| !part.is_empty()) {
        let mut chars = part.chars();
        output.push(chars.next().expect("nonempty part").to_ascii_uppercase());
        output.push_str(chars.as_str());
    }
    output
}
