use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    if let Err(err) = noxa_cmd_version::run(&args, &mut stdout, &mut stderr) {
        let _ = writeln!(stderr, "version: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

use std::io::Write as _;
