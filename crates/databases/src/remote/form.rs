//! Credentials live in a native child dialog. It returns one session
//! directly to its owner and always clears the fields on the way out.

use super::*;
use olo_kit::{
    Child, Element, InteractiveElement as _, KeyDownEvent, ParentElement as _, Styled as _, View, WindowOptions, div, metrics as m, open_window_here, px,
    widgets::{Button, MenuField, StringView, TextControl, TextField, TextFieldEvent, button_row, divider_for, inline_error},
};

pub(super) struct Login {
    server: Server,
    host: Child<TextField>,
    port: Child<TextField>,
    database: Child<TextField>,
    username: Child<TextField>,
    password: Child<TextField>,
    saved: Option<login::Saved>,
    error: Option<String>,
    done: Option<Box<dyn FnOnce(Option<Connection>) + Send>>,
}

pub(super) fn connect(cx: &mut Cx<Workspace>, saved: Option<login::Saved>) -> Option<olo_kit::WindowHandle<Login>> {
    let scoped = saved.is_some();
    let owner = cx.doer();
    let options = WindowOptions { fixed: true, ..WindowOptions::new("Connect to Server", 468., 1.).dialog().fits_content().closes_with_parent() };
    let shown = open_window_here(cx, options, move |cx| {
        let done = Box::new(move |connection: Option<Connection>| {
            owner.run(move |v, cx| {
                if let Some(session) = connection
                    && (!scoped || v.logins.dialog.take().is_some())
                {
                    v.connected(session, cx);
                } else {
                    v.logins.dialog = None;
                    v.connection_cancelled(cx);
                }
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
                        _ => v.submit(false, cx),
                    }
                } else {
                    if i < 4 && matches!(event, TextFieldEvent::Changed) {
                        // A paste can still be on its way for the previous account.
                        v.password.update(cx, TextField::clear_secret);
                    }
                    v.error = None;
                    cx.invalidate();
                }
            });
        }
        if let Some(login) = &saved {
            login.set_form(Some(cx.invalidator()));
        }
        host.focus(cx);
        cx.activate_window();
        Login { server: Server::Postgres, host, port, database, username, password, saved, error: None, done: Some(done) }
    });
    if shown.is_none() {
        owner_cancelled(cx);
    }
    shown.filter(|_| scoped).map(|window| window.handle(cx))
}

fn owner_cancelled(cx: &mut Cx<Workspace>) {
    cx.doer().run(|v, cx| v.connection_cancelled(cx));
}

