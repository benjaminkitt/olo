//! DiskBackup’s progress in the desktop language. Deskbar and the backup
//! windows use the same figures. The service and CLI keep their own text.

use olo_protocol::diskbackup::{Progress, Settings, Stage};

use crate::{
    style::{fixed, integer, percent},
    tr,
    words::{self, grouped_count},
};

/// DiskBackup measures decimal kilobytes, megabytes and gigabytes.
pub fn size(bytes: u64) -> String {
    match bytes {
        0..1_000_000 => format!("{} KB", integer(bytes.div_ceil(1000))),
        1_000_000..1_000_000_000 => format!("{} MB", fixed(bytes as f64 / 1e6, 1)),
        1_000_000_000..1_000_000_000_000 => format!("{} GB", fixed(bytes as f64 / 1e9, 2)),
        _ => format!("{} TB", fixed(bytes as f64 / 1e12, 2)),
    }
}

pub fn files(n: u64) -> String {
    grouped_count(n, "1 file", "{n} files")
}

pub fn of_files(p: &Progress) -> String {
    match (p.estimated, p.files > p.total_files) {
        (true, true) => tr!("{}, more than the last backup’s {}", files(p.files), integer(p.total_files)),
        (true, false) => tr!("{} of about {}", integer(p.files), files(p.total_files)),
        _ => tr!("{} of {}", integer(p.files), files(p.total_files)),
    }
}

pub fn gone_through(p: &Progress) -> String {
    let (done, total) = (size(p.bytes), size(p.total_bytes));
    match (p.estimated, p.bytes > p.total_bytes) {
        (true, true) => tr!("{} gone through, more than the last backup’s {}", done, total),
        (true, false) => tr!("{} of about {} gone through", done, total),
        _ => tr!("{} of {} gone through", done, total),
    }
}

/// Include a time estimate once the service has enough data for one.
pub fn left(seconds: i64) -> String {
    match seconds {
        ..60 => tr!("less than a minute left").into(),
        60..5400 => grouped_count((seconds as u64 + 30) / 60, "about a minute left", "about {n} minutes left"),
        _ => grouped_count((seconds as u64 + 1800) / 3600, "about an hour left", "about {n} hours left"),
    }
}

pub fn backing_up(settings: &Settings) -> String {
    match settings.paths.as_slice() {
        [path] if path == "~" => tr!("Backing up your home folder").into(),
        [path] => tr!("Backing up {}", path),
        paths => grouped_count(paths.len() as u64, "Backing up 1 folder", "Backing up {n} folders"),
    }
}

fn source(settings: &Settings) -> String {
    match settings.paths.as_slice() {
        [path] if path == "~" => tr!("your home folder").into(),
        [path] => path.clone(),
        paths => grouped_count(paths.len() as u64, "1 folder", "{n} folders"),
    }
}

pub fn keeping_progress() -> &'static str {
    words::tr("Then what’s done is kept, so the next backup goes on from there")
}

/// The lines in Deskbar’s menu. Keep file names and paths out of the
/// translation lookup, even when one happens to match a menu command.
pub fn progress_lines(p: &Progress, settings: &Settings, at: i64) -> Vec<String> {
    let mut lines = Vec::new();
    if p.offline {
        lines.push(tr!("Waiting for the network: it goes on by itself once it’s back").into());
    }
    match p.stage {
        Stage::Counting => {
            lines.push(tr!("Getting ready to back up {}: counting what’s there", source(settings)));
            lines.push(tr!("{} and {} found so far", files(p.total_files), size(p.total_bytes)));
        }
        Stage::Saving => lines.push(tr!("Finishing the backup: writing its lists").into()),
        Stage::Checking => lines.push(tr!("Validating the backup just made").into()),
        Stage::Stopping => match p.sending_left() {
            Some((done, remaining)) => {
                let progress = tr!("Stopping: finishing sending a pack, {} of {}", size(done), size(p.sending));
                lines.push(match remaining {
                    Some(t) => tr!("{} ({})", progress, left(t)),
                    None => progress,
                });
                lines.push(keeping_progress().into());
            }
            None => lines.push(tr!("Stopping: keeping what’s done, so the next goes on from there").into()),
        },
        Stage::Reading => {
            let (done, remaining) = p.how_far(at);
            let progress = tr!("{} ({})", gone_through(p), percent(f64::from(done * 100.0), 0));
            lines.push(if p.resuming { tr!("Resuming the backup of {}", source(settings)) } else { backing_up(settings) });
            lines.push(match remaining {
                Some(t) => tr!("{} · {}", progress, left(t)),
                None => progress,
            });
            lines.push(of_files(p));
            lines.push(tr!("{} new to the backup · {} sent", size(p.new_bytes), size(p.uploaded)));
        }
    }
    lines
}
