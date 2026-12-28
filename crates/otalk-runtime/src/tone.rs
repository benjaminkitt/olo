//! Short cues travel with a committed input or timer event. Only the
//! foreground window owns a player.

use serde::{Deserialize, Serialize};

use crate::{
    Runtime,
    value::Value,
    vm::{Res, Vm, stop, too_much},
};

pub const MAX_TONES: usize = 16;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tone {
    pub wave: String,
    pub from: f64,
    pub to: f64,
    pub length_ms: i64,
    pub volume: f64,
    pub delay_ms: i64,
}

fn wave(name: &str) -> Result<(), String> {
    match name {
        "sine" | "triangle" | "square" | "noise" | "reed" => Ok(()),
        _ => Err("Choose sine, triangle, square, noise or reed for the tone.".into()),
    }
}

impl Tone {
    /// A leading stop command clears the preceding chord. It uses no voice.
    pub fn voices(batch: &[Self]) -> usize {
        batch.len() - usize::from(batch.first().is_some_and(|tone| tone.wave == "quiet"))
    }

    /// Drain a committed turn into a group of file handlers or timer wakes.
    /// A stop replaces the group and leaves room for all sixteen voices.
    pub fn merge(batch: &mut Vec<Self>, next: &mut Vec<Self>) {
        let Some(first) = next.first() else { return };
        let stop = first.wave == "quiet";
        if batch.is_empty() || stop {
            next.truncate(MAX_TONES + usize::from(stop));
            std::mem::swap(batch, next);
            next.clear();
        } else {
            let room = MAX_TONES.saturating_sub(Self::voices(batch));
            batch.extend(next.drain(..).take(room));
        }
    }

    fn quiet() -> Self {
        Self { wave: "quiet".into(), from: 0., to: 0., length_ms: 0, volume: 0., delay_ms: 0 }
    }

    /// The trusted player checks a worker's reply against these same bounds.
    pub fn validate(&self) -> Result<(), String> {
        if self.wave == "quiet" {
            if self.from == 0. && self.to == 0. && self.length_ms == 0 && self.volume == 0. && self.delay_ms == 0 {
                return Ok(());
            }
            return Err("A quiet command cannot carry a tone.".into());
        }
        wave(&self.wave)?;
        if !(35.0..=8000.0).contains(&self.from) || !(35.0..=8000.0).contains(&self.to) {
            return Err("Choose tone frequencies between 35 and 8,000 Hz.".into());
        }
        if !(1..=1200).contains(&self.length_ms) || !(0..=1200).contains(&self.delay_ms) {
            return Err("A tone lasts 1 to 1,200 ms and can start up to 1,200 ms later.".into());
        }
        if !(0.0..=1.0).contains(&self.volume) {
            return Err("Choose a tone volume between 0 and 1.".into());
        }
        Ok(())
    }
}

impl Vm {
    pub fn tone(&mut self, args: &[Value]) -> Res {
        self.may_write()?;
        if Tone::voices(&self.tones) >= MAX_TONES {
            return too_much("An event can request at most 16 tones.");
        }
        let name = args[0].as_str();
        wave(name).or_else(stop)?;
        self.charge(size_of::<Tone>() + name.len())?;
        let tone = Tone { wave: name.into(), from: args[1].as_num(), to: args[2].as_num(), length_ms: args[3].as_int(), volume: args[4].as_num(), delay_ms: args[5].as_int() };
        tone.validate().or_else(stop)?;
        self.tones.push(tone);
        Ok(Value::None)
    }

    pub fn quiet(&mut self) -> Res {
        // A candidate revision can pause during `on updated`. Only the
        // window that accepts it can stop the previous player's sound.
        if self.preparing {
            return Ok(Value::None);
        }
        self.charge(size_of::<Tone>() + 5)?;
        self.tones.clear();
        self.tones.push(Tone::quiet());
        Ok(Value::None)
    }

    pub fn finish_tones(&mut self, live: bool) {
        if self.tones.is_empty() {
            return;
        }
        if let Some(record) = &mut self.record {
            record.sounds += Tone::voices(&self.tones) as i64;
        }
        if !live || self.host.isolated() {
            self.tones.clear();
        }
    }
}

impl Runtime {
    /// Drain once after input or a task wake, before the next command.
    /// Cues are transient and never enter a view or window snapshot.
    pub fn take_tones(&mut self) -> Vec<Tone> {
        if !self.vm.tones.is_empty() && (self.checking || self.startup.pending() || self.vm.host.isolated() || self.vm.interrupt().is_err()) {
            self.vm.tones.clear();
        }
        std::mem::take(&mut self.vm.tones)
    }
}
