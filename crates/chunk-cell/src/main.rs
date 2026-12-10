use std::io;

/// Runs the cell agent, or, as `chunk-cell exec …`, one of its cores.
fn main() -> io::Result<()> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if arguments.first().is_some_and(|command| command == "exec") {
        return Err(chunk_cell::exec(&arguments[1..]));
    }
    chunk_service::logging();
    let config = chunk_cell::Config::from_env()?;
    // One thread: cores are spawned from it, and the agent does little else.
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(chunk_service::run(|stop| chunk_cell::run(config, stop)))
}
