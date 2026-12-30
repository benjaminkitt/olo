//! Give background builds less CPU time in Saver or as thermal headroom
//! runs short. Only a background job's own unit may be limited. Leave
//! existing quotas alone and release exactly the ones Olo installed.
use olo_system::{gpu_tuning::Followed, systemd};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub struct Budget {
    wanted: Arc<AtomicBool>,
    _watch: Option<olo_kit::watch::Watch>,
    /// The quota we installed can differ from today's if a core went offline.
    limited: BTreeMap<String, u64>,
    dirty: bool,
    state: Option<PathBuf>,
    quota: u64,
    read: crate::Weight,
    set: crate::SetWeight,
}

impl Budget {
    pub fn new() -> Self {
        let wanted = Arc::new(AtomicBool::new(false));
        let pressure = PathBuf::from("/run/olo-fans/pressure");
        let followed = Followed::path(Path::new("/"));
        let paths = [pressure.clone(), followed];
        let flag = wanted.clone();
        let real = !cfg!(test) && olo_system::env::at_the_computer();
        // Resolving the quota path creates the session's state folder.
        let state = real.then(|| olo_xdg::state_runtime_dir().join("background-power-quota.json"));
        let watch = if real {
            olo_kit::watch::follow(paths, move |_| {
                let hot = std::fs::read_to_string(&pressure).is_ok_and(|s| matches!(s.trim(), "background" | "hot"));
                let saving = Followed::load(Path::new("/")).is_some_and(|s| s.mode == "power-saver");
                flag.store(hot || saving, Ordering::Relaxed);
            })
        } else {
            None
        };
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        let mut budget = Self::with_units(state, cpus as u64 * 500_000, Box::new(systemd::user_cpu_quota), Box::new(systemd::set_user_cpu_quota));
        budget.wanted = wanted;
        budget._watch = watch;
        budget
    }

    fn with_units(state: Option<PathBuf>, quota: u64, read: crate::Weight, set: crate::SetWeight) -> Self {
        let limited = state
            .as_deref()
            .and_then(|path| olo_protocol::performance::read_regular(path).ok())
            .and_then(|data| {
                serde_json::from_str(&data).ok().or_else(|| {
                    // Older supervisors recorded the names alone.
                    let names = serde_json::from_str::<Vec<String>>(&data).ok()?;
                    Some(names.into_iter().map(|unit| (unit, quota)).collect())
                })
            })
            .unwrap_or_default();
        Self { wanted: Default::default(), _watch: None, limited, dirty: false, state, quota, read, set }
    }

    pub fn needed(&self) -> bool {
        self.wanted.load(Ordering::Relaxed) || self.pending()
    }

    pub fn pending(&self) -> bool {
        self.dirty || !self.limited.is_empty()
    }

    fn save(&mut self) -> std::io::Result<()> {
        if let Some(state) = &self.state {
            olo_xdg::replace_file(state, &serde_json::to_vec(&self.limited)?)?;
        }
        self.dirty = false;
        Ok(())
    }

