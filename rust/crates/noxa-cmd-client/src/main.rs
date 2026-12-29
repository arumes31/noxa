#![forbid(unsafe_code)]

use std::io::Write as _;
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    match noxa_cmd_client::dispatch_cli(&args, &mut stdout).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(stderr, "noxa-client: {err}");
            ExitCode::FAILURE
        }
    }
}
