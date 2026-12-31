//! Interactive Post-Quantum Transition Wizard for Olo Doctor.
//!
//! Review the proposed system changes, replace keys and check the result.
//! Doctor keeps Undo for new SSH preferences. It never offers to reinstall
//! the invalid file that a repair replaced.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use olo_kit::words::of_said;
use olo_kit::{
    Child, ClickEvent, ClipboardItem, Cx, Element, ParentElement as _, ScrollHandle, Styled as _, View, WindowHandle, WindowOptions, canvas, clipboard, div, icons, metrics as m, px, style, theme,
    widgets::{Button, CheckBox, ScrollView, StringView, Tag, TextControl, TextField, button_row, text_field},
};
use zeroize::Zeroizing;

use crate::{
    checks::{Roots, Severity},
    fix::Step,
    helper::{FromHelper, Helper, ToHelper},
    pqc::{self, GeneratedSshKey, OsUpgrade, PqcAudit},
};

const TITLE: &str = "Post-Quantum Transition";
const WIDTH: f32 = 620.0;
const HEIGHT: f32 = 580.0;
const MIN_WIDTH: f32 = 440.0;
const MIN_HEIGHT: f32 = 360.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardStep {
    OsUpgrades,
    ManualItems,
    Summary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RunState {
    Running,
    Done,
    Failed(String),
}

pub enum Msg {
    Audited(PqcAudit),
    Helper(Option<FromHelper>),
    HelperEnded(Vec<String>, &'static str),
    DemoDone(String),
    Recorded(String),
    GoTo(WizardStep),
    ToggleUpgrade(String, bool),
    ApplySelected,
    GenerateSshKey,
    SshKeyReady(Result<GeneratedSshKey, String>),
    CopySshPub,
    GenerateWgPsk,
    CopyWgPsk,
    /// The clipboard has the key, or why it hasn't.
    WgPskCopied(Result<(), String>),
    OpenDiskBackup,
    ClearCopied(u64),
    Close,
}

pub struct PqcWizard {
    step: WizardStep,
    audit: Option<PqcAudit>,
    scanning: bool,
    selected: BTreeSet<String>,
    outcomes: BTreeMap<String, RunState>,
    progress: BTreeMap<String, String>,
    helper: Option<Helper>,
    helper_ready: bool,
    history: crate::applied::Pending,
    queued: Vec<(u64, String, Vec<Step>)>,
    running: BTreeMap<u64, String>,
    next_run: u64,
    scroll: ScrollHandle,
    // Step 2: SSH key replacement form
    ssh_name: Child<TextField>,
    ssh_comment: Child<TextField>,
    ssh_pass: Child<TextField>,
    generating_ssh: bool,
    generated_ssh: Option<GeneratedSshKey>,
    ssh_error: Option<String>,
    // Step 2: WireGuard 256-bit PSK generator
    generated_psk: Option<Zeroizing<String>>,
    wg_error: Option<String>,
    // Copy confirmation toast counter
    copied_tag: Option<(&'static str, u64)>,
    copy_seq: u64,
    on_finished: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl PqcWizard {
    /// Open the Post-Quantum Transition Wizard window.
    pub fn open(on_finished: Option<Arc<dyn Fn() + Send + Sync>>) -> WindowHandle<PqcWizard> {
        olo_kit::open_window(WindowOptions::new(TITLE, WIDTH, HEIGHT).min_size(MIN_WIDTH, MIN_HEIGHT).keep_size(TITLE), move |cx| {
            let default_comment = default_ssh_comment();
            let ssh_name = text_field(cx, |f| f.name("New SSH key filename").with_text("id_ed25519_pqc").hint("id_ed25519_pqc"));
            let ssh_comment = text_field(cx, |f| f.name("SSH key comment").with_text(default_comment).hint("user@host"));
            let ssh_pass = text_field(cx, |f| f.name("Passphrase (optional)").password(true).hint("Optional passphrase"));
            let mut w = PqcWizard {
                step: WizardStep::OsUpgrades,
                audit: None,
                scanning: false,
                selected: BTreeSet::new(),
                outcomes: BTreeMap::new(),
                progress: BTreeMap::new(),
                helper: None,
                helper_ready: false,
                history: crate::applied::Pending::default(),
                queued: Vec::new(),
                running: BTreeMap::new(),
                next_run: 0,
                scroll: ScrollHandle::new(),
                ssh_name,
                ssh_comment,
                ssh_pass,
                generating_ssh: false,
                generated_ssh: None,
                ssh_error: None,
                generated_psk: None,
                wg_error: None,
                copied_tag: None,
                copy_seq: 0,
                on_finished,
            };
            w.scan(cx);
            w
        })
    }

    fn scan(&mut self, cx: &mut Cx<Self>) {
        #[cfg(test)]
        if let Some(audit) = tests::AUDIT.get() {
            return self.audited(audit.clone(), cx);
        }
        if self.scanning {
            return;
        }
        self.scanning = true;
        let demo = crate::demo::on();
        cx.work(move || if demo { pqc::demo_audit() } else { pqc::audit(&Roots::real()) }, Msg::Audited);
        cx.invalidate();
    }

    fn audited(&mut self, audit: PqcAudit, cx: &mut Cx<Self>) {
        self.scanning = false;
        let first = self.audit.is_none();
        if first {
            for u in &audit.os_upgrades {
                if !matches!(u.severity, Severity::Suggestion) {
                    self.selected.insert(u.id.clone());
                }
            }
        } else {
            let valid: BTreeSet<&str> = audit.os_upgrades.iter().map(|u| u.id.as_str()).collect();
            self.selected.retain(|id| valid.contains(id.as_str()));
        }
        self.audit = Some(audit);
        cx.invalidate();
    }

    fn busy(&self) -> bool {
        !self.queued.is_empty() || !self.running.is_empty() || self.outcomes.values().any(|s| *s == RunState::Running)
    }

    fn apply_selected(&mut self, cx: &mut Cx<Self>) {
        let Some(audit) = &self.audit else { return };
        let chosen: Vec<OsUpgrade> = audit.os_upgrades.iter().filter(|u| self.selected.contains(&u.id) && self.outcomes.get(&u.id) != Some(&RunState::Running)).cloned().collect();
        if chosen.is_empty() {
            return;
        }
        let demo = crate::demo::on();
        for u in chosen {
            if !self.history.dispatch_fix(&u.id, &u.title, &u.fix) {
                continue;
            }
            self.outcomes.insert(u.id.clone(), RunState::Running);
            if demo {
                let to = cx.messenger();
                let id = u.id.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(450));
                    to.send(Msg::DemoDone(id));
                });
            } else {
                self.as_root(u.id, u.fix.steps, cx);
            }
        }
        cx.invalidate();
    }

    fn as_root(&mut self, id: String, steps: Vec<Step>, cx: &mut Cx<Self>) {
        if self.helper.is_none() {
            let to = cx.messenger();
            match Helper::for_window(move |m| {
                to.send(Msg::Helper(m));
            }) {
                Ok(h) => {
                    self.helper = Some(h);
                    self.helper_ready = false;
                }
                Err(e) => {
                    self.history.end(&id, cx);
                    self.outcomes.insert(id, RunState::Failed(e.into()));
                    return cx.invalidate();
                }
            }
        }
        self.next_run += 1;
        self.queued.push((self.next_run, id, steps));
        self.send_queued(cx);
    }

    fn send_queued(&mut self, cx: &mut Cx<Self>) {
        if !self.helper_ready {
            return;
        }
        let Some(h) = &self.helper else { return };
        for (run, id, steps) in self.queued.drain(..) {
            match h.submit(&ToHelper::Run { id: run, steps }) {
                Ok(()) => {
                    self.running.insert(run, id);
                }
                Err(why) => {
                    self.history.end(&id, cx);
                    self.outcomes.insert(id, RunState::Failed(why));
                }
            }
        }
    }

    fn heard(&mut self, m: Option<FromHelper>, cx: &mut Cx<Self>) {
        match m {
            Some(FromHelper::Ready) => {
                self.helper_ready = true;
                self.send_queued(cx);
            }
            Some(FromHelper::Progress { id, text }) => {
                if let Some(fid) = self.running.get(&id) {
                    self.progress.insert(fid.clone(), text);
                }
            }
            Some(FromHelper::Done { id, results, undo, kept }) => {
                if let Some(fid) = self.running.remove(&id) {
                    self.progress.remove(&fid);
                    let outcome = match results.iter().find_map(|r| r.as_ref().err()) {
                        Some(e) => RunState::Failed(e.clone()),
                        None if results.is_empty() => RunState::Failed(olo_kit::en!("the request failed").into()),
                        None => RunState::Done,
                    };
                    if outcome == RunState::Done
                        && !crate::demo::on()
                        && let Some(mut entry) = self.history.take_entry(&fid)
                    {
                        entry.at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                        entry.undo = undo;
                        entry.kept = kept;
                        cx.work(
                            move || {
                                if let Err(e) = crate::applied::add(entry) {
                                    tracing::warn!("doctor: what undoes {fid} couldn't be kept: {e}");
                                }
                                fid
                            },
                            Msg::Recorded,
                        );
                    } else {
                        self.recorded(fid, outcome, cx);
                    }
                }
            }
            None => {
                let helper = self.helper.take();
                let ready = std::mem::take(&mut self.helper_ready);
                let left: Vec<String> = self.queued.drain(..).map(|(_, id, _)| id).chain(std::mem::take(&mut self.running).into_values()).collect();
                if !left.is_empty() {
                    cx.work(move || Helper::window_error(helper, ready), move |why| Msg::HelperEnded(left, why));
                }
            }
        }
        cx.invalidate();
    }

    fn recorded(&mut self, id: String, outcome: RunState, cx: &mut Cx<Self>) {
        self.history.end(&id, cx);
        self.outcomes.insert(id, outcome);
        if !self.busy() {
            if let Some(cb) = &self.on_finished {
                cb();
            }
            self.scan(cx);
        }
        cx.invalidate();
    }

    fn note_copied(&mut self, tag: &'static str, cx: &mut Cx<Self>) {
        self.copy_seq += 1;
        let seq = self.copy_seq;
        self.copied_tag = Some((tag, seq));
        cx.after(Duration::from_secs(3), Msg::ClearCopied(seq));
        cx.invalidate();
    }

    fn step_bar(&self) -> Element {
        let p = theme::palette();
        let steps = [(WizardStep::OsUpgrades, "1. OS Upgrades"), (WizardStep::ManualItems, "2. Keys & Tunnels"), (WizardStep::Summary, "3. Verification")];
        let mut bar = div().flex().flex_wrap().items_center().gap(px(m::SPACING));
        for (s, label) in steps {
            let active = self.step == s;
            let done = (self.step as u8) > (s as u8);
            let ink = style::card_ink(&p);
            let fg = if active {
                style::c(p.control_text)
            } else if done {
                style::c(p.hue_text(olo_theme::Hue::Green))
            } else {
                ink.dim
            };
            bar = bar.child(StringView::new(label).bold(active).color(fg));
        }
        bar
    }

    fn body_os_upgrades(&self, audit: &PqcAudit, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let ink = style::card_ink(&p);
        let green = style::c(p.hue_text(olo_theme::Hue::Green));
        let mut col = div().flex().flex_col().gap(px(m::SECTION)).p(px(m::SPACING));

        // 1. Actionable OS-level upgrades first (above the fold, matching Step 1's title)
        let mut os_card = panel().gap(px(m::STACK));
        for item in &audit.ssh_manual {
            os_card = os_card.child(StringView::new(of_said(&item.name)).bold(true).wrap(true).color(ink.text)).child(StringView::new(of_said(&item.detail)).wrap(true).color(ink.dim));
        }
        if audit.os_upgrades.is_empty() && audit.ssh_manual.is_empty() {
            os_card = os_card.child(StringView::new("OS-Level Hardening").bold(true).color(ink.text)).child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(m::MARK_GAP))
                    .child(check_mark_box(green))
                    .child(StringView::new("All automatic OS-level post-quantum upgrades are already in place.").wrap(true).color(ink.text)),
            );
        } else if !audit.os_upgrades.is_empty() {
            os_card =
                os_card.child(StringView::new("Recommended OS-Level Upgrades").bold(true).color(ink.text)).child(StringView::new("Choose the system upgrades to apply now.").wrap(true).color(ink.dim));
            for u in &audit.os_upgrades {
                let id = u.id.clone();
                let checked = self.selected.contains(&u.id);
                let state = self.outcomes.get(&u.id);
                let running = state == Some(&RunState::Running);
                let tag_fill = p.hue(match u.severity {
                    Severity::Critical => olo_theme::Hue::Red,
                    Severity::Problem => olo_theme::Hue::Orange,
                    Severity::Advice => olo_theme::Hue::Blue,
                    Severity::Suggestion => olo_theme::Hue::Green,
                });
                let status_line: Option<Element> = match state {
                    Some(RunState::Running) => Some(div().child(StringView::new(of_said(self.progress.get(&u.id).map_or("Applying…", String::as_str))).wrap(true).color(ink.dim))),
                    Some(RunState::Done) => Some(div().flex().items_start().gap(px(m::MARK_GAP)).child(check_mark_box(green)).child(StringView::new("Applied.").color(ink.text))),
                    Some(RunState::Failed(e)) => Some(div().child(StringView::new(of_said(e)).wrap(true).color(style::c(p.failure)))),
                    None => None,
                };
                let cb = CheckBox::new(of_said(&u.title), checked)
                    .id(format!("pqc-choose-{}", u.id))
                    .mark_only()
                    .height(style::line_row(style::PLAIN_SIZE))
                    .enabled(!running)
                    .on_toggle(cx.listener(move |_, on: &bool, cx| cx.send(Msg::ToggleUpgrade(id.clone(), *on))));
                os_card = os_card.child(
                    div().flex().items_start().gap(px(m::MARK_GAP)).child(cb).child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .flex()
                                    .items_start()
                                    .gap(px(m::TIGHT))
                                    .child(Tag::new(u.severity.label()).fill(tag_fill).beside_paragraph(style::PLAIN_SIZE))
                                    .child(div().flex_1().min_w_0().child(StringView::new(of_said(&u.title)).bold(true).wrap(true).color(ink.text))),
                            )
                            .child(StringView::new(of_said(&u.summary)).wrap(true).color(ink.dim))
                            .children(status_line),
                    ),
                );
            }
        }
        col = col.child(os_card);

        // 2. Preview of user-input items waiting in Step 2
        if audit.has_manual_items() {
            let mut items = Vec::new();
            items.extend(audit.ssh_manual.iter().map(|item| of_said(&item.name)));
            if !audit.weak_ssh_keys.is_empty() {
                items.push(olo_kit::words::grouped_count(audit.weak_ssh_keys.len() as u64, "1 weak local SSH key", "{n} weak local SSH keys"));
            }
            if audit.user_ssh_kex_override.is_some() {
                items.push(olo_kit::words::tr("~/.ssh/config classical-only KexAlgorithms override").into());
            }
            if !audit.weak_wireguard.is_empty() {
                items.push(olo_kit::words::grouped_count(audit.weak_wireguard.len() as u64, "1 WireGuard tunnel without a pre-shared key", "{n} WireGuard tunnels without a pre-shared key"));
            }
            if !audit.weak_luks.is_empty() {
                items.push(olo_kit::words::grouped_count(audit.weak_luks.len() as u64, "1 128-bit LUKS volume", "{n} 128-bit LUKS volumes"));
            }
            col = col.child(panel().gap(px(m::TIGHT)).child(StringView::new("Check in step 2").bold(true).color(ink.text)).child(StringView::new(items.join(", ")).wrap(true).color(ink.dim)));
        }

        // 3. Olo Built-in PQC status (already upgraded automatically)
        let mut olo_card = panel().gap(px(m::TIGHT)).child(StringView::new("Olo’s Post-Quantum Encryption").bold(true).wrap(true).color(ink.text));
        for layer in &audit.olo_protected {
            olo_card = olo_card.child(
                div().flex().items_start().gap(px(m::MARK_GAP)).child(check_mark_box(green)).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(StringView::new(of_said(&layer.name)).bold(true).wrap(true).color(ink.text))
                        .child(StringView::new(of_said(&layer.detail)).wrap(true).color(ink.dim)),
                ),
            );
        }
        col = col.child(olo_card);
        col
    }

    fn body_manual_items(&self, audit: &PqcAudit, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let ink = style::card_ink(&p);
        let green = style::c(p.hue_text(olo_theme::Hue::Green));
        let mut col = div().flex().flex_col().gap(px(m::SECTION)).p(px(m::SPACING));

        if !audit.has_manual_items() && self.generated_ssh.is_none() && self.generated_psk.is_none() {
            col = col.child(
                panel()
                    .gap(px(m::TIGHT))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(m::MARK_GAP))
                            .child(check_mark_box(green))
                            .child(StringView::new("No manual key or tunnel migrations are required.").bold(true).wrap(true).color(ink.text)),
                    )
                    .child(StringView::new("No weak RSA/DSA SSH keys in ~/.ssh, WireGuard tunnels without pre-shared keys, or 128-bit LUKS volumes were found. You can still generate a fresh Ed25519 SSH key or 256-bit WireGuard pre-shared key below if you want one.").wrap(true).color(ink.dim)),
            );
        }

        for item in &audit.ssh_manual {
            col = col.child(
                panel().gap(px(m::TIGHT)).child(StringView::new(of_said(&item.name)).bold(true).wrap(true).color(ink.text)).child(StringView::new(of_said(&item.detail)).wrap(true).color(ink.dim)),
            );
        }

        // 1. SSH Key Replacement Card
        let mut ssh_card = panel().gap(px(m::TIGHT)).child(StringView::new("SSH Key Rotation").bold(true).color(ink.text));
        if audit.weak_ssh_keys.is_empty() {
            ssh_card = ssh_card.child(StringView::new("No weak DSA or RSA < 3072-bit keys were found in ~/.ssh.").wrap(true).color(ink.dim));
        } else {
            for k in &audit.weak_ssh_keys {
                ssh_card = ssh_card.child(StringView::new(olo_kit::tr!("• {} ({}). {}", k.path, of_said(&k.algorithm), of_said(&k.reason))).wrap(true).color(ink.text));
            }
        }
        if let Some(line) = &audit.user_ssh_kex_override {
            ssh_card =
                ssh_card.child(StringView::new(olo_kit::tr!("• ~/.ssh/config sets `{}`. Remove this line or prepend `{}`.", line, "mlkem768x25519-sha256")).wrap(true).color(style::c(p.failure)));
        }
        let divider = olo_kit::widgets::divider_for(&["Filename", "Comment", "Passphrase"]).max(96.0);
        ssh_card = ssh_card
            .child(div().pt(px(m::TIGHT)).child(TextControl::new(cx, &self.ssh_name).label("Filename").divider(divider)))
            .child(TextControl::new(cx, &self.ssh_comment).label("Comment").divider(divider))
            .child(TextControl::new(cx, &self.ssh_pass).label("Passphrase").divider(divider));
        if let Some(err) = &self.ssh_error {
            ssh_card = ssh_card.child(StringView::new(err).wrap(true).color(style::c(p.failure)));
        }
        let mut ssh_actions = div().flex().flex_wrap().items_center().gap(px(m::SPACING)).pt(px(m::TIGHT)).child(
            Button::new(if self.generating_ssh { "Generating…" } else { "Generate Ed25519 Key" })
                .id("pqc-gen-ssh")
                .enabled(!self.generating_ssh)
                .on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::GenerateSshKey))),
        );
        if self.generated_ssh.is_some() {
            let copied = self.copied_tag.is_some_and(|(t, _)| t == "ssh");
            ssh_actions =
                ssh_actions.child(Button::new(if copied { "Copied Public Key" } else { "Copy Public Key" }).id("pqc-copy-ssh").on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::CopySshPub))));
        }
        ssh_card = ssh_card.child(ssh_actions);
        if let Some(key) = &self.generated_ssh {
            ssh_card = ssh_card
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(m::MARK_GAP))
                        .pt(px(2.0))
                        .child(check_mark_box(green))
                        .child(div().flex_1().min_w_0().child(StringView::new(olo_kit::tr!("Saved to {} ({})", key.private_path.display(), key.fingerprint)).wrap(true).color(ink.text))),
                )
                .child(code_box(&key.public_openssh))
                .child(StringView::new("Add this public key to GitHub and your remote servers, verify login, then retire the old weak key.").wrap(true).color(ink.dim));
        }
        col = col.child(ssh_card);

        // 2. WireGuard 256-bit Pre-Shared Key Card
        let mut wg_card = panel().gap(px(m::TIGHT)).child(StringView::new("WireGuard Quantum-Resistant Pre-Shared Keys").bold(true).color(ink.text));
        if audit.weak_wireguard.is_empty() {
            wg_card = wg_card.child(StringView::new("No WireGuard tunnels missing PresharedKey were detected.").wrap(true).color(ink.dim));
        } else {
            for w in &audit.weak_wireguard {
                let peers = olo_kit::words::grouped_count(
                    w.peers_missing_psk as u64,
                    "1 peer has no 256-bit PresharedKey. Add the same PresharedKey line under [Peer] on both ends.",
                    "{n} peers have no 256-bit PresharedKey. Add the same PresharedKey line under [Peer] on both ends.",
                );
                wg_card = wg_card.child(StringView::new(olo_kit::tr!("• {} ({}). {}", w.name, w.path, peers)).wrap(true).color(ink.text));
            }
        }
        if let Some(err) = &self.wg_error {
            wg_card = wg_card.child(StringView::new(err).wrap(true).color(style::c(p.failure)));
        }
        let mut wg_actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(m::SPACING))
            .pt(px(m::TIGHT))
            .child(Button::new("Generate 256-Bit Pre-Shared Key").id("pqc-gen-wg").on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::GenerateWgPsk))));
        if self.generated_psk.is_some() {
            let copied = self.copied_tag.is_some_and(|(t, _)| t == "wg");
            wg_actions = wg_actions
                .child(Button::new(if copied { "Copied (Clears in 45 s)" } else { "Copy Secret PSK" }).id("pqc-copy-wg").on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::CopyWgPsk))));
        }
        wg_card = wg_card.child(wg_actions);
        if let Some(psk) = &self.generated_psk {
            wg_card = wg_card
                .child(code_box(&format!("PresharedKey = {}", psk.as_str())))
                .child(StringView::new("Paste this exact line into the [Peer] section on both this computer and the remote WireGuard peer.").wrap(true).color(ink.dim));
        }
        col = col.child(wg_card);

        // 3. LUKS Disk Encryption Card (shown when weak LUKS volumes exist)
        if !audit.weak_luks.is_empty() {
            let mut luks_card = panel().gap(px(m::TIGHT)).child(StringView::new("Disk Encryption (LUKS → AES-256-XTS)").bold(true).color(ink.text));
            for l in &audit.weak_luks {
                luks_card = luks_card.child(StringView::new(format!("• {} · {}", l.name, of_said(&l.detail))).wrap(true).color(ink.text));
            }
            luks_card = luks_card
                .child(
                    StringView::new(format!(
                        "{}\n1. {}\n2. {}\n   sudo cryptsetup reencrypt --cipher aes-xts-plain64 --key-size 512 --pbkdf argon2id /dev/<partition>",
                        olo_kit::words::tr("Upgrading an encrypted disk from 128-bit to 256-bit AES-XTS (512-bit XTS key + Argon2id) must be done carefully after a verified backup:"),
                        olo_kit::words::tr("Back up with Olo DiskBackup first."),
                        olo_kit::words::tr("Boot from a Fedora live USB and run:"),
                    ))
                    .wrap(true)
                    .color(ink.dim),
                )
                .child(div().pt(px(m::TIGHT)).child(Button::new("Open DiskBackup").id("pqc-open-backup").on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::OpenDiskBackup)))));
            col = col.child(luks_card);
        }
        col
    }

    fn body_summary(&self, audit: &PqcAudit) -> Element {
        let p = theme::palette();
        let ink = style::card_ink(&p);
        let green = style::c(p.hue_text(olo_theme::Hue::Green));
        let amber = style::c(p.hue_text(olo_theme::Hue::Orange));
        let mut col = div().flex().flex_col().gap(px(m::SECTION)).p(px(m::SPACING));

        // Remaining items first so anything still needing attention surfaces immediately.
        if !audit.os_upgrades.is_empty() || audit.has_manual_items() {
            let mut rem = panel().gap(px(m::TIGHT)).child(StringView::new("Remaining Items").bold(true).color(amber));
            for u in &audit.os_upgrades {
                rem = rem.child(StringView::new(olo_kit::tr!("• {} (not applied)", of_said(&u.title))).wrap(true).color(ink.text));
            }
            for item in &audit.ssh_manual {
                rem = rem.child(StringView::new(of_said(&item.name)).bold(true).wrap(true).color(ink.text)).child(StringView::new(of_said(&item.detail)).wrap(true).color(ink.dim));
            }
            for k in &audit.weak_ssh_keys {
                rem = rem.child(StringView::new(olo_kit::tr!("• {} ({}). Retire this key once its replacement is in use.", k.path, of_said(&k.algorithm))).wrap(true).color(ink.text));
            }
            for w in &audit.weak_wireguard {
                rem = rem.child(StringView::new(olo_kit::tr!("• WireGuard {}. Add PresharedKey at both ends of the tunnel.", w.name)).wrap(true).color(ink.text));
            }
            for l in &audit.weak_luks {
                rem = rem.child(StringView::new(olo_kit::tr!("• LUKS {} ({}). Back up the volume before encrypting it again offline.", l.name, of_said(&l.detail))).wrap(true).color(ink.text));
            }
            col = col.child(rem);
        }

        let mut ok_card = panel().gap(px(m::TIGHT)).child(StringView::new("Protected Layers").bold(true).color(ink.text));
        for layer in audit.olo_protected.iter().chain(audit.os_protected.iter()) {
            ok_card = ok_card.child(
                div().flex().items_start().gap(px(m::MARK_GAP)).child(check_mark_box(green)).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(StringView::new(of_said(&layer.name)).bold(true).wrap(true).color(ink.text))
                        .child(StringView::new(of_said(&layer.detail)).wrap(true).color(ink.dim)),
                ),
            );
        }
        col = col.child(ok_card);

        let mut ext = panel().gap(px(m::TIGHT)).child(StringView::new("Protocols Set by Other Providers").bold(true).wrap(true).color(ink.text));
        for e in &audit.external_standards {
            ext = ext.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(StringView::new(of_said(&e.name)).bold(true).wrap(true).color(ink.text))
                    .child(StringView::new(of_said(&e.detail)).wrap(true).color(ink.dim)),
            );
        }
        col = col.child(ext);
        col
    }
}

