//! The daemon's guarded fill helper. Only the final command reads stdin.
//! An unsuccessful name search can report the focused editor's name.

use std::{
    io::Read,
    time::{Duration, Instant},
};

use olo_kit::commands::FieldLabel;
use olo_protocol::{Reply, Request, WindowInfo, screen_fill::SecretText};
use olo_screen_fill_wire::{Find, MAX_INPUT_BYTES, REFUSED_EXIT, Refusal, Report, Target};
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::{
    DIRECT_LIFECYCLE_LOCK_TIMEOUT, DIRECT_OWNER_LOCK_TIMEOUT, DirectScreenBefore, DirectScreenSnapshot, ScreenGen, atspi,
    find::plain,
    history, lock_direct_lifecycle, proc_start_ticks_of,
    screens::{self, Screen},
    snapshot_direct_screen_in, verify_direct_screen_locked,
};

const IPC_WAIT: Duration = Duration::from_secs(2);

fn label(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(240).collect()
}

#[derive(Deserialize)]
struct Probe {
    find: Option<Find>,
    actor: Option<String>,
}

#[derive(Deserialize)]
struct UsePin {
    guard: String,
    actor: String,
}

pub(crate) fn command(args: &[String]) -> Option<i32> {
    match args.first()?.as_str() {
        "fill-capabilities" => {
            println!("{}", olo_screen_fill_wire::CAPABILITY);
            Some(0)
        }
        "fill-target" => Some(target_command(&args[1..])),
        "fill-ready" => Some(ready_command(&args[1..])),
        "fill-guarded" => Some(fill_command(&args[1..])),
        "fill-end" => Some(end_command(&args[1..])),
        _ => None,
    }
}

fn send_report(report: Report) -> i32 {
    #[cfg(test)]
    if let Some(before_output) = BEFORE_FILL_OUTPUT.with(|slot| slot.take()) {
        before_output();
    }
    println!("{}", serde_json::json!(report));
    if report.reason.is_some() { REFUSED_EXIT } else { 0 }
}

struct FillScreen {
    screen: Screen,
    generation: ScreenGen,
    action_lease: Result<Option<screens::ActionLease>, String>,
}

impl FillScreen {
    fn capture(name: &str, lease_action: bool) -> Result<Self, Refusal> {
        if !screens::valid_name(name) {
            return Err(Refusal::FocusChanged);
        }
        let DirectScreenSnapshot { before, action_lease, lifecycle: _life } = snapshot_direct_screen_in(&screens::dir(), &history::root(), name, lease_action).map_err(|_| Refusal::FocusChanged)?;
        let DirectScreenBefore::Running(generation) = before.map_err(|_| Refusal::FocusChanged)? else { return Err(Refusal::FocusChanged) };
        let screen = screens::get(name).map_err(|_| Refusal::FocusChanged)?;
        if screen.pid != generation.pid || screen.started != generation.started || screen.launch_token != generation.launch_token || proc_start_ticks_of(screen.pid) != generation.start_ticks {
            return Err(Refusal::FocusChanged);
        }
        Ok(Self { screen, generation, action_lease })
    }

    fn record(&self, at: u64, actor: &str, reason: Option<Refusal>) -> std::io::Result<()> {
        let rt = screens::dir();
        let name = &self.screen.name;
        // Named transfers may spend 15 seconds dispatching, another 15
        // waiting for arrivals, and three placing the windows.
        let lifecycle = match lock_direct_lifecycle(&rt, name, DIRECT_LIFECYCLE_LOCK_TIMEOUT) {
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => lock_direct_lifecycle(&rt, name, Duration::from_secs(15))?,
            result => result?,
        };
        let before = DirectScreenBefore::Running(self.generation);
        if let Some(_life) = verify_direct_screen_locked(lifecycle, &rt, &history::root(), name, &before, DIRECT_OWNER_LOCK_TIMEOUT)? {
            history::record_fill(name, at, actor, reason);
        }
        Ok(())
    }

    fn finish(self, at: u64, actor: &str, reason: Option<Refusal>) {
        let name = self.screen.name.clone();
        let result = self.record(at, actor, reason);
        drop(self);
        if let Err(error) = result {
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr().lock(), "olo-screen: warning: couldn't record fill history for {name:?}: {error}");
        }
    }
}

