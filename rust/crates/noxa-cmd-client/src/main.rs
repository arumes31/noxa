#![forbid(unsafe_code)]
// Hide the Windows console window for the desktop GUI binary. CLI options
// connect to the console they were started from (`attach_parent_console`).
#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]

use std::io::Write as _;
use std::process::ExitCode;

use noxa_client_updater::UPDATE_READY_ADDRESS_ENV;
use noxa_cmd_client::{
    AudioCueResolver, CliCommand, USAGE, default_native_audio_playback, dispatch_cli,
    parse_cli_args, run_native_client_app_on_runtime,
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();

    let parsed = parse_cli_args(&args);
    // The app itself stays away from the console: Ctrl+C there would end it.
    let window = matches!(&parsed, Ok(CliCommand::Run(cfg)) if !cfg.headless);
    let app = window || matches!(parsed, Ok(CliCommand::UpdateSupervisor { .. }));
    if !app {
        noxa_client_win32::console::attach_parent_console();
    }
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
            // After an update nobody may have to close a box first: the updater
            // waits for this process and then brings the old version back.
            if window && std::env::var_os(UPDATE_READY_ADDRESS_ENV).is_none() {
                noxa_client_win32::console::show_error(
                    "noXa",
                    &format!("noXa could not start.\n\n{err}"),
                );
            }
            ExitCode::FAILURE
        }
    }
}
