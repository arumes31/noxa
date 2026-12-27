use std::process::ExitCode;

use noxa_cmd_migrate::{ParsedArgs, parse_args, run_with_cancel, usage};

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let program = std::env::args()
        .next()
        .unwrap_or_else(|| "noxa-migrate".to_owned());

    let timeout = match parse_args(&args) {
        Ok(ParsedArgs::Run { timeout }) => timeout,
        Ok(ParsedArgs::Help) => {
            eprint!("{}", usage(&program));
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("{err}");
            eprint!("{}", usage(&program));
            return ExitCode::from(2);
        }
    };

    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let signal_task = tokio::spawn(async move {
        shutdown_signal().await;
        let _ = cancel_tx.send(true);
    });

    let result = run_with_cancel(timeout, cancel_rx).await;
    signal_task.abort();

    if let Err(err) = result {
        eprintln!("noxa-migrate: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
