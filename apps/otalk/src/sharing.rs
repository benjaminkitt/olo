//! Transfer packed source between two explicitly paired profiles.
//! The receiver checks the selected digest before it accepts the body.

use anyhow::{Result, bail, ensure};
use otalk_share::{Cancel, Offer, Station};
use serde_json::json;

use crate::{output, profile::Profile};

/// Use the same validated archive and digest for offline review and delivery.
pub fn selected(path: &str, expected: Option<&str>) -> Result<Offer> {
    let offer = otalk_share::inspect(path)?;
    ensure!(expected.is_none_or(|v| v == offer.inspection.sha256), "The package changed. Run send-preview again and check its digest.");
    Ok(offer)
}

pub fn run(profile: &Profile, args: &[&str]) -> Result<()> {
    if let ["offer", path] = args {
        return output(&selected(path, None)?);
    }
    let station = Station::open(&profile.root)?;
    let progress = |event| eprintln!("{}", json!({"progress":event}));
    match args {
        ["card", name, path] => output(&station.card(name, path)?),
        ["pair", alias, path, fingerprint] => output(&station.pair(alias, path, fingerprint)?),
        ["peers"] => output(&station.peers()?),
        ["forget", alias] => {
            station.forget(alias)?;
            output(&json!({"removed":alias}))
        }
        ["inbox"] => output(&station.inbox()?),
        ["received", digest] => output(&station.received(digest)?),
        ["send", alias, address, file, digest] => {
            let cancel = Cancel::new()?;
            output(&station.send(alias, address.parse()?, file, digest, &cancel, progress)?)
        }
        ["receive", alias, address, digest] => {
            let cancel = Cancel::new()?;
            let receiver = station.listen(address.parse()?)?;
            eprintln!("{}", json!({"listening":receiver.addr()?}));
            output(&receiver.receive(alias, &cancel, |offer| offer.inspection.sha256 == *digest, progress)?)
        }
        _ => bail!("Check the pairing or transfer arguments with {} help.", crate::program_name()),
    }
}