impl View for PqcWizard {
    type Message = Msg;

    fn close_requested(&mut self, _: &mut Cx<Self>) -> bool {
        self.history.close_requested()
    }

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Audited(a) => self.audited(a, cx),
            Msg::Helper(m) => self.heard(m, cx),
            Msg::HelperEnded(left, why) => {
                for id in left {
                    self.history.end(&id, cx);
                    self.progress.remove(&id);
                    self.outcomes.insert(id, RunState::Failed(why.into()));
                }
                cx.invalidate();
            }
            Msg::Recorded(id) => self.recorded(id, RunState::Done, cx),
            Msg::DemoDone(id) => {
                self.history.end(&id, cx);
                self.outcomes.insert(id.clone(), RunState::Done);
                if let Some(a) = &mut self.audit {
                    if let Some(pos) = a.os_upgrades.iter().position(|u| u.id == id) {
                        let done = a.os_upgrades.remove(pos);
                        a.os_protected.push(pqc::ProtectedLayer { name: done.title, detail: done.summary });
                    }
                    self.selected.remove(&id);
                }
                cx.invalidate();
            }
            Msg::GoTo(step) => {
                self.step = step;
                self.scroll = ScrollHandle::new();
                if step == WizardStep::Summary && !crate::demo::on() {
                    self.scan(cx);
                }
                cx.invalidate();
            }
            Msg::ToggleUpgrade(id, on) => {
                if on {
                    self.selected.insert(id);
                } else {
                    self.selected.remove(&id);
                }
                cx.invalidate();
            }
            Msg::ApplySelected => self.apply_selected(cx),
            Msg::GenerateSshKey => {
                if self.generating_ssh {
                    return;
                }
                let name = self.ssh_name.read(cx).text().to_owned();
                let comment = self.ssh_comment.read(cx).text().to_owned();
                let pass = self.ssh_pass.read(cx).text().to_owned();
                self.generating_ssh = true;
                self.ssh_error = None;
                let demo = crate::demo::on();
                cx.work(
                    move || {
                        let dir =
                            if demo { PathBuf::from(format!("/var/tmp/olo-pqc-wizard-demo-{}", std::process::id())) } else { PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".ssh") };
                        pqc::generate_ed25519_ssh_key(&dir, &name, &comment, &pass)
                    },
                    Msg::SshKeyReady,
                );
                cx.invalidate();
            }
            Msg::SshKeyReady(res) => {
                self.generating_ssh = false;
                match res {
                    Ok(key) => {
                        self.generated_ssh = Some(key);
                        self.ssh_error = None;
                    }
                    Err(e) => self.ssh_error = Some(e),
                }
                cx.invalidate();
            }
            Msg::CopySshPub => {
                if let Some(key) = &self.generated_ssh {
                    clipboard::write(ClipboardItem::new_string(key.public_openssh.clone()));
                    self.note_copied("ssh", cx);
                }
            }
            Msg::GenerateWgPsk => match pqc::generate_wireguard_psk() {
                Ok(psk) => {
                    self.generated_psk = Some(psk);
                    self.wg_error = None;
                    cx.invalidate();
                }
                Err(e) => {
                    self.wg_error = Some(e);
                    cx.invalidate();
                }
            },
            Msg::CopyWgPsk => {
                if let Some(psk) = &self.generated_psk {
                    let to = cx.messenger();
                    olo_kit::copy::secret(psk.as_str(), Duration::from_secs(45), move |went| _ = to.send(Msg::WgPskCopied(went.map_err(|e| e.to_string()))));
                }
            }
            Msg::WgPskCopied(Ok(())) => {
                self.wg_error = None;
                self.note_copied("wg", cx);
            }
            Msg::WgPskCopied(Err(e)) => {
                self.wg_error = Some(olo_kit::tr!("“{}” couldn’t be copied: {}.", "PresharedKey", e));
                cx.invalidate();
            }
            Msg::OpenDiskBackup => {
                let argv: Vec<std::ffi::OsString> = [std::ffi::OsString::from("olo-diskbackup")].into_iter().collect();
                let _ = olo_xdg::open::spawn(&argv);
            }
            Msg::ClearCopied(seq) => {
                if self.copied_tag.is_some_and(|(_, s)| s == seq) {
                    self.copied_tag = None;
                    cx.invalidate();
                }
            }
            Msg::Close if !self.history.close_requested() => {}
            Msg::Close => {
                if let Some(cb) = &self.on_finished {
                    cb();
                }
                cx.close_window();
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let icon = canvas(|g, b| {
            icons::paint(g, style::snap_centred(g, b.center(), 32.0, 32.0), "doctor");
        })
        .paint_key(style::key("pqc-wizard-icon"))
        .size(px(32.0))
        .flex_shrink_0();

        let header = div()
            .flex()
            .items_center()
            .gap(px(m::SPACING))
            .child(icon)
            .child(div().flex_1().min_w_0().flex().flex_col().gap(px(2.0)).child(StringView::new("Post-Quantum Cryptography Transition").bold(true).wrap(true)).child(self.step_bar()));

        let content = match &self.audit {
            None => div().p(px(m::SPACING)).child(StringView::new("Auditing system cryptography…").dim(true)),
            Some(audit) => match self.step {
                WizardStep::OsUpgrades => self.body_os_upgrades(audit, cx),
                WizardStep::ManualItems => self.body_manual_items(audit, cx),
                WizardStep::Summary => self.body_summary(audit),
            },
        };

        let busy = self.busy();
        let pending_selected = self.audit.as_ref().map_or(0, |a| a.os_upgrades.iter().filter(|u| self.selected.contains(&u.id)).count());

        let footer = match self.step {
            WizardStep::OsUpgrades => {
                let mut right = button_row();
                if pending_selected > 0 {
                    right = right
                        .child(
                            Button::new(if busy { "Applying…" } else { "Apply Selected Upgrades" })
                                .id("pqc-apply")
                                .default(true)
                                .enabled(!busy)
                                .on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::ApplySelected))),
                        )
                        .child(Button::new("Next").id("pqc-next").enabled(!busy).on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::GoTo(WizardStep::ManualItems)))));
                } else {
                    right = right.child(
                        Button::new("Next")
                            .id("pqc-next")
                            .default(true)
                            .enabled(!busy && self.audit.is_some())
                            .on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::GoTo(WizardStep::ManualItems)))),
                    );
                }
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(m::SPACING))
                    .child(Button::new("Close").id("pqc-close").enabled(!busy).on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::Close))))
                    .child(right)
            }
            WizardStep::ManualItems => div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(m::SPACING))
                .child(Button::new("Back").id("pqc-back").on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::GoTo(WizardStep::OsUpgrades)))))
                .child(button_row().child(Button::new("Review Summary").id("pqc-next").default(true).on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::GoTo(WizardStep::Summary)))))),
            WizardStep::Summary => div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(m::SPACING))
                .child(Button::new("Back").id("pqc-back").on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::GoTo(WizardStep::ManualItems)))))
                .child(button_row().child(Button::new("Done").id("pqc-done").default(true).on_click(cx.listener(|_, _: &ClickEvent, cx| cx.send(Msg::Close))))),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .child(header)
            .child(div().flex_1().min_h_0().child(ScrollView::new(&self.scroll).background(style::card_paper(&p).0).child(content)))
            .child(footer)
    }
}