    pub fn apply(&mut self, units: &[String]) {
        let wanted = self.wanted.load(Ordering::Relaxed);
        let before = self.limited.len();
        self.limited.retain(|unit, installed| {
            let keep = wanted && units.contains(unit);
            match (self.read)(unit) {
                Ok(Some(quota)) if quota == *installed => keep || (self.set)(unit, None).is_err(),
                Ok(None) if keep => {
                    // A restarted user manager may have lost its runtime settings.
                    let _ = (self.set)(unit, Some(*installed));
                    true
                }
                Ok(_) => false,
                Err(olo_system::Error::MethodError(name, ..)) if name.as_str() == "org.freedesktop.systemd1.NoSuchUnit" => false,
                // Keep ownership across a temporary failure so a later pass can restore it.
                Err(_) => true,
            }
        });
        self.dirty |= self.limited.len() != before;
        if wanted {
            for unit in units {
                if self.limited.contains_key(unit) || !matches!((self.read)(unit), Ok(None)) {
                    continue;
                }
                // Record the quota before installing it. If the manager
                // loses our reply we can still find and undo the change.
                self.limited.insert(unit.clone(), self.quota);
                if let Err(e) = self.save() {
                    self.limited.remove(unit);
                    tracing::warn!("supervisor: could not record a CPU quota for {unit}: {e}");
                    break;
                }
                let _ = (self.set)(unit, Some(self.quota));
            }
        }
        if self.dirty
            && let Err(e) = self.save()
        {
            tracing::warn!("supervisor: could not save the remaining CPU quotas: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Unit {
        quota: Arc<Mutex<Option<u64>>>,
        refusing: Arc<AtomicBool>,
    }

    impl Unit {
        fn open(&self, state: &Path, quota: u64) -> Budget {
            let (read, set) = (self.clone(), self.clone());
            Budget::with_units(
                Some(state.to_owned()),
                quota,
                Box::new(move |_| Ok(*read.quota.lock().unwrap())),
                Box::new(move |_, value| {
                    if set.refusing.load(Ordering::Relaxed) {
                        return Err(olo_system::Error::Failure("manager is restarting".into()));
                    }
                    *set.quota.lock().unwrap() = value;
                    Ok(())
                }),
            )
        }
    }

    #[test]
    fn a_pipe_in_place_of_the_quota_record_does_not_hold_up_startup() {
        let dir = crate::fixtures::scratch("olo-quota-");
        let state = dir.path().join("background-power-quota.json");
        let name = std::ffi::CString::new(state.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: name is a terminated path in this test's folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let writer = std::fs::File::options().read(true).write(true).open(&state).unwrap();
        let (send, done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let budget = Unit::default().open(&state, 500_000);
            send.send(budget.pending()).unwrap();
        });
        let result = done.recv_timeout(std::time::Duration::from_secs(4));
        drop(writer);
        assert_eq!(result, Ok(false));
        worker.join().unwrap();
    }

    #[test]
    fn an_unsaved_quota_cannot_survive_the_supervisor() {
        let dir = crate::fixtures::scratch("olo-quota-");
        let state = dir.path().join("record");
        std::fs::create_dir(&state).unwrap();
        let unit = Unit::default();
        let mut budget = unit.open(&state, 500_000);
        budget.wanted.store(true, Ordering::Relaxed);
        let build = ["build.service".to_owned()];
        budget.apply(&build);
        assert_eq!(*unit.quota.lock().unwrap(), None, "a restart would leave an unrecorded quota");
        std::fs::remove_dir(&state).unwrap();
        budget.apply(&build);
        assert_eq!(*unit.quota.lock().unwrap(), Some(500_000));
        unit.open(&state, 1_000_000).apply(&[]);
        assert_eq!(*unit.quota.lock().unwrap(), None, "the processor count changed across restart");
    }

    #[test]
    fn a_restarted_manager_recovers_missing_limits_and_keeps_its_own_quota() {
        let dir = crate::fixtures::scratch("olo-quota-");
        let state = dir.path().join("record");
        let unit = Unit::default();
        let mut budget = unit.open(&state, 500_000);
        budget.wanted.store(true, Ordering::Relaxed);
        let build = ["build.service".to_owned()];
        budget.apply(&build);
        *unit.quota.lock().unwrap() = None;
        budget.apply(&build);
        assert_eq!(*unit.quota.lock().unwrap(), Some(500_000));
        *unit.quota.lock().unwrap() = Some(750_000);
        budget.apply(&[]);
        assert_eq!(*unit.quota.lock().unwrap(), Some(750_000));
    }

    #[test]
    fn starting_disabled_retries_a_previous_builds_quota_release() {
        let dir = crate::fixtures::scratch("olo-quota-");
        let state = dir.path().join("record");
        std::fs::write(&state, br#"["build.service"]"#).unwrap();
        let unit = Unit::default();
        *unit.quota.lock().unwrap() = Some(500_000);
        let mut sup = crate::look_tests::supervisor_under(std::process::id() as i32, "", &dir.path().join("state"));
        sup.settings.lock().unwrap().enabled = false;
        sup.power_budget = unit.open(&state, 500_000);
        unit.refusing.store(true, Ordering::Relaxed);
        // The manager recovers before the next look. No other work comes
        // in until logout a minute later.
        let logout = std::time::Duration::from_secs(60);
        let mut elapsed = std::time::Duration::ZERO;
        let mut looks = 0;
        sup.run(|period| {
            looks += 1;
            if looks == 1 {
                assert_eq!(*unit.quota.lock().unwrap(), Some(500_000));
                unit.refusing.store(false, Ordering::Relaxed);
            }
            elapsed += period.unwrap_or(logout);
            elapsed >= logout
        });
        assert_eq!(*unit.quota.lock().unwrap(), None);
        assert_eq!(looks, 2, "a disabled Supervisor must rest once the quota is cleared");
        assert!(!unit.open(&state, 500_000).needed());
    }
}
