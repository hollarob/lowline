use std::process::ExitCode;

#[cfg(target_os = "macos")]
mod cli;

#[cfg(target_os = "macos")]
fn main() -> ExitCode {
    match cli::run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("lowline: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() -> ExitCode {
    eprintln!("lowline runs on macOS only");
    ExitCode::FAILURE
}
