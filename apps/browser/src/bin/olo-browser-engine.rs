//! Browser starts this worker with a private socket as its standard input.
fn main() -> std::process::ExitCode {
    olo_crash::install();
    match olo_browser_engine::serve() {
        Ok(status) => u8::try_from(status).map(std::process::ExitCode::from).unwrap_or(std::process::ExitCode::FAILURE),
        Err(error) => {
            eprintln!("Browser could not start its engine. {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