fn panel() -> Element {
    let paper = canvas(move |g, b| {
        style::card(g, b, &theme::palette(), false, false);
    })
    .paint_key(0)
    .absolute()
    .inset_0();
    div().relative().flex().flex_col().p(px(m::CARD_INSET)).child(paper)
}

fn code_box(text: &str) -> Element {
    let p = theme::palette();
    let (bg, border) = style::card_paper(&p);
    let ink = style::card_ink(&p);
    div().p(px(m::TIGHT)).rounded(px(3.0)).bg(style::c(bg)).border_1().border_color(style::c(border)).child(StringView::new(text.to_owned()).mono(true).wrap(true).color(ink.text))
}

fn check_mark_box(color: olo_kit::Hsla) -> Element {
    let middle = style::paragraph_caps_middle(style::PLAIN_SIZE);
    canvas(move |g, b| {
        let r = style::snap_centred(g, olo_kit::point(b.center().x, b.top() + px(middle)), 10.0, 8.0);
        style::check_mark(g, r, color);
    })
    .paint_key(style::key(("pqc-mark", color.h.to_bits(), color.s.to_bits(), color.l.to_bits())))
    .w(px(m::MARK_SIZE))
    .h(px(style::line_row(style::PLAIN_SIZE)))
    .flex_shrink_0()
}

