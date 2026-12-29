//! Dump the same command declarations used by an installed workspace.
//! Give this process a private test home, as for the desktop checks.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let revision = std::env::args().nth(1).ok_or("Supply the negotiated Rex revision.")?.parse()?;
    let root = tempfile::tempdir()?;
    let _prepared = olo_rex::HostedRex::prepare(root.path())?;
    serde_json::to_writer(std::io::stdout().lock(), &olo_rex::command_report(revision))?;
    Ok(())
}
