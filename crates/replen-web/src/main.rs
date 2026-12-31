use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!(
            "usage: replen-web [--port N] [--step-ms MS] [--daemon-workspace DIR] [--daemon-binary PATH] [--daemon]"
        );
        return ExitCode::SUCCESS;
    }
    let config = match replen_web::parse_config(&args) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let result = if let Some(workspace) = config.daemon_workspace {
        match replen_web::WebState::new_daemon(workspace, config.daemon_binary) {
            Ok(state) => replen_web::serve_state(config.port, state).await,
            Err(message) => {
                eprintln!("replen-web: {message}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        replen_web::serve(config.port, config.step_ms).await
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("replen-web: {error}");
            ExitCode::FAILURE
        }
    }
}
