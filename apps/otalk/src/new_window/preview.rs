//! Keep the running example until its replacement has opened. A successful
//! preview alone carries no approval to install the package.

use super::*;
use otalk_kit::{Desktop, EmbeddedPreview};

type Verdict = Result<Option<Checked>, String>;

pub(super) struct Prepared {
    watch: Option<new_app::SourceWatch>,
    build: Result<Build, String>,
}

struct Build {
    desktop: Desktop,
    sha256: String,
    verdict: Verdict,
}

struct Frame {
    serial: u64,
    sha256: String,
    pane: EmbeddedPreview,
    failed: bool,
}

#[derive(Default)]
pub(super) struct Live {
    watch: Option<new_app::SourceWatch>,
    changed: Arc<AtomicBool>,
    frame: Option<Frame>,
    opening: Option<(Frame, Verdict)>,
    outdated: bool,
    restart: bool,
    /// Whether the last check found an app that Claude Code sent. None before
    /// the first one is done.
    sent: Option<bool>,
}

impl Live {
    pub(super) fn reset_signal(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }

    pub(super) fn invalidate(&mut self) {
        self.opening = None;
        self.outdated = self.frame.is_some();
    }

    pub(super) fn opening(&self) -> bool {
        self.opening.is_some()
    }

    fn showing(&self, sha256: &str) -> bool {
        self.frame.as_ref().is_some_and(|frame| !frame.failed && frame.sha256 == sha256)
    }
}

fn review(stage: &Stage, result: Result<Option<new_app::Review>>) -> Result<Option<Checked>> {
    let Some(review) = result? else { return Ok(None) };
    ensure!(review.app == stage.id && review.name == stage.name, "The preview belongs to a different request.");
    Ok(Some(Checked { digest: review.digest, sha256: review.sha256, summary: review.summary, displayed: false }))
}

fn build(profile: &Profile, stage: &Stage, cancel: Arc<AtomicBool>) -> Result<Build> {
    let live = new_app::preview_and_review(profile, stage, cancel)?;
    Ok(Build { desktop: live.desktop, sha256: live.sha256, verdict: review(stage, live.verdict).map_err(|e| e.to_string()) })
}

impl NewApp {
    pub(super) fn preview_visible(&self, cx: &Cx<Self>) -> bool {
        self.previewing && self.workspace.as_ref().is_none_or(|w| w.companion_visible(cx))
    }

    pub(super) fn source_changed(&mut self, signal: Arc<AtomicBool>, cx: &mut Cx<Self>) {
        if !Arc::ptr_eq(&signal, &self.live.changed) || !signal.load(Ordering::Acquire) {
            return;
        }
        self.checked = None;
        self.live.invalidate();
        if let Some(job) = &self.pending {
            if job.task == Task::Install {
                job.cancel.store(true, Ordering::Release);
            }
            cx.invalidate();
        } else {
            self.refresh(false, cx);
        }
    }

    pub(super) fn refresh(&mut self, restart: bool, cx: &mut Cx<Self>) {
        let Some(stage) = self.stage.clone().filter(|s| self.form(cx).matches(s)) else { return };
        self.live.invalidate();
        self.checked = None;
        // A source notification may overtake the first frame of a restart.
        // Keep the request until a replacement opens.
        self.live.restart |= restart;
        self.live.reset_signal();
        let changed = self.live.changed.clone();
        let subscribe = self.live.watch.is_none();
        let to = cx.messenger();
        self.work(Task::Check, "Checking…", cx, move |p, cancel| {
            // Subscribe before reading. The signal blocks approval even if the
            // UI has yet to process the notification.
            let watch = if subscribe {
                new_app::watch_source(&stage, move || {
                    if !changed.swap(true, Ordering::AcqRel) {
                        to.send(Msg::Changed(changed.clone()));
                    }
                })
            } else {
                None
            };
            let build = build(&p, &stage, cancel).map_err(|e| e.to_string());
            Ok(Done::Reviewed(Box::new(Prepared { watch, build })))
        });
    }

