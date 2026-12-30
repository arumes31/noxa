#![forbid(unsafe_code)]
// Hide the Windows console window for the desktop GUI binary; redirected
// stdout/stderr pipes for CLI subcommands (`--version`, `--help`) still work.
#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]

use std::io::Write as _;
use std::process::ExitCode;

use noxa_cmd_client::{
    AudioCueResolver, CliCommand, USAGE, default_native_audio_playback, dispatch_cli,
    parse_cli_args, run_native_client_app_on_runtime,
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();

    let parsed = parse_cli_args(&args);
    match &parsed {
        Ok(CliCommand::Version) => {
            if let Err(err) = writeln!(stdout, "{}", noxa_version::string()) {
                let _ = writeln!(stderr, "noxa-client: {err}");
                return ExitCode::FAILURE;
            }
            return ExitCode::SUCCESS;
        }
        Ok(CliCommand::Help) => {
            if let Err(err) = write!(stdout, "{USAGE}") {
                let _ = writeln!(stderr, "noxa-client: {err}");
                return ExitCode::FAILURE;
            }
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let _ = writeln!(
                stderr,
                "noxa-client: failed to initialize async runtime: {err}"
            );
            return ExitCode::FAILURE;
        }
    };

    // Launch native eframe directly on the OS main thread (required on
    // Windows, macOS, and Wayland/X11 event loops), using the Tokio runtime
    // handle for background network/updater/E2EE tasks and clean on_exit shutdown.
    let result = match parsed {
        Ok(CliCommand::Run(cfg)) if !cfg.headless => {
            let audio_playback = default_native_audio_playback(AudioCueResolver::discover(
                cfg.assets_dir.as_deref(),
            ));
            run_native_client_app_on_runtime(&cfg, &runtime, audio_playback, |k| {
                std::env::var(k).ok()
            })
            .map(|_| ())
        }
        _ => runtime.block_on(dispatch_cli(&args, &mut stdout)),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(stderr, "noxa-client: {err}");
            ExitCode::FAILURE
        }
    }
}
