//! The system's part of the kept core (`olo_system::cores`; Preferences ▸
//! Performance ▸ Scheduler): the system's services, root's, kept off the
//! core app_server's loop and input thread have to themselves, as the
//! person's own programs are (app_server does theirs, with no
//! privilege). systemd's `CPUAffinity=` in a drop-in of its own
//! (`cores::SYSTEM_CONF`), which what it starts inherits from the next
//! start of the computer; what runs now, swept as root
//! ([`Step::KeepOffCores`]). Or both undone. `olo-doctor --keep-core
//! [on|off]` is how Preferences, a person at a terminal and an agent all
//! set it; with no word it says what there is.

use std::path::{Path, PathBuf};

use olo_system::cores;

use crate::{fix::Step, helper};

/// The drop-in under `fs` (the file system's root, or a test's tree).
pub fn conf_path(fs: &Path) -> PathBuf {
    fs.join(cores::SYSTEM_CONF.trim_start_matches('/'))
}

/// Whether the window server keeps a core to itself, by the person's
/// settings in `config` (`Settings::keep_core`, on until they turn it off).
pub fn chosen(config: &Path) -> bool {
    let settings: Option<olo_protocol::Settings> = std::fs::read_to_string(config.join("app_server.json")).ok().and_then(|text| serde_json::from_str(&text).ok());
    settings.unwrap_or_default().keep_core
}

pub fn protected() -> &'static str {
    olo_kit::en!("Olo can’t verify the Kept Core settings for system services. It will leave them unchanged.")
}

fn contents(root: &Path) -> Result<Option<String>, &'static str> {
    saved(cores::system_conf_state(&conf_path(root)))
}

fn saved(service: cores::SystemConf) -> Result<Option<String>, &'static str> {
    match service {
        cores::SystemConf::Missing => Ok(None),
        cores::SystemConf::Managed { content, .. } => Ok(Some(content)),
        cores::SystemConf::Custom | cores::SystemConf::Unavailable => Err(protected()),
    }
}

#[cfg(test)]
pub fn steps(on: bool, kept: &[usize], online: &[usize], fs: &Path) -> Result<Vec<Step>, &'static str> {
    plan(on, kept, online, cores::system_conf_state(&conf_path(fs)))
}

/// Use the same file for the explanation and the proposed change.
pub fn plan(on: bool, kept: &[usize], online: &[usize], service: cores::SystemConf) -> Result<Vec<Step>, &'static str> {
    let before = saved(service)?;
    let template = cores::system_conf(online, kept);
    // A narrower administrator mask may look like a different machine’s
    // old template. Only an explicit action may change that file.
    let previous_layout = before.as_ref().is_some_and(|text| text != &template);
    let after = on.then_some(template);
    if before == after {
        return Ok(Vec::new());
    }
    Ok(vec![Step::KeptCoreSettings { before, after, previous_layout }, Step::KeepOffCores { kept: kept.to_vec(), on }])
}