    pub(super) fn prepared(&mut self, result: Prepared, stopped: bool, cx: &mut Cx<Self>) {
        if result.watch.is_some() {
            self.live.watch = result.watch;
        }
        if stopped {
            self.live.reset_signal();
            self.live.restart = false;
            self.live.sent.get_or_insert(false);
            self.show("Stopped.", false, cx);
            return;
        }
        if self.live.changed.load(Ordering::Acquire) {
            return self.refresh(false, cx);
        }
        self.live.sent = Some(matches!(&result.build, Ok(Build { verdict: Ok(Some(_)), .. })));
        match result.build {
            Err(reason) => self.show(&reason, true, cx),
            Ok(Build { desktop, sha256, verdict }) if self.live.restart || !self.live.showing(&sha256) => {
                let serial = self.serial;
                let pane = desktop.embed(move |window: &mut Self, result, cx| window.frame(serial, result, cx), cx);
                self.live.opening = Some((Frame { serial, sha256, pane, failed: false }, verdict));
                self.show(if self.preview_visible(cx) { "Opening preview…" } else { "Choose Preview to try the app." }, false, cx);
            }
            // A submission of the same code updates its review in place.
            // Keep the example data the person has entered.
            Ok(build) => self.publish(build.verdict, cx),
        }
    }

    pub(super) fn present(&mut self, serial: u64, cx: &mut Cx<Self>) {
        if !self.preview_visible(cx) || self.pending.is_some() {
            return;
        }
        let Some((next, _)) = self.live.opening.as_ref().filter(|(f, _)| f.serial == serial) else { return };
        if self.live.changed.load(Ordering::Acquire) {
            return self.refresh(false, cx);
        }
        let Some(result) = next.pane.present(cx) else { return };
        let Some((frame, verdict)) = self.live.opening.take() else { return };
        if let Err(reason) = result {
            self.show(&reason, true, cx);
            return;
        }
        self.live.frame = Some(frame);
        self.publish(verdict, cx);
    }

    fn frame(&mut self, serial: u64, result: &Result<(), String>, cx: &mut Cx<Self>) {
        if let Err(reason) = result
            && let Some(frame) = self.live.frame.as_mut().filter(|f| f.serial == serial)
        {
            frame.failed = true;
            self.live.outdated = true;
            self.checked = None;
            if let Some(job) = &self.pending
                && job.task == Task::Install
            {
                job.cancel.store(true, Ordering::Release);
            }
            self.show(reason, true, cx);
        } else {
            cx.invalidate();
        }
    }

    fn publish(&mut self, verdict: Verdict, cx: &mut Cx<Self>) {
        self.live.outdated = false;
        self.live.restart = false;
        match verdict {
            Ok(Some(checked)) if self.live.showing(&checked.sha256) => {
                self.checked = Some(checked);
                self.show("Checked. Review the preview before creating the app.", false, cx);
            }
            Ok(Some(_)) => {
                self.live.invalidate();
                self.show("The submission changed. Restart the preview.", true, cx);
            }
            Ok(None) if self.live.watch.is_none() => self.show("Choose Restart to check for changes.", false, cx),
            Ok(None) => self.show("Waiting for Claude Code to submit this app.", false, cx),
            Err(e) => self.show(&e, true, cx),
        }
    }

    fn candidate(&self, cx: &Cx<Self>) -> Option<&str> {
        if self.pending.is_some() || self.installed.is_some() || self.live.opening() || self.live.outdated || self.live.changed.load(Ordering::Acquire) {
            return None;
        }
        let (checked, frame) = (self.checked.as_ref()?, self.live.frame.as_ref()?);
        if !self.preview_visible(cx) || !self.live.showing(&checked.sha256) || !frame.pane.ready(cx) {
            return None;
        }
        self.form(cx).matches(self.stage.as_ref()?).then_some(checked.digest.as_str())
    }

    pub(super) fn displayed(&mut self, serial: u64, digest: &str, cx: &mut Cx<Self>) {
        if self.serial == serial
            && self.candidate(cx) == Some(digest)
            && let Some(checked) = &mut self.checked
            && !checked.displayed
        {
            checked.displayed = true;
            cx.invalidate();
        }
    }

