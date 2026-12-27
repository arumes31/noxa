use std::process::ExitCode;

use noxa_cmd_role_setup::run_with_cancel;

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let signal_task = tokio::spawn(async move {
        shutdown_signal().await;
        let _ = cancel_tx.send(true);
    });

    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let code = run_with_cancel(
        &args,
        |k| std::env::var(k).unwrap_or_default(),
        &mut stdout,
        &mut stderr,
        cancel_rx,
    )
    .await;
    signal_task.abort();
    ExitCode::from(code)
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