impl Login {
    fn submit(&mut self, saved: bool, cx: &mut Cx<Self>) {
        if saved && (olo_kit::agent::invoking() || !cx.is_window_active() || !cx.is_window_shown()) {
            return;
        }
        let host = self.host.read(cx).text().trim();
        let port = self.port.read(cx).text().parse::<u16>().unwrap_or_default();
        let db = self.database.read(cx).text().trim();
        let username = self.username.read(cx).text();
        let password = self.password.read(cx).text();
        let host_ok = host.parse::<std::net::IpAddr>().is_ok()
            || host.split('.').all(|part| !part.is_empty() && part.len() <= 63 && !part.starts_with('-') && !part.ends_with('-') && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        if !host_ok || port == 0 || db.is_empty() || username.is_empty() || !saved && (password.is_empty() || password.contains('\0')) {
            self.error = Some(if saved { tr!("Enter a server, port, database and username.") } else { tr!("Enter a server, port, database, username and password.") }.into());
            cx.invalidate();
            return;
        }
        let sign_in = if saved {
            let Some(access) = self.saved.as_ref().filter(|a| a.live() && password.is_empty()) else {
                self.error = Some(tr!("This permission changed. Review it again.").into());
                cx.invalidate();
                return;
            };
            SignIn::Saved(access.clone())
        } else {
            SignIn::Typed(Zeroizing::new(password.to_owned()))
        };
        let session = Connection(Arc::new(Settings { server: self.server, host: host.into(), port, database: db.into(), username: Zeroizing::new(username.to_owned()), sign_in }));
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
                v.password.update(cx, TextField::clear_secret);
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
        if self.saved.as_ref().is_some_and(login::Saved::live) {
            body = body.child(
                StringView::new("Databases opens read-only connections using a trusted TLS certificate. Enter a password or choose a saved login. Passwords checks access each time you connect.")
                    .wrap(true),
            );
            body = body.child(button_row().child(Button::new("Choose from Passwords…").enabled(self.password.read(cx).text().is_empty()).on_click(cx.listener(|v, _, cx| v.submit(true, cx)))));
        } else {
            body = body.child(StringView::new("Connections are read-only and require a trusted TLS certificate. The password stays in memory until you disconnect.").wrap(true));
        }
        if let Some(error) = &self.error {
            body = body.child(inline_error(error.clone()));
        }
        body.child(
            button_row()
                .child(Button::new("Cancel").on_click(cx.listener(|_, _, cx| cx.request_close())))
                .child(Button::new("Connect").default(true).on_click(cx.listener(|v, _, cx| v.submit(false, cx)))),
        )
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        if let Some(login) = self.saved.take() {
            login.set_form(None);
        }
        self.password.update(cx, TextField::clear_secret);
        self.username.update(cx, TextField::clear_secret);
        if let Some(done) = self.done.take() {
            done(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::{
        lint::{self, drawn},
        open_window,
    };
    use std::sync::mpsc;

    #[test]
    fn changing_the_database_or_account_requires_a_fresh_typed_password() {
        let _lint = lint::Lint::new();
        let owner = open_window(WindowOptions::new("Databases", 850., 512.), Workspace::new);
        drawn(&owner, |cx| cx.headless_active(true));
        lint::until_drawn(&owner, "the database window", |v, cx| v.can_switch() && cx.is_window_active());
        assert!(drawn(&owner, |cx| cx.command("connect")));
        // Take the normal Connect result here. No server or Passwords request leaves this test.
        let (send, response) = mpsc::channel();
        let mut forms = olo_kit::ask_windows(lint::HANG_GUARD, move |cx| {
            cx.update_main_view(|v: &mut Login, cx| {
                let send = send.clone();
                v.done = Some(Box::new(move |answer| send.send(answer).unwrap()));
                cx.view_handle()
            })
        });
        let form = forms.pop().expect("Connect to Server");
        drawn(&form, |cx| cx.headless_active(true));
        lint::until_drawn(&form, "the active sign-in form", |_, cx| cx.is_window_active() && cx.is_window_shown());
        lint::settle(&form);
        let enter = || {
            form.update(|v, cx| v.password.update(cx, |f, cx| f.replace_all("test marker", cx)));
            let nodes = drawn(&form, |cx| olo_kit::agent::tree(cx).nodes);
            assert_eq!(nodes.iter().filter(|n| n.role == "PasswordInput" && n.value.is_none()).count(), 2);
        };
        let cleared = || {
            assert!(drawn(&form, |cx| cx.update_main_view(|v: &mut Login, cx| v.password.read(cx).text().is_empty()).unwrap()));
        };
        for index in 0..4 {
            enter();
            form.update(move |v, cx| {
                let (field, edit) = [(&v.host, "db.example.test"), (&v.port, "5433"), (&v.database, "Orders"), (&v.username, "Reader")][index];
                field.update(cx, |f, cx| f.replace_all(edit, cx));
            });
            cleared();
        }

        enter();
        let at = drawn(&form, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "ComboBox" && n.value.as_ref().map(|s| s.as_str()) == Some("PostgreSQL")).unwrap().bounds.center());
        drawn(&form, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        lint::until_drawn(&form, "the database type menu", |_, cx| olo_kit::menu::shown(cx).is_some());
        assert!(drawn(&form, |cx| {
            let menu = olo_kit::menu::shown(cx).unwrap();
            menu.items.iter().any(|item| match item {
                olo_kit::menu::MenuItem::Action(a) if a.label == "MySQL" => olo_kit::menu::choose_shown(cx, &a.command),
                _ => false,
            })
        }));
        lint::until_drawn(&form, "the MySQL form", |v, cx| {
            v.port.read(cx).text() == "3306" && olo_kit::menu::shown(cx).is_none() && cx.agent_nodes().iter().any(|n| n.role == "ComboBox" && n.value.as_ref().map(|s| s.as_str()) == Some("MySQL"))
        });
        cleared();

        // An empty password field can still be waiting for a paste.
        olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("pending marker".to_owned()));
        form.update(|v, cx| {
            v.password.update(cx, |f, cx| f.paste_from_clipboard(cx));
            v.username.update(cx, |f, cx| f.replace_all("Analyst", cx));
        });
        drawn(&form, |_| ());
        let (sent, delivered) = mpsc::channel();
        olo_kit::clipboard::paste_item(move |item| sent.send(item.and_then(|i| i.text())).unwrap());
        assert_eq!(delivered.recv_timeout(lint::DRAWN_GUARD).unwrap().as_deref(), Some("pending marker"));
        cleared();

        enter();
        let connect = drawn(&form, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.name.as_ref().map(|s| s.as_str()) == Some(tr!("Connect"))).unwrap().bounds.center());
        drawn(&form, move |cx| cx.headless_click(connect)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        let Connection(settings) = response.recv_timeout(lint::HANG_GUARD).unwrap().unwrap();
        assert!(settings.server == Server::Mysql && settings.port == 3306 && settings.username.as_str() == "Analyst");
        assert!(matches!(&settings.sign_in, SignIn::Typed(value) if value.as_str() == "test marker"));
        owner.close();
    }
}