    fn approval(&self, cx: &Cx<Self>) -> Option<&str> {
        if !self.checked.as_ref()?.displayed {
            return None;
        }
        self.candidate(cx)
    }

    pub(super) fn create_button(&self, height: f32, cx: &mut Cx<Self>) -> Button {
        let serial = self.serial;
        let displayed = self.approval(cx).map(str::to_owned);
        if displayed.is_none()
            && let Some(digest) = self.candidate(cx).map(str::to_owned)
        {
            let to = cx.messenger();
            cx.after_flush(move |_| {
                to.send(Msg::Displayed(serial, digest));
            });
        }
        Button::new(CREATE).height(height).enabled(displayed.is_some()).on_click(cx.listener(move |window: &mut Self, _: &ClickEvent, cx| {
            // The button must still name the visible, checked submission.
            let Some(press) = agent::pressed(cx).filter(|_| window.serial == serial) else { return };
            let Some(digest) = displayed.as_ref().filter(|d| window.approval(cx) == Some(d.as_str())).cloned() else { return };
            let Some(id) = window.stage.as_ref().map(|s| s.id.clone()) else { return };
            window.work(Task::Install, "Creating app…", cx, move |p, cancel| Ok(Done::Installed(new_app::install_with_cancel(&p, &id, &digest, cancel)?, Some(press))));
        }))
    }

    pub(super) fn preview_body(&self, height: f32, cx: &mut Cx<Self>) -> Element {
        let visible = self.preview_visible(cx);
        let busy = self.pending.is_some() || (visible && self.live.opening());
        let installing = self.pending.as_ref().is_some_and(|p| p.task == Task::Install);
        let compact = f32::from(cx.viewport_size().height) < 420.;
        let button = |text: &'static str| Button::new(text).height(height);
        let row = || div().flex().flex_row().items_center().gap(px(GAP)).flex_shrink_0();
        let title = self.stage.as_ref().map(|stage| single_line(&format!("{} · {}", stage.name, stage.text.lines().next().unwrap_or_default()))).unwrap_or_default();
        let mut header = row().child(div().flex_1().min_w_0().child(StringView::new(title).bold(true).height(height).cut_words(true)));
        let mut top = row().child(StringView::new("Preview").bold(true).height(height));
        let restart = button("Restart").enabled(!busy).on_click(cx.msg_with(|_| Msg::Check));
        let reason = if busy || !(self.live.outdated || self.error) {
            None
        } else if self.live.outdated {
            Some("Out of date")
        } else if self.live.frame.is_none() {
            Some("Failed")
        } else {
            Some("Review failed")
        };
        // The old sample stays interactive until the replacement is presented.
        // Keep its menu beside Preview, away from the host's Restart button.
        let mut warning_above = false;
        if visible
            && !installing
            && let Some(frame) = self.live.frame.as_ref().filter(|frame| !frame.failed)
        {
            let width = self.workspace.as_ref().map_or_else(|| f32::from(cx.viewport_size().width) - 2. * m::SPACING, |w| w.companion_width(cx));
            let measure = |label: &'static str, weight| {
                let w = f32::from(style::text_width(olo_kit::words::of(label), style::PLAIN_SIZE, style::ui_font(weight)));
                w.ceil().max((w * cx.scale_factor()).ceil() / cx.scale_factor())
            };
            let room = (width - measure("Preview", olo_kit::FontWeight::BOLD) - restart.natural_width() - 3. * GAP).max(0.);
            let beside = room - reason.map_or(0., |text| measure(text, olo_kit::FontWeight::NORMAL));
            let tight = beside < m::BUTTON_MIN_WIDTH;
            if let Some(commands) = frame.pane.commands("builder-commands", if tight { room } else { beside }, cx) {
                top = top.child(commands);
                warning_above = tight;
            }
        }
        let mut status = div().flex_1().min_w_0();
        if let Some(reason) = reason {
            let p = theme::palette();
            let label = StringView::new(reason).height(height).color(style::failure_ink(&p, p.panel_background));
            if warning_above {
                header = header.child(label);
            } else {
                status = status.child(label.cut_words(true));
            }
        }
        let header = header.child(button("Edit").min_width(0.).enabled(!installing).on_click(cx.msg_with(|_| Msg::Edit)));
        top = top.child(status).child(restart);
        let mut panel = div().flex().flex_col().flex_1().min_h_0().min_w_0().gap(px(m::TIGHT));
        if let Some((next, _)) = &self.live.opening {
            panel = panel.child(next.pane.preparing(self.live.frame.as_ref().map(|old| &old.pane)));
            if visible && next.pane.ready(cx) {
                let serial = next.serial;
                let to = cx.messenger();
                cx.after_flush(move |_| {
                    to.send(Msg::Present(serial));
                });
            }
        } else if let Some(frame) = &self.live.frame {
            panel = panel.child(frame.pane.body());
        } else {
            panel = panel.child(div().flex_1().min_h_0().child(&self.summary));
        }
        // Measure the candidate with the same space its review will leave.
        let details = self.live.opening.as_ref().map_or(self.checked.is_some() || self.error, |(_, verdict)| !matches!(verdict, Ok(None)));
        if (self.live.opening() || self.live.frame.is_some()) && details {
            let lines = if compact { 2. } else { 4. };
            let details = lines * TextView::line_height() + 2. * TextView::MARGINS.1 + m::SELECTION_PAD;
            panel = panel.child(div().h(px(details)).flex_shrink_0().child(&self.summary));
        }
        // The summary says it where there is no sample, and it has the whole
        // text of an error.
        let said = (!self.error && (self.live.opening() || self.live.frame.is_some())).then(|| olo_kit::words::of_said(&self.status));
        let side = agent::Side { top, said, body: panel };
        let body = match (&self.workspace, &self.stage) {
            (Some(workspace), Some(stage)) => workspace.body(agent::Draft { app: &stage.name, words: &stage.text, sent: self.live.sent }, height, side, cx),
            _ => side.alone(cx),
        };
        let mut footer = row().justify_end();
        if busy {
            let serial = self.serial;
            footer = footer.child(button("Stop").on_click(cx.msg_with(move |_| Msg::Stop(serial))));
        }
        let footer = footer.child(button("Defer").enabled(!installing).on_click(cx.msg_with(|_| Msg::Defer))).child(self.create_button(height, cx));
        div().flex().flex_col().size_full().p(px(m::SPACING)).gap(px(m::TIGHT)).child(header).child(body).child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::{WindowHandle, lint};
    use std::os::unix::fs::OpenOptionsExt as _;

