use std::process::ExitCode;

use noxa_cmd_adduser::{
    ParsedArgs, RunError, parse_args, parse_scopes, read_password, run_with_cancel, usage,
};
use noxa_gocompat_strconv::quote;

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let program = std::env::args()
        .next()
        .unwrap_or_else(|| "noxa-adduser".to_owned());

    let opts = match parse_args(&args) {
        Ok(ParsedArgs::Run(opts)) => opts,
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

    if opts.nickname.is_empty() || !opts.password_stdin {
        eprintln!("adduser: -nickname and -password-stdin are required");
        return ExitCode::from(1);
    }

    let scopes = match parse_scopes(&opts.scope_list, opts.integration) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("adduser: {err}");
            return ExitCode::from(1);
        }
    };

    let password = match read_password(std::io::stdin()) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("adduser: {err}");
            return ExitCode::from(1);
        }
    };

    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let signal_task = tokio::spawn(async move {
        shutdown_signal().await;
        let _ = cancel_tx.send(true);
    });

    let mut stdout = std::io::stdout();
    let res = run_with_cancel(
        &opts.nickname,
        &password,
        opts.bot,
        opts.integration,
        scopes.as_deref(),
        &opts.db,
        opts.migration_timeout,
        |k| std::env::var(k).unwrap_or_default(),
        &mut stdout,
        cancel_rx,
    )
    .await;
    signal_task.abort();

    match res {
        Ok(_) => ExitCode::SUCCESS,
        Err(RunError::UserExists) => {
            println!(
                "user {} already exists (no changes made)",
                quote(opts.nickname.as_bytes())
            );
            ExitCode::SUCCESS
        }
        Err(RunError::Other(err)) => {
            eprintln!("adduser: {err}");
            ExitCode::from(1)
        }
    }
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
