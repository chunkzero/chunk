fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = "../../proto";
    let internal = "internal";
    let files = ["core", "gateway", "jvm", "operator", "seats"]
        .map(|name| format!("{root}/chunk/sync/v1/{name}.proto"))
        .into_iter()
        .chain(["commands", "gateway"].map(|name| format!("{root}/chunk/minecraft/v1/{name}.proto")))
        .chain([format!("{root}/chunk/runner/v1/runner.proto"), format!("{internal}/chunk/control/v1/state.proto")])
        .collect::<Vec<_>>();
    println!("cargo:rerun-if-changed={root}");
    println!("cargo:rerun-if-changed={internal}");
    let mut prost = tonic_prost_build::Config::new();
    prost.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    // Query results fan out to many streams, which share each value rather than copy it.
    prost.bytes([".chunk.sync.v1.Entry.value"]);
    // Runners and cores keep these to answer a re-sent invocation, and share them rather than copy them.
    prost.bytes([".chunk.runner.v1.Reply.body", ".chunk.runner.v1.Load.wasm"]);
    // A claim map's encoding is the same whenever it is built.
    prost.btree_map(["."]);
    prost.type_attribute(".chunk.control.v1.DeploymentRef", "#[derive(serde::Serialize, serde::Deserialize)]");
    tonic_prost_build::configure().compile_with_config(prost, &files, &[root.to_owned(), internal.to_owned()])?;
    Ok(())
}
