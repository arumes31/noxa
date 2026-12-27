use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args();
    let program = args.next().unwrap_or_else(|| "noxa-loadtest".to_owned());
    let rest: Vec<String> = args.collect();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let code = noxa_cmd_loadtest::cli_main(&program, &rest, &mut stdout, &mut stderr);
    ExitCode::from(code as u8)
}
