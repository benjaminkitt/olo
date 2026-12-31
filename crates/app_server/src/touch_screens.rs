//! Display and contact ownership for physical and synthetic touch.

use smithay::{backend::input::TouchSlot, output::Output};

/// Devices that do not report a touch count, and input without a
/// physical device, have room for a full seat's contacts.
const DEFAULT_CONTACTS: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    Device(u64),
    Synthetic,
}

/// Look up a device by a borrowed name on the input path. Read its
/// connector and contact count only when it is registered.
#[cfg(feature = "udev")]
pub(crate) trait TouchDevice: smithay::backend::input::Device {
    fn touch_id(&self) -> &str;
    fn touch_info(&self) -> (Option<String>, usize);
    fn can_tap(&self) -> bool;
}

#[cfg(feature = "udev")]
pub(crate) fn device_info(device: &input::Device) -> (Option<String>, usize) {
    // SAFETY: this reads the udev device from the same context that
    // supplied this libinput device.
    let output = unsafe { device.udev_device() }
        .and_then(|udev| udev.property_value("WL_OUTPUT").and_then(|name| name.to_str()).filter(|name| !name.is_empty()).map(str::to_owned));
    let contacts = device.clone().touch_count().unwrap_or_default() as usize;
    (output, contacts)
}

#[cfg(feature = "udev")]
impl TouchDevice for input::Device {
    fn touch_id(&self) -> &str {
        self.sysname()
    }

    fn touch_info(&self) -> (Option<String>, usize) {
        device_info(self)
    }

    fn can_tap(&self) -> bool {
        self.config_tap_finger_count() > 0
    }
}

pub(crate) fn fallback_output<'a>(mut outputs: impl Iterator<Item = &'a Output>) -> Option<&'a Output> {
    let first = outputs.next()?;
    if first.name().starts_with("eDP") {
        Some(first)
    } else {
        outputs.find(|output| output.name().starts_with("eDP")).or(Some(first))
    }
}

#[derive(Debug)]
struct Screen {
    id: String,
    source: Source,
    connector: Option<String>,
    output: Option<Output>,
    capacity: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Route {
    Native,
    Pointer,
}

#[derive(Debug)]
pub(crate) struct Contact {
    pub(crate) source: Source,
    pub(crate) slot: TouchSlot,
    pub(crate) output: Option<Output>,
    pub(crate) route: Route,
    pub(crate) raw: TouchSlot,
    pub(crate) owner: Option<crate::swipe::Hand>,
}

#[derive(Debug)]
pub(crate) struct TouchScreens {
    screens: Vec<Screen>,
    contacts: Vec<Contact>,
    next_device: u64,
    next_slot: u32,
}

impl Default for TouchScreens {
    fn default() -> Self {
        Self { screens: Vec::new(), contacts: Vec::with_capacity(DEFAULT_CONTACTS), next_device: 0, next_slot: 0 }
    }
}

impl TouchScreens {
    /// Account for the hardware's contacts before it starts sending
    /// input. Raw slots, including a slotless device's None, are keys
    /// within a source. They do not determine how much room it needs.
    pub(crate) fn add(&mut self, id: &str, connector: Option<String>, capacity: usize) -> bool {
        if self.device(id).is_some() {
            return false;
        }
        let capacity = capacity.max(DEFAULT_CONTACTS);
        let needed = DEFAULT_CONTACTS + capacity + self.screens.iter().map(|screen| screen.capacity).sum::<usize>();
        if needed > self.contacts.capacity() && self.contacts.try_reserve_exact(needed - self.contacts.len()).is_err() {
            return false;
        }
        let source = Source::Device(self.next_device);
        self.next_device += 1;
        self.screens.push(Screen { id: id.to_owned(), source, connector, output: None, capacity });
        true
    }

    pub(crate) fn remove(&mut self, id: &str) -> Option<Source> {
        let index = self.screens.iter().position(|screen| screen.id == id)?;
        Some(self.screens.swap_remove(index).source)
    }

    pub(crate) fn clear_devices(&mut self) -> bool {
        let changed = !self.screens.is_empty();
        self.screens.clear();
        changed
    }

    pub(crate) fn device(&self, id: &str) -> Option<(Source, Option<&Output>)> {
        self.screens.iter().find(|screen| screen.id == id).map(|screen| (screen.source, screen.output.as_ref()))
    }

    pub(crate) fn resolve_outputs(&mut self, outputs: &[Output]) {
        let named: Vec<_> = outputs.iter().map(|output| (output.name(), output)).collect();
        let fallback = fallback_output(outputs.iter());
        for screen in &mut self.screens {
            screen.output = screen.connector.as_ref().and_then(|connector| named.iter().find(|(name, _)| name == connector).map(|(_, output)| *output)).or(fallback).cloned();
        }
    }

    pub(crate) fn drives(&self, output: &Output) -> bool {
        self.screens.iter().any(|screen| screen.output.as_ref() == Some(output))
    }

    /// Assign one nonnegative Wayland ID per active contact. It cannot
    /// collide with another device or with a synthetic slot.
    pub(crate) fn free_slot(&mut self) -> Option<TouchSlot> {
        if self.contacts.len() == self.contacts.capacity() {
            return None;
        }
        loop {
            let slot = TouchSlot::from(Some(self.next_slot));
            self.next_slot = self.next_slot.wrapping_add(1) & i32::MAX as u32;
            if !self.contacts.iter().any(|contact| contact.slot == slot) {
                return Some(slot);
            }
        }
    }

    pub(crate) fn contact(&self, source: Source, raw: TouchSlot) -> Option<&Contact> {
        self.contacts.iter().find(|contact| contact.source == source && contact.raw == raw)
    }

    pub(crate) fn begin(&mut self, source: Source, raw: TouchSlot, slot: TouchSlot, output: Option<Output>, route: Route) {
        self.contacts.push(Contact { source, raw, slot, output, route, owner: None });
    }

    pub(crate) fn synthetic_contact(&mut self, raw: TouchSlot) -> Option<&mut Contact> {
        self.contacts.iter_mut().find(|c| c.source == Source::Synthetic && c.raw == raw)
    }

    pub(crate) fn contacts(&self) -> &[Contact] {
        &self.contacts
    }

    pub(crate) fn end(&mut self, source: Source, raw: TouchSlot) -> Option<Contact> {
        let index = self.contacts.iter().position(|contact| contact.source == source && contact.raw == raw)?;
        Some(self.contacts.swap_remove(index))
    }

    pub(crate) fn has_contact(&self, matches: impl FnMut(&Contact) -> bool) -> bool {
        self.contacts.iter().any(matches)
    }

    pub(crate) fn forget(&mut self, mut matches: impl FnMut(&Contact) -> bool) {
        self.contacts.retain(|contact| !matches(contact));
    }
}
