//! `oa` — Agent & operator CLI entrypoint for Olo Agent Armada.

fn main() {
    olo_crash::install();
    let Some(args) = olo_armadad::cli::text_arguments(std::env::args_os().skip(1)) else { std::process::exit(2) };
    std::process::exit(olo_armadad::cli::run_from_args(args));
}
