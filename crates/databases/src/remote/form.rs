//! Credentials live in a native child dialog. It returns one session
//! directly to its owner and always clears the fields on the way out.

use super::*;
use olo_kit::{
    Child, Element, InteractiveElement as _, KeyDownEvent, ParentElement as _, Styled as _, View, WindowOptions, div, metrics as m, open_window_here, px,
    widgets::{Button, MenuField, StringView, TextControl, TextField, TextFieldEvent, button_row, divider_for, inline_error},
};

struct Login {
    server: Server,
    host: Child<TextField>,
    port: Child<TextField>,
    database: Child<TextField>,
    username: Child<TextField>,
    password: Child<TextField>,
    error: Option<String>,
    done: Option<Box<dyn FnOnce(Option<Connection>) + Send>>,
}

pub(crate) fn connect(cx: &mut Cx<Workspace>) {
    let owner = cx.doer();
    let options = WindowOptions { fixed: true, ..WindowOptions::new("Connect to Server", 468., 1.).dialog().fits_content().closes_with_parent() };
    let shown = open_window_here(cx, options, move |cx| {
        let done = Box::new(move |connection: Option<Connection>| {
            owner.run(move |v, cx| match connection {
                Some(session) => v.connected(session, cx),
                None => v.connection_cancelled(cx),
            });
        });
        let host = cx.new_view(|_| TextField::new().name("Server").hint("Host name or IP address").no_controls().max_len(253).keeps_enter());
        let port = cx.new_view(|_| TextField::new().name("Port").with_text("5432").no_controls().max_len(5).keeps_enter());
        let database = cx.new_view(|_| TextField::new().name("Database").no_controls().max_len(128).keeps_enter());
        let username = cx.new_view(|_| TextField::new().name("Username").secret(true).no_controls().max_len(256).keeps_enter());
        let password = cx.new_view(|_| TextField::new().name("Password").password(true).secret(true).max_len(1024).keeps_enter());
        for (i, field) in [&host, &port, &database, &username, &password].into_iter().enumerate() {
            cx.subscribe(field, move |v: &mut Login, event: &TextFieldEvent, cx| {
                if matches!(event, TextFieldEvent::Entered) {
                    match i {
                        0 => v.port.focus(cx),
                        1 => v.database.focus(cx),
                        2 => v.username.focus(cx),
                        3 => v.password.focus(cx),
                        _ => v.submit(cx),
                    }
                } else {
                    v.error = None;
                    cx.invalidate();
                }
            });
        }
        host.focus(cx);
        cx.activate_window();
        Login { server: Server::Postgres, host, port, database, username, password, error: None, done: Some(done) }
    });
    if shown.is_none() {
        owner_cancelled(cx);
    }
}

fn owner_cancelled(cx: &mut Cx<Workspace>) {
    cx.doer().run(|v, cx| v.connection_cancelled(cx));
}

impl Login {
    fn submit(&mut self, cx: &mut Cx<Self>) {
        let host = self.host.read(cx).text().trim();
        let port = self.port.read(cx).text().parse::<u16>().unwrap_or_default();
        let db = self.database.read(cx).text().trim();
        let username = self.username.read(cx).text();
        let password = self.password.read(cx).text();
        let host_ok = host.parse::<std::net::IpAddr>().is_ok()
            || host.split('.').all(|part| !part.is_empty() && part.len() <= 63 && !part.starts_with('-') && !part.ends_with('-') && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        if !host_ok || port == 0 || db.is_empty() || username.is_empty() || password.is_empty() || password.contains('\0') {
            self.error = Some(tr!("Enter a server, port, database, username and password.").into());
            cx.invalidate();
            return;
        }
        let session = Connection(Arc::new(Settings {
            server: self.server,
            host: host.into(),
            port,
            database: db.into(),
            username: Zeroizing::new(username.to_owned()),
            password: Zeroizing::new(password.to_owned()),
        }));
        if let Some(done) = self.done.take() {
            done(Some(session));
        }
        cx.request_close();
    }
}

impl View for Login {
    type Message = ();
    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let labels = ["Database type:", "Server:", "Port:", "Database:", "Username:", "Password:"];
        let divider = divider_for(&labels);
        let menu = MenuField::new("db-server", vec!["PostgreSQL".into(), "MySQL".into()], usize::from(self.server == Server::Mysql)).label(labels[0]).divider(divider).width(divider + 152.).on_change(
            cx.listener(|v, &i, cx| {
                v.server = if i == 0 { Server::Postgres } else { Server::Mysql };
                v.port.update(cx, |f, cx| f.set_text(if i == 0 { "5432" } else { "3306" }, cx));
                cx.invalidate();
            }),
        );
        let mut body = div().flex().flex_col().p(px(m::WINDOW_INSET)).gap(px(m::SPACING)).child(menu).on_key_down(cx.listener(|_, event: &KeyDownEvent, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                cx.request_close();
            }
        }));
        for (field, label) in [&self.host, &self.port, &self.database, &self.username, &self.password].into_iter().zip(&labels[1..]) {
            body = body.child(TextControl::new(cx, field).label(*label).divider(divider));
        }
        body = body.child(StringView::new("Connections are read-only and require a trusted TLS certificate. The password stays in memory until you disconnect.").wrap(true));
        if let Some(error) = &self.error {
            body = body.child(inline_error(error.clone()));
        }
        body.child(
            button_row().child(Button::new("Cancel").on_click(cx.listener(|_, _, cx| cx.request_close()))).child(Button::new("Connect").default(true).on_click(cx.listener(|v, _, cx| v.submit(cx)))),
        )
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.password.update(cx, TextField::clear_secret);
        self.username.update(cx, TextField::clear_secret);
        if let Some(done) = self.done.take() {
            done(None);
        }
    }
}