/// Older versions used ordinary file steps. Their Undo can start with
/// the sweep, so check the whole request before changing any affinity.
pub fn ready(root: &Path, steps: &[Step]) -> bool {
    // An older repair could save only the sweep when no file inverse
    // was recorded. There is no corresponding settings change to verify.
    if matches!(steps, [Step::KeepOffCores { .. }]) {
        return false;
    }
    let path = Path::new(cores::SYSTEM_CONF);
    // A pre-upgrade window might send an old Fix after a later choice.
    // Its file step names no expected contents. A conflicting selection
    // requires a fresh scan, even if the old action was part of Fix All.
    match steps {
        [Step::WriteFile { path: to, content, .. }, Step::KeepOffCores { .. }] if to == path => {
            if !contents(root).is_ok_and(|now| now.as_ref().is_none_or(|text| text == content)) {
                return false;
            }
        }
        [Step::RemoveFile { path: to }, Step::KeepOffCores { kept, .. }] if to == path => {
            let online = cores::online_in(&root.join(cores::CPU_DIR.trim_start_matches('/')));
            if !matches!(contents(root), Ok(Some(text)) if text == cores::system_conf(&online, kept)) {
                return false;
            }
        }
        _ => {}
    }
    if let [Step::KeepOffCores { on, kept }, Step::WriteFile { .. } | Step::RemoveFile { .. }] = steps {
        // Old Undo stored only the processors swept. If the selection
        // changed, its saved inverse no longer belongs to this file.
        if *on {
            if !matches!(contents(root), Ok(None)) {
                return false;
            }
        } else {
            let online = cores::online_in(&root.join(cores::CPU_DIR.trim_start_matches('/')));
            if !matches!(contents(root), Ok(Some(text)) if text == cores::system_conf(&online, kept)) {
                return false;
            }
        }
    }
    steps.iter().all(|step| match step {
        Step::KeptCoreSettings { before, after, .. } => contents(root).is_ok_and(|now| now == *before) && after.as_deref().is_none_or(cores::managed_system_conf),
        Step::KeepOffCores { .. } => contents(root).is_ok(),
        Step::WriteFile { path: to, content, mode } if to == path => *mode == 0o644 && cores::managed_system_conf(content) && contents(root).is_ok(),
        Step::RemoveFile { path: to } if to == path => matches!(contents(root), Ok(Some(_))),
        Step::CopyFile { to, .. } if to == path => false,
        _ => true,
    })
}

/// A user may edit the settings between the file change and the sweep.
pub fn ready_for_step(root: &Path, previous: Option<&Step>, step: &Step) -> bool {
    if matches!(step, Step::KeepOffCores { .. }) {
        match previous {
            Some(Step::KeptCoreSettings { after, .. }) => return contents(root).is_ok_and(|now| now == *after),
            Some(Step::WriteFile { path, content, .. }) if path == Path::new(cores::SYSTEM_CONF) => {
                return matches!(contents(root), Ok(Some(text)) if text == *content);
            }
            Some(Step::RemoveFile { path }) if path == Path::new(cores::SYSTEM_CONF) => return matches!(contents(root), Ok(None)),
            _ => {}
        }
    }
    ready(root, std::slice::from_ref(step))
}

/// Keep the file and its replacement in the same directory. A late
/// creation must win even after the helper has checked the request.
pub fn apply(root: &Path, before: Option<&str>, after: Option<&str>) -> Result<(), String> {
    use std::{io::Write as _, os::unix::fs::PermissionsExt as _};
    let path = conf_path(root);
    let check = || {
        if contents(root)?.as_deref() != before || after.is_some_and(|text| !cores::managed_system_conf(text)) {
            return Err(protected());
        }
        Ok(())
    };
    check()?;
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(text) = after {
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).map_err(failed)?;
        let mut next = tempfile::NamedTempFile::new_in(dir).map_err(failed)?;
        next.write_all(text.as_bytes()).map_err(failed)?;
        next.as_file().set_permissions(std::fs::Permissions::from_mode(0o644)).map_err(failed)?;
        if before.is_some()
            && let Some(label) = crate::fix::selinux_label(&path)
        {
            crate::fix::set_selinux_label(next.path(), &label);
        }
        check()?;
        if before.is_none() {
            next.persist_noclobber(&path).map_err(|e| failed(e.error))?;
        } else {
            next.persist(&path).map_err(|e| failed(e.error))?;
        }
    } else {
        std::fs::remove_file(&path).map_err(failed)?;
    }
    Ok(())
}

/// Every process's threads (the kernel's own and realtime ones aside)
/// kept off `kept`, or let back: the root step.
pub fn sweep_all(kept: &[usize], on: bool) -> cores::Swept {
    let pids: Vec<i32> = std::fs::read_dir("/proc").map(|d| d.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()).unwrap_or_default();
    let (online, plain) = (cores::online(), cores::plain());
    let how = if on { cores::Sweep::KeepOff { kept, plain: &plain, online: &online } } else { cores::Sweep::GiveBack { kept, plain: &plain, online: &online } };
    cores::sweep(&pids, how, &[])
}