    fn on<T: Send + 'static>(window: &WindowHandle<NewApp>, f: impl FnOnce(&mut NewApp, &mut Cx<NewApp>) -> T + Send + 'static) -> T {
        lint::drawn(window, move |cx| cx.update_main_view(f).unwrap())
    }

    fn open_review(owner: Profile, id: &str) -> WindowHandle<NewApp> {
        let saved = Saved { request: Some(id.to_owned()), ..Default::default() };
        let window = olo_kit::open_window(WindowOptions::new("New App", 480., 432.).dialog(), move |cx| NewApp::new(owner, saved, cx));
        lint::until_drawn(&window, "the submitted preview", |app, _| app.live.opening() || app.error);
        let (hidden, error) = on(&window, |app, cx| (app.approval(cx).is_none(), app.error.then(|| app.status.clone())));
        assert!(hidden && error.is_none(), "{error:?}");
        for label in ["Preview", ASK] {
            assert!(lint::nodes(&window).iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(label) && n.enabled));
        }
        assert!(on(&window, |app, cx| {
            app.message(Msg::Preview, cx);
            app.candidate(cx).is_none() && app.approval(cx).is_none()
        }));
        lint::until_drawn(&window, "the visible summary", |app, cx| app.approval(cx).is_some());
        window
    }

    fn click(window: &WindowHandle<NewApp>, label: &str) {
        let button = lint::nodes(window).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(label) && n.enabled && !n.offscreen).unwrap();
        let at = olo_kit::point(px(button.x + button.width * 0.5), px(button.y + button.height * 0.5));
        lint::drawn(window, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).expect("the preview took the click");
    }

    fn count(window: &WindowHandle<NewApp>, expected: &'static str) {
        lint::until_drawn(window, "the edited preview", move |_, cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some("total") && n.value.as_deref() == Some(expected)));
    }

    /// In a program of its own, without Claude Code and without a Rex server.
    #[test]
    fn claude_code_starts_only_after_a_press_and_its_page_survives_a_reload() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let ran = lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.path();
            child.env_clear().env("OLO_LANGUAGE", "en").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
            child.envs(std::env::var_os("LD_LIBRARY_PATH").map(|path| ("LD_LIBRARY_PATH", path)));
            child.env("HOME", home).env("TMPDIR", home).env("PATH", home.join("bin")).env("XDG_RUNTIME_DIR", home.join("run")).env("REX_SERVER_SOCKET", home.join("absent.sock"));
        });
        if ran.is_some() {
            return Ok(());
        }
        let _lint = lint::Lint::new();
        let owner = Profile::new(Some(&std::path::Path::new(&std::env::var_os("HOME").unwrap()).join("owner")))?;
        let open = |saved: Saved| {
            let profile = owner.clone();
            olo_kit::open_window(WindowOptions::new("New App", 840., 560.), move |cx| NewApp::new(profile, saved, cx))
        };
        let shows = |window: &WindowHandle<NewApp>, progress: agent::Progress| {
            lint::until_drawn(window, "Claude Code’s side", move |app, cx| app.workspace.as_ref().is_some_and(|w| w.session().ready(cx) && w.session().state(cx).progress == progress));
        };
        let says = |window: &WindowHandle<NewApp>, words: &str| lint::nodes(window).iter().any(|n| n.name.as_deref() == Some(words));
        // A command from a program is no press, and neither is this one in a
        // window that isn’t in front.
        let window = open(Saved { form: Form { name: "Booklets".into(), text: "Count booklets.".into() }, ..Default::default() });
        assert!(on(&window, |app, cx| app.command("ask-claude", cx)));
        shows(&window, agent::Progress::Saved);
        assert!(says(&window, "Your request is saved"));
        let state = on(&window, |app, cx| app.save_state(cx)).unwrap();
        window.close();

        let window = open(serde_json::from_str(&state)?);
        shows(&window, agent::Progress::Saved);
        lint::drawn(&window, |cx| cx.headless_active(true));
        click(&window, ASK);
        shows(&window, agent::Progress::Stopped(agent::Reason::NotInstalled));
        assert!(says(&window, "Claude Code isn’t installed") && says(&window, "Install Claude Code…"));
        // It is there when the person comes back to the window.
        let bin = std::path::PathBuf::from(std::env::var_os("PATH").unwrap());
        std::fs::create_dir(&bin)?;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(bin.join("claude"))?;
        for active in [false, true] {
            lint::drawn(&window, move |cx| cx.headless_active(active));
        }
        shows(&window, agent::Progress::Saved);
        assert_eq!(new_app::list_with_cancel(&owner, &AtomicBool::new(false))?.len(), 1);
        window.close();
        Ok(())
    }

    #[test]
    fn a_wide_only_submission_keeps_the_working_preview_and_its_edits() -> Result<()> {
        let _lint = lint::Lint::new();
        let temp = tempfile::tempdir()?;
        let owner = Profile::new(Some(&temp.path().join("owner")))?;
        let stage = new_app::create(&owner, "Booklets", "Count booklets.")?;
        let path = stage.root.join("source/app.otalk");
        let source = std::fs::read_to_string(&path)?;
        let menu = source.replace(
            "    view {",
            r#"    view {
        Commands("Booklets") {
            Button("Count another", id: "count-another", press: () => increment())
        }"#,
        );
        profile::replace(&path, menu.as_bytes())?;
        let editor = Profile::new(Some(&stage.root))?;
        new_app::submit(&editor, &stage.id)?;
        let window = open_review(owner.clone(), &stage.id);
        click(&window, "Add one");
        count(&window, "1");
        let previous = on(&window, |app, cx| {
            app.message(Msg::Edit, cx);
            app.live.frame.as_ref().unwrap().serial
        });

        let (prefix, body) = source.split_once("    view {").unwrap();
        let body = body.strip_suffix("    }\n}\n").unwrap();
        let wide = format!("{prefix}    view {{\n        if window.width > 500 {{{body}        }}\n    }}\n}}\n");
        profile::replace(&path, wide.as_bytes())?;
        new_app::submit(&editor, &stage.id)?;
        let review = new_app::review(&owner, &stage.id)?.unwrap();
        // The watcher can start another check between two window reads.
        // Act on each verdict in the frame where we saw it.
        lint::until_drawn(&window, "the checked replacement while hidden", move |app, cx| {
            if !app.live.opening.as_ref().is_some_and(|(_, v)| matches!(v, Ok(Some(c)) if c.digest == review.digest)) {
                return false;
            }
            assert!(app.approval(cx).is_none() && app.pending.is_none());
            app.message(Msg::Preview, cx);
            true
        });
        lint::until_drawn(&window, "the narrow layout", move |app, cx| {
            assert!(app.approval(cx).is_none());
            if !app.error {
                return false;
            }
            assert!(app.status.contains("empty window"), "{}", app.status);
            assert!(app.live.outdated);
            assert_eq!(app.live.frame.as_ref().map(|f| f.serial), Some(previous));
            true
        });
        // Only the previous preview has this menu. A choice must reach its
        // existing counter without approving the failed replacement.
        click(&window, "Booklets");
        assert!(lint::drawn(&window, |cx| olo_kit::menu::choose_shown(cx, "otalk:count-another")));
        count(&window, "2");
        assert!(on(&window, |app, cx| app.approval(cx).is_none()));
        window.close();
        Ok(())
    }

    #[test]
    fn only_a_visible_matching_preview_can_be_created() -> Result<()> {
        let _lint = lint::Lint::new();
        let temp = tempfile::tempdir()?;
        let owner = Profile::new(Some(&temp.path().join("owner")))?;
        let stage = new_app::create(&owner, "Booklets", "Count by five.")?;
        let editor = Profile::new(Some(&stage.root))?;
        new_app::submit(&editor, &stage.id)?;
        let review = new_app::review(&owner, &stage.id)?.unwrap();
        let window = open_review(owner, &stage.id);
        let (digest, serial) = on(&window, |app, cx| (app.approval(cx).map(str::to_owned), app.live.frame.as_ref().map(|f| f.serial)));
        assert_eq!(digest.as_deref(), Some(review.digest.as_str()));
        assert!(serial.is_some());
        assert!(!on(&window, |app, cx| app.command("create-app", cx)));

        let path = stage.root.join("source/app.otalk");
        let source = std::fs::read(&path)?;
        profile::replace(&path, b"app {")?;
        // Replacing the source can wake the watcher twice. Read the
        // diagnostic and approval in the same frame, before another
        // “Checking…” can replace the diagnostic.
        lint::until_drawn(&window, "the invalid source diagnostic", move |app, cx| {
            if !app.error || !app.live.outdated || !app.summary.read(cx).text().contains('\n') {
                return false;
            }
            assert!(app.approval(cx).is_none());
            assert_eq!(app.live.frame.as_ref().map(|f| f.serial), serial);
            assert!(!app.status.contains(['\r', '\n']));
            true
        });

        profile::replace(&path, &source)?;
        lint::until_drawn(&window, "the repaired example", |app, cx| app.approval(cx).is_some());
        on(&window, |app, cx| {
            let previous = app.serial;
            app.message(Msg::Check, cx);
            app.message(Msg::Stop(previous), cx);
        });
        lint::until_drawn(&window, "an explicit restart", move |app, cx| app.approval(cx).is_some() && app.live.frame.as_ref().map(|f| f.serial) != serial);
        on(&window, |app, cx| app.message(Msg::Stop(app.serial), cx));
        assert!(on(&window, |app, cx| {
            app.live.changed.store(true, Ordering::Release);
            app.approval(cx).is_none()
        }));
        window.close();
        Ok(())
    }
}
