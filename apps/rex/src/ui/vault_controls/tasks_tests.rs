use super::*;
use olo_kit::lint::{Lint, drawn, until_drawn};
use olo_secret_vault::Item;

struct Desk(Surface);

impl View for Desk {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        self.0.element()
    }
}

fn settled(window: &WindowHandle<Desk>) {
    until_drawn(window, "the current vault list", |desk, cx| {
        let v = desk.0.pane.read(cx);
        v.status.ready && v.filter.is_none()
    });
}

#[test]
fn changing_tabs_and_layers_keeps_only_the_visible_selection_and_refreshes_the_open_picker() {
    if !crate::ui::client_tests::isolated(std::thread::current().name().unwrap(), true) {
        return;
    }
    let _lint = Lint::new();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).build().unwrap();
    let items = ["Cedar", "Rowan"].map(|name| Item { id: name.into(), name: name.into(), source: Source::Custom, grants: vec![Grant { scope: Scope::Everywhere, until: None }] });
    let passwords = [("Mail", "North"), ("Build", "South")].map(|(name, account)| vault::Password { id: name.into(), name: name.into(), vault: "Work".into(), username: account.into() });
    let client = vault::test_picker(rt.handle().clone(), Status { ready: true, items: items.into(), ..Default::default() }, passwords.into());
    let window = olo_kit::open_window(WindowOptions::new("Secrets Vault", 820., 514.), move |cx| {
        let layout = Layout {
            rex: true,
            link_at_bottom: true,
            tools: vec![Tool::Passwords, Tool::Access, Tool::History],
            pages: vec![Page::Entries, Page::Access, Page::History],
            sections: vec![VaultSection::Search, VaultSection::Tools, VaultSection::Entries, VaultSection::Status],
            accounts: true,
            source: false,
            minutes: vec![],
            all_hosts: false,
            always: false,
            custom: false,
        };
        Desk(Surface { pane: cx.new_view(|cx| Vault::new(layout, client, None, cx)) })
    });
    settled(&window);
    window.update(|desk, cx| {
        assert!(desk.0.command("vault-tool-SelectAll", cx));
        desk.0.pane.update(cx, |v, cx| {
            // Both inputs arrive in one window turn. The search worker can only deliver its rows later.
            v.query.update(cx, |q, cx| q.set_text("Rowan", cx));
            v.rebuild(cx);
            v.navigate(1, cx);
        });
    });
    settled(&window);
    window.update(|desk, cx| desk.0.pane.update(cx, |v, cx| v.show_access(true, cx)));
    settled(&window);
    window.update(|desk, cx| {
        let mut layout = desk.0.pane.update(cx, |v, cx| {
            assert_eq!(v.page, Page::Access);
            assert_eq!(v.rows.len(), 1);
            assert_eq!(v.rows[0].cells[0], "Rowan");
            v.navigate(2, cx);
            assert_eq!(v.page, Page::History);
            v.layout.clone()
        });
        // History still has a menu command, but it is no longer a tab.
        layout.pages.pop();
        desk.0.configure(&layout, cx);
    });
    settled(&window);
    let picker = drawn(&window, |cx| {
        cx.update_main_view(|desk: &mut Desk, cx| {
            let v = desk.0.pane.read(cx);
            assert_eq!(v.page, Page::Entries);
            assert_eq!(v.query.read(cx).text(), "Rowan");
            assert_eq!(v.item_ids(), ["Rowan"]);
            assert!(desk.0.command("vault-tool-Passwords", cx));
            desk.0.pane.read(cx).dialog.as_ref().unwrap().window.clone()
        })
        .unwrap()
    });
    until_drawn(&picker, "the two Passwords fields", |v, _| v.job.is_none() && v.status.passwords.is_some() && v.filter.is_none());
    picker.update(|v, cx| {
        v.query.focus(cx);
        v.query.update(cx, |q, cx| q.set_text("South", cx));
        v.rebuild(cx);
    });
    until_drawn(&picker, "the filtered Passwords list", |v, _| v.filter.is_none());
    picker.update(|v, cx| {
        assert!(v.query.is_focused(cx));
        assert_eq!(v.rows.len(), 1);
        v.list.select_row(0);
        assert!(v.status_line().contains("South"));
    });
    drawn(&window, |cx| {
        cx.update_main_view(|desk: &mut Desk, cx| {
            let mut layout = desk.0.pane.read(cx).layout.clone();
            layout.sections.retain(|s| *s != VaultSection::Search);
            layout.accounts = false;
            desk.0.configure(&layout, cx);
        })
        .unwrap()
    });
    until_drawn(&picker, "the same picker after the layer change", |v, _| v.filter.is_none());
    picker.update(|v, cx| {
        assert!(v.list.is_focused(cx));
        assert_eq!(v.rows.len(), 2);
        assert!(v.status_line().contains("Build") && !v.status_line().contains("South"));
    });
    drawn(&picker, |_| ());
    picker.close();
    window.close();
}
