use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args();
    let program = args.next().unwrap_or_else(|| "noxa-e2e".to_owned());
    let rest: Vec<String> = args.collect();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let code = noxa_cmd_e2e::cli_main(
        &program,
        &rest,
        |k| std::env::var(k).unwrap_or_default(),
        &mut stdout,
        &mut stderr,
    );
    ExitCode::from(code as u8)
}
