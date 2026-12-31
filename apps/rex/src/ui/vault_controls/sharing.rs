//! Keep the affected destination visible while choosing how long to share.
//! The review uses that row's identity and a fixed deadline.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Choice {
    Preset(u64),
    Custom,
    Always,
}

impl Choice {
    fn caption(self) -> String {
        match self {
            Self::Preset(n) => lifetime(Some(n)),
            Self::Custom => tr!("Custom…").to_owned(),
            Self::Always => lifetime(None),
        }
    }
}

impl Vault {
    fn amount(&self, cx: &Cx<Self>) -> Option<u64> {
        self.duration.read(cx).text().trim().parse().ok()
    }

    pub(super) fn minutes(&self, choice: Choice, cx: &Cx<Self>) -> Result<Option<u64>, Failure> {
        match choice {
            Choice::Custom => {
                let factor = [1_u64, 60, 1440][self.unit];
                let limit = 525600 / factor;
                let Some(n) = self.amount(cx).filter(|n| (1..=limit).contains(n)) else {
                    return Err(Failure::DurationLimit(limit));
                };
                Ok(Some(n * factor))
            }
            Choice::Preset(n) => Ok(Some(n)),
            Choice::Always => Ok(None),
        }
    }

    fn lifetime_picker(&self, cx: &Cx<Self>) -> widgets::MenuField {
        let options: Vec<_> = self.layout.minutes.iter().copied().map(Choice::Preset).chain(self.layout.custom.then_some(Choice::Custom)).chain(self.layout.always.then_some(Choice::Always)).collect();
        // A dropdown starts without a choice. Never put Always under the
        // pointer or select it as a fallback when a layer changes presets.
        let selected = options.iter().position(|&o| Some(o) == self.lifetime).unwrap_or(widgets::NONE_CHOSEN);
        let mut menu = widgets::MenuField::new("vault-lifetime", options.iter().map(|v| v.caption().into()).collect(), selected)
            .opens_below()
            .empty("Choose…")
            .opener(&self.lifetime_menu)
            .enabled(self.job.is_none() && self.question.is_none() && self.status.ready);
        if self.layout.always {
            menu = menu.parted([options.len() - 1]);
        }
        menu.on_change(cx.listener(move |v, index: &usize, cx| {
            if v.page != Page::Target || v.question.is_some() || v.job.is_some() || !v.permitted() || agent::invoking() {
                return;
            }
            let Some(choice) = options.get(*index).copied() else { return };
            v.lifetime = Some(choice);
            v.error = None;
            cx.invalidate();
            if choice == Choice::Custom {
                v.duration.focus(cx);
            } else {
                v.list.focus(cx);
            }
        }))
    }

    pub(super) fn sharing_footer(&mut self, room: f32, cx: &mut Cx<Self>) -> Element {
        let valid = self.lifetime.map(|choice| self.minutes(choice, cx));
        let mut controls = div().flex().flex_wrap().w_full().gap(px(m::SPACING)).items_center().child(self.lifetime_picker(cx).label("Share For"));
        if self.lifetime == Some(Choice::Custom) {
            let units = [("{n} minute", "{n} minutes"), ("{n} hour", "{n} hours"), ("{n} day", "{n} days")];
            let unit = widgets::MenuField::units("vault-time-units", &units, self.unit, self.amount(cx).unwrap_or_default())
                .name("Units")
                .enabled(self.job.is_none() && self.question.is_none())
                .on_change(cx.listener(|v, index: &usize, cx| {
                    if *index < 3 && v.page == Page::Target && v.lifetime == Some(Choice::Custom) && v.question.is_none() && v.job.is_none() && v.permitted() && !agent::invoking() {
                        v.unit = *index;
                        v.error = None;
                        cx.invalidate();
                    }
                }));
            let width = style::text_width_app("888888", style::PLAIN_SIZE, &style::ui_font(FontWeight::NORMAL)).ceil() + 2. * m::TEXT_INSET;
            let amount = TextControl::new(cx, &self.duration).width(width.max(72.));
            controls = controls.child(div().flex().flex_shrink_0().items_center().gap(px(m::TIGHT)).child(amount).child(unit));
        }
        let mut footer = div().flex().flex_col().w_full().flex_shrink_0().min_w_0().gap(px(m::SPACING)).child(controls);
        if !matches!(valid, Some(Ok(Some(_)))) {
            self.estimate.at(None, cx, |_, _| {});
        }
        let problem = self.error.or(self.status.error).map(Failure::caption);
        if let Some(error) = problem {
            return footer.child(StringView::private_lines(error, 3).color(style::c(theme::palette().failure)));
        }
        if self.job.is_some() || self.status.busy {
            return footer.child(self.status(false));
        }
        let at = now();
        if matches!(valid, Some(Ok(Some(_)))) {
            self.estimate.by(Instant::now() + Duration::from_secs(60 - at % 60), cx);
        }
        let selected = self.selected().next();
        let scope = match selected.map(|row| &row.key) {
            Some(Key::Scope(scope)) => Some(scope),
            _ => None,
        };
        let hint = match valid {
            Some(Ok(minutes)) => rows::share_limit(scope, minutes.map(|m| at + m * 60)),
            Some(Err(reason)) if !self.duration.read(cx).text().trim().is_empty() => {
                return footer.child(StringView::private_lines(reason.caption(), 2).color(style::c(theme::palette().failure)));
            }
            _ => String::new(),
        };
        let count = words::count(self.entries.len() as u64, "{n} entry", "{n} entries");
        let detail = match selected {
            Some(target) => format!("{count} · {}", target.cells[0]),
            None if !hint.is_empty() => count,
            None => self.status_line(),
        };
        // Only measure the public expiration. Private text wraps in the
        // remaining space without caching a host or session name.
        let selection = StringView::private_lines(detail, 2).dim(true);
        if hint.is_empty() {
            return footer.child(selection);
        }
        let width = style::text_width_app(&hint, style::PLAIN_SIZE, &style::ui_font(FontWeight::NORMAL)).ceil() + 2.;
        let end = StringView::private_lines(hint, 2);
        if width > room * 0.5 {
            return footer.child(selection).child(end);
        }
        // The line wrapper measures each character separately. A shaped
        // time in Hindi can fit and still break before the day period.
        let width = if end.lines_at(width) == 1 { width } else { room * 0.5 };
        let end = end.right(true);
        footer = footer.child(div().flex().items_start().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(selection)).child(div().w(px(width)).flex_shrink_0().child(end)));
        footer
    }
}