fn target_command(args: &[String]) -> i32 {
    let [name, probe] = args else { return send_report(Report::refused(Refusal::FindRequired)) };
    let Ok(probe) = serde_json::from_str::<Probe>(probe) else { return send_report(Report::refused(Refusal::FindRequired)) };
    let at = history::now_ms();
    let Ok(captured) = FillScreen::capture(name, false) else { return send_report(Report::refused(Refusal::FocusChanged)) };
    match target(&captured.screen, probe.find.as_ref()) {
        Ok(target) => {
            println!("{}", serde_json::json!(target));
            0
        }
        Err(report) => {
            if let Some(actor) = probe.actor.as_deref() {
                #[cfg(test)]
                before_fill_record();
                captured.finish(at, actor, report.reason);
            }
            send_report(report)
        }
    }
}

fn ready_command(args: &[String]) -> i32 {
    let [name, pin] = args else { return send_report(Report::refused(Refusal::FocusChanged)) };
    let Ok(pin) = serde_json::from_str::<UsePin>(pin) else { return send_report(Report::refused(Refusal::FocusChanged)) };
    let at = history::now_ms();
    let Ok(captured) = FillScreen::capture(name, false) else { return send_report(Report::refused(Refusal::FocusChanged)) };
    let report = ready(&captured.screen, &pin.guard).err().map_or_else(Report::default, Report::refused);
    if let Some(reason) = report.reason {
        #[cfg(test)]
        before_fill_record();
        captured.finish(at, &pin.actor, Some(reason));
    }
    send_report(report)
}

fn fill_command(args: &[String]) -> i32 {
    fill_with_input(args, || std::io::stdin().lock())
}

pub(super) fn fill_with_input<R: Read>(args: &[String], input: impl FnOnce() -> R) -> i32 {
    let [name, pin] = args else { return send_report(Report::refused(Refusal::FocusChanged)) };
    let Ok(pin) = serde_json::from_str::<UsePin>(pin) else { return send_report(Report::refused(Refusal::FocusChanged)) };
    let at = history::now_ms();
    let Ok(captured) = FillScreen::capture(name, true) else { return send_report(Report::refused(Refusal::FocusChanged)) };
    let report = if matches!(&captured.action_lease, Ok(Some(_))) { type_input(&captured.screen, &pin.guard, input()) } else { Report::refused(Refusal::KeyboardGrabbed) };
    #[cfg(test)]
    if let Some(after_input) = AFTER_FILL_INPUT.with(|slot| slot.take()) {
        after_input();
    }
    // Finish the IPC while the shared lease is still held, then take
    // lifecycle only to verify and record the history entry.
    end(&captured.screen, &pin.guard);
    #[cfg(test)]
    before_fill_record();
    captured.finish(at, &pin.actor, report.reason);
    send_report(report)
}

