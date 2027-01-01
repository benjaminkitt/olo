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
    desktop: Option<(Desktop, String)>,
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

fn build(profile: &Profile, stage: &Stage, external: bool, cancel: Arc<AtomicBool>) -> Result<Build> {
    let (desktop, result) = if external {
        (None, new_app::review_with_cancel(profile, &stage.id, cancel))
    } else {
        let live = new_app::preview_and_review(profile, stage, cancel)?;
        (Some((live.desktop, live.sha256)), live.verdict)
    };
    Ok(Build { desktop, verdict: review(stage, result).map_err(|e| e.to_string()) })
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
        let external = self.external;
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
            let build = build(&p, &stage, external, cancel).map_err(|e| e.to_string());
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
            self.show("Stopped.", false, cx);
            return;
        }
        if self.live.changed.load(Ordering::Acquire) {
            return self.refresh(false, cx);
        }
        match result.build {
            Err(reason) => self.show(&reason, true, cx),
            Ok(Build { desktop: Some((desktop, sha256)), verdict }) if self.live.restart || !self.live.showing(&sha256) => {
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
            Ok(Some(checked)) if self.external || self.live.showing(&checked.sha256) => {
                self.checked = Some(checked);
                self.show(if self.external { "Checked. Choose Create App to add it." } else { "Checked. Review the preview before creating the app." }, false, cx);
            }
            Ok(Some(_)) => {
                self.live.invalidate();
                self.show("The submission changed. Restart the preview.", true, cx);
            }
            Ok(None) if self.external => self.show(EMPTY, false, cx),
            Ok(None) if self.live.watch.is_none() => self.show("Choose Restart to check for changes.", false, cx),
            Ok(None) => self.show("Waiting for the agent to submit this app.", false, cx),
            Err(e) => self.show(&e, true, cx),
        }
    }

    fn candidate(&self, cx: &Cx<Self>) -> Option<&str> {
        if self.pending.is_some() || self.installed.is_some() || self.live.opening() || self.live.outdated || self.live.changed.load(Ordering::Acquire) {
            return None;
        }
        let checked = self.checked.as_ref()?;
        if !self.external {
            let frame = self.live.frame.as_ref()?;
            if !self.preview_visible(cx) || !self.live.showing(&checked.sha256) || !frame.pane.ready(cx) {
                return None;
            }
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
            // The kit marks a command socket invocation only during dispatch.
            // The button must still name the visible, checked submission.
            if olo_kit::agent::invoking() || !cx.is_window_active() || window.serial != serial {
                return;
            }
            let Some(digest) = displayed.as_ref().filter(|d| window.approval(cx) == Some(d.as_str())).cloned() else { return };
            let Some(id) = window.stage.as_ref().map(|s| s.id.clone()) else { return };
            window.work(Task::Install, "Creating app…", cx, move |p, cancel| new_app::install_with_cancel(&p, &id, &digest, cancel).map(Done::Installed));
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
        let mut panel = div().flex().flex_col().flex_1().min_h_0().min_w_0().gap(px(m::TIGHT)).child(top);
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
        } else if self.live.opening() {
            panel = panel.child(StringView::new("Opening preview…").height(height));
        } else if self.live.frame.is_some() {
            panel = panel.child(StringView::new(olo_kit::words::of_said(&self.status)).height(height).cut_words(true));
        }
        let body = match &self.workspace {
            Some(workspace) => workspace.body(panel, cx),
            None => panel,
        };
        let mut footer = row().justify_end();
        if installing {
            footer = footer.child(div().flex_1().min_w_0().child(StringView::new(olo_kit::words::of_said(&self.status)).height(height).cut_words(true)));
        }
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

    fn on<T: Send + 'static>(window: &WindowHandle<NewApp>, f: impl FnOnce(&mut NewApp, &mut Cx<NewApp>) -> T + Send + 'static) -> T {
        lint::drawn(window, move |cx| cx.update_main_view(f).unwrap())
    }

    fn open_review(owner: Profile, id: &str) -> WindowHandle<NewApp> {
        let saved = Saved { request: Some(id.to_owned()), ..Default::default() };
        let window = olo_kit::open_window(WindowOptions::new("New App", 480., 432.).dialog(), move |cx| {
            let mut app = NewApp::new(owner, saved, cx);
            app.external = false;
            app
        });
        lint::until_drawn(&window, "the submitted preview", |app, _| app.live.opening() || app.error);
        let (hidden, error) = on(&window, |app, cx| (app.approval(cx).is_none(), app.error.then(|| app.status.clone())));
        assert!(hidden && error.is_none(), "{error:?}");
        for label in ["Preview", CHOOSE] {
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
