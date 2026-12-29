//! The OTalk host installs one handler before connecting. A regular Rex
//! window never advertises a program panel or accepts a request for one.
use serde_json::{Value, json};
use std::{future::Future, pin::Pin, sync::OnceLock};
use tokio::sync::Semaphore;

pub use crate::ProgramOrigin as Origin;

type Answer = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
type Handler = dyn Fn(Origin, String) -> Answer + Send + Sync;
static HANDLER: OnceLock<Box<Handler>> = OnceLock::new();

// Limit waits separately so a program waiting for input can still close its panel.
static REQUESTS: Semaphore = Semaphore::const_new(32);

pub fn install<F, R>(handler: F) -> Result<(), &'static str>
where
    F: Fn(Origin, String) -> R + Send + Sync + 'static,
    R: Future<Output = Result<Value, String>> + Send + 'static,
{
    HANDLER.set(Box::new(move |origin, input| Box::pin(handler(origin, input)))).map_err(|_| "Rex already has a program panel provider.")
}

pub(crate) fn available() -> bool {
    HANDLER.get().is_some() && crate::alternate::profile().is_some()
}

pub(crate) fn receive(ctrl: olo_rex_client::ControlClient, request: olo_rex_client::ClientPerformRequested, source: impl Future<Output = Result<Origin, String>> + Send + 'static) {
    let permit = REQUESTS.try_acquire();
    tokio::spawn(async move {
        let run = async {
            let _permit = permit.map_err(|_| "Rex is handling too many program panel requests.")?;
            let handler = HANDLER.get().filter(|_| available()).ok_or("Open an OTalk Rex workspace first.")?;
            let args = request.args.as_ref().and_then(Value::as_object).filter(|args| args.len() == 1);
            let input = args.and_then(|a| a.get("request")).and_then(Value::as_str).filter(|s| s.len() <= 256 * 1024).ok_or("Expected one bounded program panel request.")?;
            let origin = source.await?;
            handler(origin, input.to_owned()).await
        };
        let reply = match run.await {
            Ok(reply) => reply,
            Err(message) => json!({"ok":false,"stderr":format!("olo ui: {message}\n")}),
        };
        let _ = ctrl.client_reply_ok(&request.call_id, reply).await;
    });
}