#[cfg(test)]
thread_local! {
    pub(super) static AFTER_FILL_INPUT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_FILL_RECORD: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_FILL_OUTPUT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn before_fill_record() {
    if let Some(before) = BEFORE_FILL_RECORD.with(|slot| slot.take()) {
        before();
    }
}

fn end_command(args: &[String]) -> i32 {
    let [name, guard] = args else { return send_report(Report::refused(Refusal::FocusChanged)) };
    let Ok(screen) = screens::get(name) else { return send_report(Report::refused(Refusal::FocusChanged)) };
    end(&screen, guard);
    send_report(Report::default())
}

fn target(screen: &Screen, find: Option<&Find>) -> Result<Target, Report> {
    if let Some(find) = find {
        find.validate().map_err(Report::refused)?;
    }
    let windows = match screen.request_timeout(&Request::ListWindows, IPC_WAIT) {
        Ok(Reply::Windows { windows }) => windows,
        _ => return Err(Report::refused(Refusal::Unsupported)),
    };
    let mut chosen = windows.iter().filter(|w| match find {
        Some(find) => w.id == find.window,
        None => w.focused,
    });
    let window = chosen.next().ok_or_else(|| Report::refused(Refusal::WindowNotFocused))?;
    if chosen.next().is_some() {
        return Err(Report::refused(Refusal::Ambiguous));
    }
    // Pin before reading the field, so leaving and returning while the
    // provider answers invalidates the pin as well.
    let guard = match screen.request_timeout(&Request::ScreenFillBegin { window: window.id }, IPC_WAIT) {
        Ok(Reply::ScreenFillStarted { guard }) => guard,
        Ok(Reply::ScreenFillRefused { reason }) => return Err(Report::refused(reason)),
        _ => return Err(Report::refused(Refusal::Unsupported)),
    };
    let result = (|| {
        let labels = labels_of(screen, window, &windows).map_err(Report::refused)?;
        let field = matching_field(&labels, find).map_err(|reason| {
            let mut report = Report::refused(reason);
            if reason == Refusal::NoMatch && let Some(want) = find.and_then(|f| f.name.as_deref()) {
                let mut focused = labels.iter().filter(|field| field.focused);
                let want = plain(want);
                if let Some(name) = focused.next().and_then(|field| field.name.as_deref())
                    && focused.next().is_none()
                    && !name.trim().is_empty()
                    && !labels.iter().any(|field| field.name.as_ref().is_some_and(|text| plain(text).contains(&want)))
                {
                    report.focused_name = Some(label(name));
                }
            }
            report
        })?;
        ready(screen, &guard).map_err(Report::refused)?;
        Ok(Target { window: window.id, title: label(&window.title), role: field.role.clone(), name: label(field.name.as_deref().unwrap_or("")), guard: guard.clone() })
    })();
    if result.is_err() {
        end(screen, &guard);
    }
    result
}

fn labels_of(screen: &Screen, window: &WindowInfo, windows: &[WindowInfo]) -> Result<Vec<FieldLabel>, Refusal> {
    let pid = window.pid.and_then(|pid| u32::try_from(pid).ok()).ok_or(Refusal::WindowUnidentified)?;
    if let Some(labels) = window.surface.and_then(|surface| olo_kit::commands::field_labels(pid, surface)) {
        return Ok(labels);
    }
    // AT-SPI only names toplevels. No position, size or PID by itself
    // can bind a field in another window of the same program.
    if window.title.is_empty() {
        return Err(Refusal::WindowUnidentified);
    }
    if windows.iter().filter(|other| other.pid == window.pid).count() != 1 {
        return Err(Refusal::MultipleWindows);
    }
    let a11y = screen.a11y.as_deref().ok_or(Refusal::AccessibilityUnavailable)?;
    atspi::field_labels(a11y, pid, &window.title)
}

fn matching_field<'a>(labels: &'a [FieldLabel], find: Option<&Find>) -> Result<&'a FieldLabel, Refusal> {
    let mut matching = labels.iter().filter(|label| {
        find.map_or(label.focused, |find| {
            find.role.as_ref().is_none_or(|role| label.role.eq_ignore_ascii_case(role.trim()))
                && find.name.as_ref().is_none_or(|name| label.name.as_ref().is_some_and(|label| plain(label).contains(&plain(name))))
        })
    });
    let found = matching.next().ok_or(if find.is_some() { Refusal::NoMatch } else { Refusal::NoFocusedField })?;
    if matching.next().is_some() || labels.iter().filter(|label| label.focused).count() > 1 {
        return Err(Refusal::Ambiguous);
    }
    if !found.focused {
        return Err(Refusal::FieldNotFocused);
    }
    Ok(found)
}

fn ready(screen: &Screen, guard: &str) -> Result<(), Refusal> {
    let deadline = Instant::now() + IPC_WAIT;
    let request = Request::ScreenFillReady { guard: guard.into() };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Refusal::NoTextInput);
        }
        match screen.request_timeout(&request, left) {
            Ok(Reply::ScreenFillReady { ready: true }) => return Ok(()),
            Ok(Reply::ScreenFillReady { ready: false }) => std::thread::sleep(Duration::from_millis(15)),
            Ok(Reply::ScreenFillRefused { reason }) => return Err(reason),
            _ => return Err(Refusal::FocusChanged),
        }
    }
}

