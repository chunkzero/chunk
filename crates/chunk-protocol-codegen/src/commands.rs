use proc_macro2::TokenStream;
use quote::quote;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::{Result, ident, packets::packet_id, string};

// Direct codecs below implement these pinned ProtoDef switches, not arbitrary future shapes.
const SHAPE: &str = "4bc59e53a81dc966372600b4e7e4b2fd858a9a60cf87a6098dbd8b00886d6e88";

pub(super) fn generate(protocol: &Value) -> Result<TokenStream> {
    let mut shapes = Map::from_iter([("command_node".into(), protocol["types"]["command_node"].clone())]);
    let mut constants = TokenStream::new();
    for (direction, name, constant) in [
        ("toServer", "chat_command_signed", "SIGNED_COMMAND_ID"),
        ("toClient", "declare_commands", "COMMAND_TREE_ID"),
        ("toClient", "tab_complete", "COMMAND_SUGGESTIONS_ID"),
        ("toClient", "system_chat", "SYSTEM_MESSAGE_ID"),
        ("toClient", "action_bar", "ACTION_BAR_ID"),
        ("toClient", "set_title_text", "TITLE_TEXT_ID"),
        ("toClient", "set_title_subtitle", "SUBTITLE_TEXT_ID"),
    ] {
        shapes.insert(
            format!("{direction}/{name}"),
            protocol["play"][direction]["types"][format!("packet_{name}")].clone(),
        );
        let id = packet_id(protocol, "play", direction, name)?;
        let constant = ident(constant)?;
        constants.extend(quote! { pub const #constant: i32 = #id; });
    }
    let mut shapes = Value::Object(shapes);
    shapes.sort_all_objects();
    if format!("{:x}", Sha256::digest(serde_json::to_vec(&shapes)?)) != SHAPE {
        return Err("unsupported command packet or parser property schema; review the pinned direct codecs".into());
    }
    let mappings = protocol["types"]["command_node"][1][3]["type"][1]["fields"]["2"][1][1]["type"][1]["mappings"]
        .as_object()
        .ok_or("missing command parser mappings")?;
    let mut parsers = Vec::new();
    for (id, name) in mappings {
        let id: i32 = id.parse()?;
        let name = string(name)?;
        let kind = match name {
            "minecraft:float" | "minecraft:integer" | "minecraft:time" => quote! { Range32 },
            "minecraft:double" | "minecraft:long" => quote! { Range64 },
            "minecraft:entity" => quote! { Entity },
            "minecraft:score_holder" | "minecraft:vec2" | "minecraft:vec3" => quote! { Boolean },
            "minecraft:context_float_provider"
            | "minecraft:context_int_provider"
            | "minecraft:loot_table"
            | "minecraft:loot_predicate"
            | "minecraft:loot_modifier"
            | "minecraft:slot_source" => quote! { Context },
            "minecraft:resource" | "minecraft:resource_or_tag" | "minecraft:resource_selector" => quote! { Registry },
            "minecraft:pattern" => quote! { Pattern },
            _ => quote! { None },
        };
        parsers.push(quote! { (#id, #name, ::chunk_protocol::commands::PropertyKind::#kind) });
    }
    Ok(quote! {
        /// IDs and parser layouts for the bounded 26.4 command codecs.
        pub mod commands {
            #constants
            #[doc(hidden)]
            pub const PARSERS: &[(i32, &str, ::chunk_protocol::commands::PropertyKind)] = &[#(#parsers),*];
        }
    })
}

#[cfg(test)]
mod tests;
