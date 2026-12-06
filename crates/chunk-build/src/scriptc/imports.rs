use std::{convert::Infallible, io};

use wasm_encoder::{
    ImportSection,
    reencode::{Error, Reencode, RoundtripReencoder},
};

/// Moves scriptc's imports, its callbacks and `panic`, into the `chunk` namespace that chunk-wasm links.
pub(super) fn into_chunk_namespace(wasm: &[u8]) -> io::Result<Vec<u8>> {
    let mut module = wasm_encoder::Module::new();
    Rename.parse_core_module(&mut module, wasmparser::Parser::new(0), wasm).map_err(io::Error::other)?;
    Ok(module.finish())
}

struct Rename;

impl Reencode for Rename {
    type Error = Infallible;

    fn parse_import_section(
        &mut self,
        imports: &mut ImportSection,
        section: wasmparser::ImportSectionReader<'_>,
    ) -> Result<(), Error<Infallible>> {
        for import in section.into_imports() {
            let import = import?;
            let module = if import.module == "scriptc" { "chunk" } else { import.module };
            imports.import(module, import.name, RoundtripReencoder.entity_type(import.ty)?);
        }
        Ok(())
    }
}