fn type_input(screen: &Screen, guard: &str, input: impl Read) -> Report {
    if let Err(reason) = ready(screen, guard) {
        return Report::refused(reason);
    }
    let mut text = Zeroizing::new(String::new());
    if input.take(MAX_INPUT_BYTES as u64 + 1).read_to_string(&mut text).is_err() || text.is_empty() || text.len() > MAX_INPUT_BYTES || text.chars().any(char::is_control) {
        return Report::refused(Refusal::InvalidInput);
    }
    let mut report = Report::default();
    for character in text.chars() {
        let request = Request::ScreenFillChunk { guard: guard.into(), text: SecretText(character.to_string()) };
        report.reason = match screen.request_timeout(&request, IPC_WAIT) {
            Ok(Reply::ScreenFillDispatched) => {
                report.confirmed += 1;
                continue;
            }
            Ok(Reply::ScreenFillRefused { reason }) => Some(reason),
            _ => Some(Refusal::DeliveryUnknown),
        };
        break;
    }
    report
}

fn end(screen: &Screen, guard: &str) {
    let _ = screen.request_timeout(&Request::ScreenFillEnd { guard: guard.into() }, IPC_WAIT);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guarded_find_needs_one_matching_field_with_the_keyboard() {
        let label = |name: &str, focused| FieldLabel { name: Some(name.into()), role: "PasswordInput".into(), focused };
        let args = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>();
        let find = Find::parse(&args(&["--window", "42", "--match", "PasswordInput:Sign-in password"])).unwrap();
        let good = label("Sign-in password", true);
        let other = label("Recovery password", false);
        assert_eq!(matching_field(&[good.clone(), other.clone()], Some(&find)), Ok(&good));
        assert_eq!(matching_field(&[other], Some(&find)), Err(Refusal::NoMatch));
        assert_eq!(matching_field(&[label("Sign-in password", false)], Some(&find)), Err(Refusal::FieldNotFocused));
        assert_eq!(matching_field(&[good, label("Confirm sign-in password", false)], Some(&find)), Err(Refusal::Ambiguous));
        assert_eq!(Find::parse(&args(&["--name", "Password"])), Err(Refusal::FindRequired));
    }

    #[test]
    fn a_guarded_fill_counts_only_acknowledged_characters_and_stops_on_refusal() {
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixListener,
        };

        const HANG_GUARD: Duration = Duration::from_secs(60);
        let dir = crate::test_dir::with_limit("olo-fill-", 107 - "/chunks.sock".len());
        let path = dir.path().join("chunks.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let screen = Screen {
            name: "qa".into(),
            wayland_display: "wayland-qa".into(),
            olo_socket: path.clone(),
            pid: 1,
            width: 800,
            height: 600,
            scale: 1.0,
            sound: false,
            started: 0,
            launch_token: None,
            bus: None,
            a11y: None,
        };
        let (done, received) = std::sync::mpsc::channel();
        let fake = std::thread::spawn(move || {
            let mut chunks = Vec::new();
            for reply in [Reply::ScreenFillReady { ready: true }, Reply::ScreenFillDispatched, Reply::ScreenFillRefused { reason: Refusal::FocusChanged }] {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                match serde_json::from_str(&line).unwrap() {
                    Request::ScreenFillReady { .. } => assert!(chunks.is_empty()),
                    Request::ScreenFillChunk { text, .. } => chunks.push(text.0.chars().next().unwrap()),
                    request => panic!("unexpected request {request:?}"),
                }
                let mut line = serde_json::to_vec(&reply).unwrap();
                line.push(b'\n');
                stream.write_all(&line).unwrap();
            }
            done.send(chunks).unwrap();
        });
        let report = type_input(&screen, "test-pin", "ΩЖA".as_bytes());
        let chunks = received.recv_timeout(HANG_GUARD).expect("fixture answered each expected socket request");
        fake.join().unwrap();
        assert_eq!(report, Report { confirmed: 1, reason: Some(Refusal::FocusChanged), focused_name: None });
        assert_eq!(chunks, ['Ω', 'Ж']);
    }
}
