//! Olo Doctor: looks the computer over for what gets in Olo's way and
//! what Olo suggests, and fixes or applies each with a button (the
//! window and command line: app.rs).

fn main() {
    if let Some(code) = olo_doctor::network_arp::dispatch() {
        std::process::exit(code);
    }
    olo_crash::install();
    olo_doctor::run();
}
