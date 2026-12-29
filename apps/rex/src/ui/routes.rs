//! The alternate client keeps route and listener choices in a local
//! window. A remote action cannot answer either confirmation.

pub(crate) mod server;

#[cfg(test)]
mod tests;

use super::{app_hub, automation::Permit, m, the_hub};
use crate::hub::listeners::{ForwardId, Pin, Row, closing, expirations};
use crate::server::local;
use olo_kit::{
    Child, Cx, Element, ParentElement as _, Styled as _, View, WindowOptions, div, px,
    widgets::{self, Button, MenuField, StringView, TextControl, TextField},
};
use olo_rex_client::tunnel::approved::{Lifetime, Request};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(super) const FIFTEEN_MINUTES: Lifetime = Lifetime::After(15 * 60);
pub(super) const TEN_IDLE: Lifetime = Lifetime::Idle(10 * 60);

const LIMITS: &[(&str, Option<Lifetime>)] = &[
    ("When stopped or the session ends", None),
    ("After 15 minutes", Some(FIFTEEN_MINUTES)),
    ("After 1 hour", Some(Lifetime::After(60 * 60))),
    ("After 10 minutes without connections", Some(TEN_IDLE)),
];

pub(crate) fn open(host_key: &str) {
    open_with(host_key, None);
}

pub(super) fn open_with(host_key: &str, limit: Option<Lifetime>) {
    if crate::alternate::profile().is_none() {
        return;
    }
    let Some(hub) = app_hub() else { return };
    let Some(pin) = hub.listener_host(host_key) else { return };
    if !LIMITS.iter().any(|(_, known)| *known == limit) {
        return;
    }
    crate::ui::open_tool_window(WindowOptions::new("Routes and Forwards", 552., 480.).dialog(), move |cx| {
        let mut panel = Panel::new(pin, cx);
        panel.limit = limit;
        panel
    });
}

struct Requested {
    stop: bool,
    permit: Permit,
    reply: tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>,
}

/// Keep the provider pending until the person confirms and the listener
/// opens or closes. Dismissing its window cancels the request.
pub(super) async fn request(key: &str, stop: bool, permit: Permit) -> Result<serde_json::Value, String> {
    let hub = the_hub();
    let pin = hub.listener_host(key).ok_or("The selected host is unavailable.")?;
    if stop && hub.listener_rows(key).is_empty() {
        return Err("This host has no open forwards.".into());
    }
    if !stop && pin.sessions.is_empty() {
        return Err("Open a session on this host first.".into());
    }
    let (reply, result) = tokio::sync::oneshot::channel();
    let title = if stop { "Stop Forward" } else { "Open Forward" };
    let admission = permit.clone();
    let window = olo_kit::open_window(WindowOptions::new(title, 552., 320.).dialog(), move |cx| {
        let mut panel = Panel::new(pin, cx);
        panel.requested = Some(Requested { stop, reply, permit: admission });
        panel
    });
    permit.prompt(&window)?;
    result.await.map_err(|_| "Forward selection cancelled.".to_owned())?
}

#[derive(Clone)]
enum Action {
    Route(Box<Pin>, String),
    Start(Box<Pin>, String, Request),
    Stop(ForwardId),
    Update(Box<local::Plan>),
}

enum Event {
    Confirmed(Action),
    Declined,
    Expired,
    Checked(Result<Box<local::Plan>, String>),
    Progress(String),
    Done(Result<String, String>),
}

struct Panel {
    host: Pin,
    routes: Vec<String>,
    route: Child<TextField>,
    route_index: usize,
    session_index: usize,
    reverse: bool,
    limit: Option<Lifetime>,
    expires: tokio::task::AbortHandle,
    bind: Child<TextField>,
    target: Child<TextField>,
    active: Vec<Row>,
    selected: usize,
    notice: String,
    busy: bool,
    cancel: Arc<AtomicBool>,
    requested: Option<Requested>,
}

impl Panel {
    fn new(host: Pin, cx: &mut Cx<Self>) -> Self {
        let route = widgets::text_field(cx, |f| f.name("Preferred route").hint("https://account@host").max_len(2048));
        let bind = widgets::text_field(cx, |f| f.name("Listener").hint("0 for a free port").max_len(107));
        let target = widgets::text_field(cx, |f| f.name("Destination").hint("Port or Unix socket path").max_len(107));
        bind.update(cx, |f, cx| f.set_text("0", cx));
        let mut events = expirations();
        let to = cx.messenger();
        let expires = the_hub().spawn(async move {
            while events.changed().await.is_ok() {
                to.send(Event::Expired);
            }
        });
        let mut panel = Self {
            host,
            routes: vec![],
            route,
            route_index: 0,
            session_index: 0,
            reverse: false,
            limit: None,
            expires,
            bind,
            target,
            active: Vec::new(),
            selected: 0,
            notice: String::new(),
            busy: false,
            cancel: Arc::default(),
            requested: None,
        };
        panel.refresh(cx);
        panel
    }

