//! The Supervisor keeps the last 50 entries as plain English, including
//! across upgrades. Translate the known messages when the window draws
//! them. Leave program names, system errors and unfamiliar entries intact.

use olo_kit::words::{current, of_text, tr};

pub(super) fn line(text: &str) -> String {
    if current().code == "en" {
        return text.to_owned();
    }
    translated(text).unwrap_or_else(|| of_text(text).to_string())
}

fn translated(text: &str) -> Option<String> {
    if let Some(cpus) = text.strip_prefix("Background programs are kept to ") {
        let list = if let Some(one) = cpus.strip_prefix("CPU ") {
            olo_kit::tr!("CPU {}", one)
        } else {
            let many = cpus.strip_prefix("CPUs ")?;
            match many.split_once(" and ") {
                Some((a, b)) => olo_kit::tr!("CPUs {} and {}", a, b),
                None => olo_kit::tr!("CPUs {}", many),
            }
        };
        return Some(olo_kit::tr!("Background programs are limited to {}", list));
    }
    if let Some(lowered) = text.strip_prefix("Lowered ") {
        if let Some((unit, app)) = lowered.strip_suffix(" runs in it").and_then(|s| s.split_once(" as a whole (idle): ")) {
            let action = olo_kit::tr!("{} now runs at idle priority", unit);
            return Some(if app == "a background program" { action } else { format!("{action} · {app}") });
        }
        let (program, why) = lowered.rsplit_once(": ")?;
        return Some(format!("{} · {}", olo_kit::tr!("Lowered the priority of {}", program), of_text(why)));
    }
    if let Some(back) = text.strip_prefix("Put ") {
        if let Some(unit) = back.strip_suffix(" back to its weight") {
            return Some(olo_kit::tr!("Restored the CPU weight of {}", unit));
        }
        let (program, why) = back.rsplit_once(" back: ")?;
        let reason = match why {
            "it's the active window's now" => tr("Now in front"),
            "it's no background work any more" => tr("No longer background work"),
            _ => return None,
        };
        return Some(format!("{} · {reason}", olo_kit::tr!("Restored the priority of {}", program)));
    }
    if let Some(raised) = text.strip_prefix("Raised ") {
        let (what, why) = raised.rsplit_once(": ")?;
        let reason = match why {
            "an SSH session typed into, before work" => tr("Interactive SSH session"),
            "Olo's own, above everything else" => tr("Olo system process"),
            _ => return None,
        };
        let action = if let Some((program, nice)) = what.rsplit_once(" to nice ") {
            olo_kit::tr!("Raised {} to nice {}", program, nice)
        } else {
            let (program, nice) = what.strip_suffix(')')?.rsplit_once(" again (it was lowered to nice ")?;
            olo_kit::tr!("Raised {} again from nice {}", program, nice)
        };
        return Some(format!("{action} · {reason}"));
    }
    if let Some(refused) = text.strip_prefix("Couldn't raise ") {
        let (program, error) = refused.split_once(": ")?;
        return Some(format!("{} · {error}", olo_kit::tr!("Couldn’t raise the priority of {}", program)));
    }
    if let Some(sound) = text.strip_prefix("Made ").or_else(|| text.strip_prefix("Couldn't make ")) {
        let (program, thread) = sound.rsplit_once("'s sound (")?;
        let (thread, detail) = thread.split_once(") realtime: ")?;
        let (pid, tid) = thread.split_once(", thread ")?;
        let who = format!("{program} (PID {pid}, TID {tid})");
        return Some(if text.starts_with("Made ") {
            olo_kit::tr!("Real-time audio enabled for {}", who)
        } else {
            format!("{} · {detail}", olo_kit::tr!("Couldn’t enable real-time audio for {}", who))
        });
    }
    if let Some(finding) = text.strip_suffix("% sure") {
        let (name, details) = finding.split_once(": ")?;
        let (program, score) = details.rsplit_once(", ")?;
        return Some(format!("{} · {program} · {}", of_text(name), olo_kit::tr!("{}% sure", score)));
    }
    if let Some((what, kept)) = text.split_once(" put back to normal scheduling and I/O") {
        let (why, count) = what.split_once(": ")?;
        let why = if why == "Priorities off" { tr("Priorities off: background work put back") } else { tr("Turned off") };
        let mut line = format!("{why} · {} ({count})", tr("Normal scheduling and I/O restored"));
        if let Some(names) = kept.strip_prefix(" (").and_then(|s| s.strip_suffix(" keep their lower nice until they end)")) {
            line.push_str(" · ");
            line.push_str(&olo_kit::tr!("Lower priority until exit for {}", names));
        }
        return Some(line);
    }
    group(text)
}

fn group(text: &str) -> Option<String> {
    if text == "Background programs are in the background group: kept to the memory that is to be had for nothing" {
        return Some(tr("Background programs can use spare memory").to_owned());
    }
    if let Some((message, error)) = text.split_once(": ") {
        let action = match message {
            "The background group isn't this supervisor's to keep" => Some(tr("Supervisor couldn’t manage the background group")),
            "A background program couldn't be put in the background group" => Some(tr("Couldn’t move a process to the background group")),
            "A program that is background work no more couldn't be taken out of the background group (tried again)" => Some(tr("Couldn’t remove a process from the background group. Retrying.")),
            _ => None,
        };
        if let Some(action) = action {
            return Some(format!("{action} · {error}"));
        }
    }
    let (message, left) = text.split_once("; ")?;
    let action = match message {
        "Turned off: the background group has no allowance of memory any more" | "Off: the background group had an allowance of memory left from before, lifted" => {
            tr("Removed the background memory limit")
        }
        "Turned off, but the background group's allowance of memory couldn't be lifted" => tr("Couldn’t remove the background memory limit"),
        "Off, but the background group's allowance of memory or its swap ceiling didn't read back as lifted (looked at again)" => tr("Checking the background memory and swap limits again"),
        "Off: the background group was left with programs in it" => tr("Turned off"),
        _ => return None,
    };
    let rest = match left {
        "nothing is in it" => tr("Empty").to_owned(),
        "what is still in it can't be read" => tr("Couldn’t check which processes remain").to_owned(),
        count => format!("{} ({})", tr("Processes left in the background group"), count.strip_suffix(" still in it couldn't be moved back")?),
    };
    Some(format!("{action} · {rest}"))
}