fn default_ssh_comment() -> String {
    if crate::demo::on() {
        return "dana@example.invalid".into();
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    let host = std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| "olo".into());
    format!("{user}@{host}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::lint;

    pub(super) static AUDIT: std::sync::OnceLock<PqcAudit> = std::sync::OnceLock::new();

    fn demo_window(check: impl FnOnce(&WindowHandle<PqcWizard>)) {
        let home = crate::test_dir::new("doctor-wizard-");
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_DOCTOR_DEMO", "1").env("OLO_LANGUAGE", "de");
            for key in ["OLO_DATA", "CARGO_MANIFEST_DIR"] {
                if let Some(value) = std::env::var_os(key) {
                    child.env(key, value);
                }
            }
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        olo_kit::words::set("de");
        let mut audit = pqc::demo_audit();
        audit.ssh_manual.clear();
        audit.os_upgrades.truncate(1);
        audit.weak_wireguard.clear();
        audit.olo_protected.clear();
        audit.os_protected.clear();
        audit.external_standards.retain(|e| e.name.contains("WebAuthn"));
        AUDIT.set(audit).unwrap();
        let window = PqcWizard::open(None);
        check(&window);
        window.close();
    }

    fn labels(window: &WindowHandle<PqcWizard>) -> String {
        lint::drawn(window, |cx| cx.agent_nodes().into_iter().filter_map(|n| n.name).collect::<Vec<_>>().join("\n"))
    }

    #[test]
    fn the_wizard_review_shows_the_key_and_protocol_in_the_windows_language() {
        demo_window(|window| {
            let preview = labels(window);
            assert!(preview.contains("1 schwacher lokaler SSH-Schlüssel"), "{preview}");
            window.messenger().send(Msg::GoTo(WizardStep::ManualItems));
            let keys = labels(window);
            assert!(keys.contains("Zusammenfassung ansehen") && keys.contains("RSA 2048 Bit"), "{keys}");
            for label in ["Ed25519-Schlüssel erzeugen", "256-Bit-Schlüssel erzeugen", "Keine WireGuard-Tunnel ohne PresharedKey gefunden."] {
                assert!(keys.contains(label), "{label} missing from {keys}");
            }
            window.messenger().send(Msg::GoTo(WizardStep::Summary));
            let summary = labels(window);
            for text in ["Geschützte Bereiche", "Protokolle anderer Anbieter", "FIDO2-/WebAuthn-Passkeys", "RSA 2048 Bit"] {
                assert!(summary.contains(text), "{text} missing from {summary}");
            }
        });
    }

    #[test]
    fn the_ssh_fields_line_up_with_a_longer_passphrase_label() {
        demo_window(|window| {
            olo_kit::words::set("ru");
            window.messenger().send(Msg::GoTo(WizardStep::ManualItems));
            let fields = lint::drawn(window, |cx| cx.agent_nodes().into_iter().filter(|n| matches!(n.role, "TextInput" | "PasswordInput")).map(|n| f32::from(n.bounds.origin.x)).collect::<Vec<_>>());
            assert_eq!(fields.len(), 3);
            assert!(fields.iter().all(|x| (x - fields[0]).abs() <= 0.5), "SSH field positions {fields:?}");
        });
    }

    #[test]
    fn a_canceled_administrator_prompt_is_shown_in_the_wizards_language() {
        demo_window(|window| {
            window.update(|w, cx| {
                let to = cx.messenger();
                w.helper = Some(Helper::pkexec_exit(126, move |m| _ = to.send(Msg::Helper(m))));
                let id = w.audit.as_ref().unwrap().os_upgrades[0].id.clone();
                assert!(w.history.dispatch(&id));
                w.outcomes.insert(id.clone(), RunState::Running);
                w.as_root(id, vec![], cx);
            });
            lint::until_drawn(window, "the canceled request", |w, _| !w.busy());
            let shown = labels(window);
            assert!(shown.contains(olo_kit::words::tr("The request was canceled.")), "{shown}");
        });
    }

    #[test]
    fn an_empty_reply_cannot_confirm_a_wizard_upgrade() {
        demo_window(|window| {
            window.update(|w, _| {
                let id = w.audit.as_ref().unwrap().os_upgrades[0].id.clone();
                assert!(w.history.dispatch(&id));
                w.outcomes.insert(id.clone(), RunState::Running);
                w.running.insert(1, id);
            });
            window.messenger().send(Msg::Helper(Some(FromHelper::Done { id: 1, results: vec![], undo: vec![], kept: vec![] })));
            let shown = labels(window);
            assert!(shown.contains("die Anfrage ist fehlgeschlagen"), "{shown}");
        });
    }

    #[test]
    fn wizard_remains_responsive_while_keeping_an_undo() {
        close_while_writing("pqc_wizard::tests::wizard_remains_responsive_while_keeping_an_undo", Close::Window);
    }

    #[test]
    fn quit_in_the_wizard_keeps_the_undo() {
        close_while_writing("pqc_wizard::tests::quit_in_the_wizard_keeps_the_undo", Close::Quit);
    }

    #[test]
    fn quit_in_the_wizard_before_the_helper_answers() {
        close_while_writing("pqc_wizard::tests::quit_in_the_wizard_before_the_helper_answers", Close::BeforeDone);
    }

    enum Close {
        Window,
        Quit,
        BeforeDone,
    }

    fn close_while_writing(test: &str, how: Close) {
        let Some(lock) = crate::applied::tests::Held::in_child(test) else { return };
        let _lint = lint::Lint::new();
        crate::applied::install();
        let main = (!matches!(how, Close::Window)).then(crate::app::tests::mount_menu);
        let audit = pqc::demo_audit();
        let id = audit.os_upgrades[0].id.clone();
        let title = audit.os_upgrades[0].title.clone();
        AUDIT.set(audit).unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let window = PqcWizard::open(Some(Arc::new(move || {
            let _ = done.send(());
        })));
        let (closing, closed) = std::sync::mpsc::channel();
        window.looper().on_end(move || {
            let _ = closing.send(());
        });
        let looper = lint::drawn(&window, |_| std::thread::current().id());
        let fixed = id.clone();
        window.update(move |w, _| {
            let upgrade = &w.audit.as_ref().unwrap().os_upgrades[0];
            assert!(w.history.dispatch_fix(&fixed, &upgrade.title, &upgrade.fix));
            w.outcomes.insert(fixed.clone(), RunState::Running);
            w.running.insert(1, fixed);
            w.audit.as_mut().unwrap().os_upgrades[0].title = "A later scan".into();
        });
        let close = || {
            if let Some(main) = &main {
                assert_eq!(olo_kit::keys::closes_or_quits(&olo_kit::Keystroke::parse("ctrl-q").unwrap(), false), Some(olo_kit::keys::Leave::Quit));
                lint::drawn(&window, |cx| cx.headless_key("ctrl-q")).recv_timeout(lint::HANG_GUARD).expect("Quit reached the display");
                main.recv_timeout(lint::HANG_GUARD).expect("Quit closed the main window");
                assert!(!olo_kit::is_quitting(), "Quit bypassed the wizard's pending undo");
            } else {
                window.with(|cx| cx.request_close());
            }
            assert!(lint::drawn(&window, |cx| cx.update_main_view(|w: &mut PqcWizard, _| w.busy()).unwrap()));
            assert!(finished.try_recv().is_err());
        };
        if matches!(how, Close::BeforeDone) {
            close();
        }
        window.messenger().send(Msg::Helper(Some(FromHelper::Done { id: 1, results: vec![Ok(())], undo: vec![], kept: vec!["record".into()] })));
        lock.check(looper, || {
            if !matches!(how, Close::BeforeDone) {
                close();
            }
        });
        finished.recv_timeout(lint::HANG_GUARD).expect("finished after saving history");
        closed.recv_timeout(lint::HANG_GUARD).expect("closed after keeping the undo");
        crate::applied::tests::check_upgrade_resumes();
        let saved = crate::applied::all();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].id, id);
        assert_eq!(saved[0].title, title);
        assert_eq!(saved[0].kept, ["record"]);
    }
}