    fn refresh(&mut self, cx: &mut Cx<Self>) {
        let hub = the_hub();
        let Some(host) = hub.listener_host(&self.host.key) else {
            self.notice = olo_kit::words::tr("This host is no longer saved.").to_string();
            self.host.sessions.clear();
            self.routes.clear();
            self.active.clear();
            cx.invalidate();
            return;
        };
        let selected = self.host.sessions.get(self.session_index).map(|s| &s.0);
        self.session_index = host.sessions.iter().position(|s| Some(&s.0) == selected).unwrap_or(0);
        self.host = host;
        self.routes = hub.host_routes(&self.host.key);
        self.route_index = 0;
        if let Some(preferred) = self.routes.first() {
            self.route.update(cx, |f, cx| f.set_text(preferred.clone(), cx));
        }
        self.refresh_rows();
        cx.invalidate();
    }

    fn refresh_rows(&mut self) -> bool {
        let prior = self.active.get(self.selected).map(|row| &row.id);
        let current = the_hub().listener_rows(&self.host.key);
        let found = prior.and_then(|id| current.iter().position(|row| &row.id == id));
        let removed = prior.is_some() && found.is_none();
        self.active = current;
        self.selected = found.unwrap_or(0);
        removed
    }

    fn expired(&mut self, cx: &mut Cx<Self>) {
        if self.refresh_rows() {
            self.notice = olo_kit::words::tr("The selected forward has closed.").to_string();
            if self.active.is_empty() && self.requested.as_ref().is_some_and(|r| r.stop) {
                if let Some(request) = self.requested.take() {
                    let _ = request.reply.send(Err(self.notice.clone()));
                }
                cx.request_close();
                return;
            }
        }
        cx.invalidate();
    }

    fn confirm(&self, title: &str, question: &str, verb: &str, action: Action, cx: &mut Cx<Self>) {
        if self.busy || !cx.is_window_active() {
            return;
        }
        let to = cx.messenger();
        let (send, answer) = tokio::sync::oneshot::channel();
        let reply = std::sync::Mutex::new(Some(send));
        let prompt = widgets::alert::open_protected_alert_over(cx.window_id(), title, "warning", question, &[verb, "Cancel"], move |answer| {
            if let Some(send) = reply.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = send.send(answer == Some(0));
            }
        });
        if self.requested.as_ref().is_some_and(|r| r.permit.prompt(&prompt).is_err()) {
            cx.request_close();
            return;
        }
        the_hub().spawn(async move {
            to.send(if answer.await.unwrap_or(false) { Event::Confirmed(action) } else { Event::Declined });
        });
    }

    fn choose(&mut self, cx: &mut Cx<Self>) {
        let route = self.route.read(cx).text().trim().to_owned();
        if let Err(reason) = crate::hub::routes::validate(&route) {
            self.notice = reason.to_string();
            cx.invalidate();
            return;
        }
        let text = olo_kit::tr!("Use {} the next time you connect to {}? The current connection will stay open.", route, self.host.label);
        self.confirm("Preferred Route", &text, "Use Route", Action::Route(Box::new(self.host.clone()), route), cx);
    }

    fn start(&mut self, cx: &mut Cx<Self>) {
        let Some((sid, label)) = self.host.sessions.get(self.session_index) else { return };
        let request = Request::read(self.reverse, self.bind.read(cx).text(), self.target.read(cx).text());
        let req = match request.and_then(|r| match self.limit {
            Some(limit) => r.with_lifetime(limit),
            None => Ok(r),
        }) {
            Ok(request) => request,
            Err(why) => {
                self.notice = olo_kit::words::of(why).to_string();
                cx.invalidate();
                return;
            }
        };
        let session = if label.is_empty() { sid } else { label };
        let bind = req.bind().label();
        let target = req.target().label();
        let question = if self.reverse {
            olo_kit::tr!("Programs on {} will be able to reach {} on this computer through {} in session “{}”.", self.host.endpoint, target, bind, session)
        } else {
            olo_kit::tr!("Programs on this computer will be able to reach {} on {} through {} in session “{}”.", target, self.host.endpoint, bind, session)
        };
        let question = format!("{question}\n\n{}", closing(req.lifetime()));
        self.confirm("Open Forward", &question, "Open Forward", Action::Start(Box::new(self.host.clone()), sid.clone(), req), cx);
    }

    fn check(&mut self, cx: &mut Cx<Self>) {
        if self.busy || self.host.key != "local" {
            return;
        }
        self.busy = true;
        self.notice = olo_kit::words::tr("Checking the installed program…").to_string();
        let to = cx.messenger();
        the_hub().spawn(async move {
            to.send(Event::Checked(local::check().await.map(Box::new)));
        });
        cx.invalidate();
    }

    fn stop(&self, cx: &mut Cx<Self>) {
        let Some(row) = self.active.get(self.selected) else { return };
        let question = olo_kit::tr!("Stop {} for {}? All connections using this forward will close.", row.name, self.host.endpoint);
        self.confirm("Stop Forward", &question, "Stop Forward", Action::Stop(row.id.clone()), cx);
    }
}

