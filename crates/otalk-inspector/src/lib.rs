//! The native inspector talks to the profile owner over the broker's
//! private channel. An app gets a projected otalk_data::Client instead.

mod records;
mod transfer;
mod undo;
pub use records::*;
pub use undo::{OutsideChange, OutsideResult, UndoReport, undo};

use std::sync::Arc;
type Broker = Arc<dyn Fn(Request) -> anyhow::Result<Response> + Send + Sync>;

/// Copy a record export through the same bounded requests as the native
/// file panels. A command-line export always needs a new filename.
pub fn archive(request: impl Fn(Request) -> anyhow::Result<Response>, path: &std::path::Path, restore: bool) -> anyhow::Result<String> {
    let response = transfer::copy(&request, path, None, restore, &std::sync::atomic::AtomicBool::new(false), |_, _| {})?;
    match response {
        Response::Done(message) => Ok(format!(
            "{message}. The export includes inline attachments and keeps links to files. It excludes private values, grants, history and deleted records. Linked files stay in their folders. Remote records stay with their providers."
        )),
        Response::Restored(1) => Ok("Restored one record".into()),
        Response::Restored(n) => Ok(format!("Restored {n} records")),
        _ => anyhow::bail!("The transfer did not finish."),
    }
}

mod view;

/// Launch on a caller that holds the profile's broker lease.
pub fn run(request: impl Fn(Request) -> anyhow::Result<Response> + Send + Sync + 'static) -> anyhow::Result<()> {
    let broker: Broker = Arc::new(request);
    olo_kit::run("olo.otalk.inspector", move |_| {
        let options = olo_kit::WindowOptions::new("Data Inspector", 760.0, 480.0).min_size(380.0, 202.0);
        olo_kit::open_window(options, move |cx| view::Inspector::new(broker, cx));
    });
    Ok(())
}