/// `olo-doctor --keep-core [on|off]`; its exit status.
pub fn from_the_command_line(args: &[String]) -> i32 {
    let service = cores::system_conf_state(Path::new(cores::SYSTEM_CONF));
    if matches!(service, cores::SystemConf::Custom | cores::SystemConf::Unavailable) {
        eprintln!("olo-doctor: {}", protected());
        return 1;
    }
    let Some(kept) = cores::kept() else {
        println!("This computer has fewer than {} processors online: none is kept.", cores::FEWEST);
        return 0;
    };
    // (Activity Monitor's numbers and the kernel's differ by one: both.)
    let named = |cpus: &[usize]| format!("{} in Activity Monitor ({} to the kernel)", cores::activity_names(cpus), cores::format_list(cpus));
    let on = match args.first().map(String::as_str) {
        None => {
            if chosen(&olo_xdg::config_dir()) {
                println!("kept: one core, {}", named(&kept));
            } else {
                println!("kept: no core (turned off in Preferences, Performance, Scheduler)");
            }
            if let cores::SystemConf::Managed { kept, .. } = service {
                println!("the system's services: kept off {}", named(&kept));
            } else {
                println!("the system's services: may run anywhere");
            }
            return 0;
        }
        Some("on") => true,
        Some("off") => false,
        Some(word) => {
            eprintln!("olo-doctor: --keep-core takes on or off, not {word}");
            return 2;
        }
    };
    let Ok(steps) = plan(on, &kept, &cores::online(), service) else {
        eprintln!("olo-doctor: {}", protected());
        return 1;
    };
    if !steps.is_empty() {
        match helper::run_as_root(&steps, &mut |text| println!("  {text}")) {
            Err(e) => {
                eprintln!("olo-doctor: {e}");
                return 1;
            }
            Ok(results) => {
                if let Some(e) = results.into_iter().find_map(Result::err) {
                    eprintln!("olo-doctor: {e}");
                    return 1;
                }
            }
        }
    }
    if on {
        println!("The system's services are kept off one core, {}, now and at every start.", named(&kept));
    } else {
        println!("The system's services may run on every core again.");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_drop_in_is_written_once_and_removed_to_undo() {
        let scratch = crate::test_dir::new("doctor-kept-");
        let fs = scratch.path();
        let online: Vec<usize> = (0..16).collect();
        let path = conf_path(fs);
        let change = |on, kept| {
            let requested = steps(on, &[kept], &online, fs).unwrap();
            let [Step::KeptCoreSettings { before, after, .. }, Step::KeepOffCores { on: sweep, .. }] = &requested[..] else { panic!("{requested:?}") };
            assert_eq!(on, *sweep);
            apply(fs, before.as_deref(), after.as_deref()).unwrap();
        };
        assert!(steps(false, &[2], &online, fs).unwrap().is_empty());
        change(true, 2);
        assert!(steps(true, &[2], &online, fs).unwrap().is_empty());
        change(true, 3);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), cores::system_conf(&online, &[3]));
        change(false, 3);
        assert!(!path.exists());
    }

    #[test]
    fn a_later_service_setting_survives_fix_and_undo() {
        let scratch = crate::test_dir::new("doctor-kept-");
        let fs = scratch.path();
        let path = conf_path(fs);
        let online: Vec<usize> = (0..10).collect();
        let made = cores::system_conf(&online, &[9]);
        let custom = format!("{made}DefaultEnvironment=LLAMA_ARG_THREADS=7\n");
        let install = steps(true, &[9], &online, fs).unwrap();
        apply(fs, None, Some(&made)).unwrap();
        let remove = steps(false, &[9], &online, fs).unwrap();
        std::fs::write(&path, &custom).unwrap();
        assert!(steps(true, &[9], &online, fs).is_err());
        assert!(steps(false, &[9], &online, fs).is_err());
        for action in [install, remove] {
            let Step::KeptCoreSettings { before, after, .. } = &action[0] else { panic!() };
            assert!(apply(fs, before.as_deref(), after.as_deref()).is_err());
            assert!(apply(fs, after.as_deref(), before.as_deref()).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);
        }
    }
}
