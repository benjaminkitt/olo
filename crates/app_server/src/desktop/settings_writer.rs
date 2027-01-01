//! One writer keeps the last settings requested while a save is on disk.
//! The loop never waits for a file. A clean exit drains outstanding saves.

use std::{
    io,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use olo_protocol::{ChromeSettings, Settings, browser::Engine};
use smithay::reexports::calloop::channel::Sender;
use tracing::warn;

#[cfg(test)]
pub(super) static SAVING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[derive(Clone, Copy)]
pub(crate) enum Choice {
    Chrome(bool),
    BrowserEngine(Engine),
}

impl Choice {
    pub(super) fn apply(self, settings: &mut Settings) {
        match self {
            Self::Chrome(use_installed) => settings.chrome = ChromeSettings { use_installed, ..Default::default() },
            Self::BrowserEngine(engine) => {
                settings.browser.engine = Some(engine);
                settings.browser.omitted.0 = false;
            }
        }
    }
}

#[derive(Default)]
struct Pending {
    next: Option<Box<Settings>>,
    choice: Option<(Choice, Sender<bool>)>,
    /// Saves queued before the loop sees the confirmation still have
    /// the old choice. Carry the saved choice into those writes too.
    confirmed: Option<Choice>,
}

pub(crate) struct Writer {
    writable: bool,
    pending: Arc<Mutex<Pending>>,
    worker: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    choosing: bool,
    pub(super) trials: Vec<super::DisplayTrial>,
}

impl std::fmt::Debug for Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writer").field("writable", &self.writable).field("choosing", &self.choosing).finish_non_exhaustive()
    }
}

impl Writer {
    pub(crate) fn new(writable: bool) -> Self {
        Self { writable, pending: Default::default(), worker: None, choosing: false, trials: Vec::new() }
    }

    pub(crate) fn rescue_modes(&self, modes: &mut std::collections::HashMap<String, olo_protocol::Mode>) {
        for trial in &self.trials {
            if let super::TrialField::Mode { tried, saved, waiting: false } = &trial.field
                && modes.get(&trial.key) == Some(tried)
            {
                if let Some(mode) = saved {
                    modes.insert(trial.key.clone(), mode.clone());
                } else {
                    modes.remove(&trial.key);
                }
            }
        }
    }

    pub(crate) fn save(&mut self, settings: &Settings) {
        if self.writable
            && let Err(e) = self.queue(settings, None)
        {
            warn!("could not schedule a settings save: {e}");
        }
    }

    pub(super) fn choose(&mut self, settings: &Settings, choice: Choice, tx: Sender<bool>) -> io::Result<()> {
        if !self.writable || self.choosing {
            return Err(io::Error::other("settings are read-only or another choice is pending"));
        }
        self.queue(settings, Some((choice, tx)))?;
        self.choosing = true;
        Ok(())
    }

    pub(super) fn choice_done(&mut self) {
        self.choosing = false;
        self.pending.lock().unwrap().confirmed = None;
    }

    fn queue(&mut self, settings: &Settings, choice: Option<(Choice, Sender<bool>)>) -> io::Result<()> {
        if self.worker.is_none() {
            let (wake, rx) = mpsc::channel();
            let (done, stopped) = mpsc::channel();
            let pending = self.pending.clone();
            std::thread::Builder::new().name("save-settings".into()).spawn(move || {
                for () in rx {
                    write_next(&pending);
                    #[cfg(test)]
                    SAVING.fetch_sub(1, std::sync::atomic::Ordering::Release);
                }
                let _ = done.send(());
            })?;
            self.worker = Some((wake, stopped));
        }
        let mut next = Box::new(settings.clone());
        // An unrelated edit can queue a full snapshot while Display is
        // asking. Only the confirmed mode and HDR choice may reach disk.
        self.trials.retain(|trial| trial.restore(&mut next.display));
        let mut pending = self.pending.lock().unwrap();
        if let Some(saved) = pending.confirmed {
            saved.apply(&mut next);
        }
        if choice.is_some() {
            pending.choice = choice;
        }
        if pending.next.replace(next).is_none() {
            #[cfg(test)]
            SAVING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.worker.as_ref().unwrap().0.send(()).map_err(|_| io::Error::other("settings writer stopped"))?;
        }
        Ok(())
    }
}

fn write_next(queue: &Mutex<Pending>) {
    let (mut next, choice) = {
        let mut pending = queue.lock().unwrap();
        (pending.next.take().unwrap(), pending.choice.take())
    };
    if let Some((choice, _)) = &choice {
        choice.apply(&mut next);
    }
    let saved = super::write_settings(*next);
    if let Err(e) = &saved {
        warn!(path = %super::config_path().display(), "could not save settings: {e}");
    }
    if let Some((choice, tx)) = choice {
        if saved.is_ok() {
            let mut pending = queue.lock().unwrap();
            pending.confirmed = Some(choice);
            if let Some(next) = pending.next.as_mut() {
                choice.apply(next);
            }
        }
        let _ = tx.send(saved.is_ok());
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some((wake, stopped)) = self.worker.take() {
            drop(wake);
            if let Err(e) = stopped.recv_timeout(Duration::from_secs(15)) {
                warn!("the settings writer did not finish before exit: {e}");
            }
        }
    }
}
