fn main() {
    if let Err(err) = hermes_sessions::cli::run() {
        eprintln!(
            "Error: {}",
            hermes_sessions::cli::render_error_for_display(&err)
        );
        std::process::exit(1);
    }
}
