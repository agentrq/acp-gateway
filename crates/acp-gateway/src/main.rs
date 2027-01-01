//! The `acp-gateway` program.

use std::process::ExitCode;

fn main() -> std::io::Result<ExitCode> {
    let args = std::env::args_os().skip(1);
    let args = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let code = runtime.block_on(acp_gateway::main(args));
    // A name that is still being looked up would hold the end up.
    runtime.shutdown_background();
    Ok(code.into())
}