impl View for Panel {
    type Message = Event;

    fn message(&mut self, event: Event, cx: &mut Cx<Self>) {
        match event {
            Event::Expired if !self.busy => return self.expired(cx),
            Event::Declined if self.requested.is_some() => cx.request_close(),
            Event::Confirmed(action) if !self.busy => {
                let permit = self.requested.as_ref().map(|r| r.permit.clone()).unwrap_or_default();
                if permit.waiting().is_err() {
                    cx.request_close();
                    return;
                }
                self.busy = true;
                self.notice = olo_kit::words::tr("Checking the connection…").to_string();
                let hub = the_hub();
                let to = cx.messenger();
                let worker = hub.clone();
                let cancel = self.cancel.clone();
                hub.spawn(async move {
                    let result = match action {
                        Action::Route(host, url) => worker.prefer_route(&host, &url).map(|_| "The next connection will use this route.".to_owned()),
                        Action::Update(plan) => {
                            let progress = to.clone();
                            local::apply(*plan, cancel, move |line| {
                                progress.send(Event::Progress(line));
                            })
                            .await
                        }
                        Action::Start(pin, sid, request) => worker.start_listener(*pin, sid, request, move || permit.begin()).await.map(|_| "The forward is open.".to_owned()),
                        Action::Stop(id) => worker.stop_listener(&id, move || permit.begin()).await.map(|_| "The forward has stopped.".to_owned()),
                    };
                    to.send(Event::Done(result));
                });
            }
            Event::Checked(result) => {
                self.busy = false;
                self.notice.clear();
                match result {
                    Ok(plan) => self.confirm("Update Rex", &plan.question(), "Update", Action::Update(plan), cx),
                    Err(why) => self.notice = olo_kit::words::of(why).to_string(),
                }
            }
            Event::Progress(line) => self.notice = olo_kit::words::of(line).to_string(),
            Event::Done(result) => {
                self.busy = false;
                if let Some(requested) = self.requested.take() {
                    let _ = requested.reply.send(result.map(|_| serde_json::json!({"host":self.host.key,"stopped":requested.stop})));
                    cx.request_close();
                    return;
                }
                self.notice = olo_kit::words::of(result.unwrap_or_else(|why| why)).to_string();
                self.refresh(cx);
            }
            _ => {}
        }
        cx.invalidate();
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.expires.abort();
        self.cancel.store(true, Ordering::Release);
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let row = || div().w_full().flex().items_center().gap(px(m::SPACING));
        let section = || div().w_full().flex().flex_col().gap(px(m::SPACING));
        let mut page = div()
            .w_full()
            .flex()
            .flex_col()
            .p(px(m::WINDOW_INSET))
            .gap(px(m::SECTION))
            .child(section().child(StringView::new(self.host.label.clone()).bold(true).cut(true)).child(StringView::new(self.host.endpoint.clone()).wrap(true).dim(true)));
        let mut status = row();
        if let Some(line) = &self.host.runtime {
            status = status.child(StringView::new(line.clone()).dim(true));
        }
        if self.requested.is_none() && the_hub().plugin_sign_in(&self.host.key).is_some() {
            status = status.child(div().flex_1()).child(Button::new("Sign In…").enabled(!self.busy).on_click(cx.listener(|v: &mut Self, _, cx| {
                if cx.is_window_active()
                    && let Some((title, message)) = the_hub().plugin_sign_in(&v.host.key)
                {
                    super::sign_in::network_login(title, &message);
                }
            })));
        } else if self.requested.is_none() && self.host.key == "local" && local::available() {
            status = status.child(div().flex_1()).child(Button::new("Check Server Update…").enabled(!self.busy).on_click(cx.listener(|v: &mut Self, _, cx| v.check(cx))));
        } else if self.requested.is_none() && super::managed_host(the_hub(), &self.host.key).is_some() {
            status = status.child(div().flex_1()).child(Button::new("Manage Server…").enabled(!self.busy).on_click(cx.listener(|v: &mut Self, _, _| server::open(&v.host.key, false))));
        }
        page = page.child(status);
        if self.requested.is_none() && !self.routes.is_empty() {
            let choices = (1..=self.routes.len()).map(|i| olo_kit::tr!("Route {}", i).into()).collect();
            let pick =
                MenuField::new("host-routes", choices, self.route_index).name("Saved routes").enabled(self.routes.len() > 1 && !self.busy).on_change(cx.listener(|v: &mut Self, index: &usize, cx| {
                    if let Some(address) = v.routes.get(*index) {
                        v.route_index = *index;
                        v.route.update(cx, |field, cx| field.set_text(address.clone(), cx));
                        cx.invalidate();
                    }
                }));
            page = page.child(
                section()
                    .child(StringView::new("Preferred route").bold(true))
                    .child(
                        row()
                            .child(pick)
                            .child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.route)))
                            .child(Button::new("Use Route…").enabled(!self.busy).on_click(cx.listener(|v: &mut Self, _, cx| v.choose(cx)))),
                    )
                    .child(StringView::new("Include the account in the address. Save other accounts as separate hosts.").dim(true).wrap(true)),
            );
        }
        if self.requested.as_ref().is_none_or(|r| !r.stop) {
            let labels = if self.host.sessions.is_empty() {
                vec!["No open session".into()]
            } else {
                self.host.sessions.iter().map(|(id, label)| if label.is_empty() { id.clone().into() } else { label.clone().into() }).collect()
            };
            let sessions = MenuField::new("listener-session", labels, self.session_index).label("Session:").enabled(self.host.sessions.len() > 1 && !self.busy).on_change(cx.listener(
                |v: &mut Self, index: &usize, cx| {
                    v.session_index = *index;
                    cx.invalidate();
                },
            ));
            let direction = MenuField::new("listener-direction", vec!["This computer".into(), "Remote host".into()], usize::from(self.reverse)).label("Listen on:").enabled(!self.busy).on_change(
                cx.listener(|v: &mut Self, index: &usize, cx| {
                    v.reverse = *index == 1;
                    cx.invalidate();
                }),
            );
            let choices = LIMITS.iter().map(|(label, _)| (*label).into()).collect();
            let position = LIMITS.iter().position(|(_, value)| *value == self.limit).unwrap_or(0);
            let lifetime = MenuField::new("listener-limit", choices, position).label("Close:").enabled(!self.busy).on_change(cx.listener(|v: &mut Self, index: &usize, cx| {
                if let Some((_, selected)) = LIMITS.get(*index) {
                    v.limit = *selected;
                    cx.invalidate();
                }
            }));
            let field = |label, input| div().flex_1().min_w_0().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new(label)).child(input);
            page = page.child(
                section()
                    .child(StringView::new("New forward").bold(true))
                    .child(row().child(direction).child(div().flex_1().min_w_0().child(sessions)))
                    .child(row().child(field("Listener", TextControl::new(cx, &self.bind))).child(field("Destination", TextControl::new(cx, &self.target))))
                    .child(StringView::new("Use a loopback port or an absolute Unix socket path. A listener port of 0 picks a free port.").dim(true).wrap(true))
                    .child(row().child(lifetime))
                    .child(row().justify_end().child(Button::new("Open Forward…").enabled(!self.host.sessions.is_empty() && !self.busy).on_click(cx.listener(|v: &mut Self, _, cx| v.start(cx))))),
            );
        }
        if self.requested.as_ref().is_none_or(|r| r.stop)
            && let Some(active) = self.active.get(self.selected)
        {
            let labels = self.active.iter().map(|e| e.name.clone().into()).collect();
            let pick = MenuField::new("active-forward", labels, self.selected).name("Open forwards").enabled(!self.busy).on_change(cx.listener(|v: &mut Self, index: &usize, cx| {
                v.selected = *index;
                cx.invalidate();
            }));
            page = page.child(
                section()
                    .child(StringView::new("Open forwards").bold(true))
                    .child(row().child(div().flex_1().min_w_0().child(pick)).child(Button::new("Stop Forward…").enabled(!self.busy).on_click(cx.listener(|v: &mut Self, _, cx| v.stop(cx)))))
                    .child(StringView::new(active.detail.clone()).dim(true).wrap(true)),
            );
        }
        if !self.notice.is_empty() {
            page = page.child(StringView::new(self.notice.clone()).wrap(true));
        }
        page.child(
            row()
                .child(Button::new("Refresh").enabled(!self.busy).on_click(cx.listener(|v: &mut Self, _, cx| v.refresh(cx))))
                .child(div().flex_1())
                .child(Button::new(if self.requested.is_some() { "Cancel" } else { "Done" }).enabled(!self.busy).default(true).on_click(cx.listener(|_: &mut Self, _, cx| cx.request_close()))),
        )
    }
}
