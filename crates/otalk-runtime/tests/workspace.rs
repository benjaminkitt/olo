//! The native window and saved checks use the same workspace description.
use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Node, Runtime, View};

fn runtime(app: &str, checks: &str) -> Runtime {
    let program = compile(Inputs { app, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    Runtime::new(Arc::new(program)).unwrap()
}

fn node<'a>(view: &'a View, key: &str) -> &'a Node {
    view.walk().find(|n| n.key == key).unwrap_or_else(|| panic!("Missing {key} in {view:?}"))
}

fn shown(view: &View, key: &str, expected: bool) {
    let n = node(view, key);
    assert_eq!(n.props.get("away").and_then(|v| v.as_bool()).unwrap_or(false), !expected, "{key} in {view:?}");
    if !expected {
        assert!(n.callbacks.is_empty(), "{n:?}");
        assert!(!n.props.contains_key("focus"), "{n:?}");
    }
}

fn press(vm: &mut Runtime, view: &View, key: &str) {
    vm.invoke(node(view, key).callbacks["press"], &[]).unwrap();
}

const INBOX: &str = r#"app Inbox {
    state selected = true
    state query = ""
    state subject = "Draft"
    view {
        Workspace(density: .compact, balance: .trailing) {
            Toolbar(scope: .list, id: "search") {
                Field(query, name: "Search", id: "query", focus: true, change: t => query = t)
            }
            TabBar(scope: .detail, id: "tabs") {
                Button("Conversation", id: "conversation", press: () => selected = true)
            }
            Toolbar(id: "common") {
                Button("Back", id: "plain", press: () => query = "")
                Button("Folders", kind: .navigate, id: "folders", press: () => query = "")
            }
            Pane(.list, id: "list") {
                Section(id: "results") {
                    Button("Open message", id: "open", away: false, press: () => selected = true)
                }
            }
            Pane(.detail, active: selected, id: "detail") {
                ActionBar {
                    Button("Inbox", kind: .back, id: "back", press: () => selected = false)
                    Button("Delete", kind: .destructive, id: "delete", press: () => selected = false)
                    Button("Archive", id: "archive", away: true, press: () => selected = false)
                }
                Labeled("Subject") { Field(subject, id: "subject", change: t => subject = t) }
            }
        }
    }
}"#;

#[test]
fn a_short_tile_drops_the_list_and_scoped_bar_before_the_worker_replies() {
    let mut vm = runtime(INBOX, "");
    let wide = vm.render(840., 560.).unwrap();
    let compact = vm.render(330., 181.).unwrap();
    let keys = |view: &View, w, h| view.nodes[0].visible_children(w, h).map(|n| n.key.clone()).collect::<Vec<_>>();
    assert_eq!(keys(&wide, 330., 181.), ["tabs", "common", "detail"]);
    assert_eq!(keys(&wide, 330., 181.), keys(&compact, 330., 181.));
    assert_eq!(keys(&compact, 840., 560.), ["tabs", "common", "detail"]);
    assert_eq!(keys(&wide, 840., 560.), ["search", "tabs", "common", "list", "detail"]);
}

#[test]
fn resizing_collapses_the_list_and_its_bar_only_in_compact_windows() {
    let mut vm = runtime(INBOX, "");
    let keys = |view: &View| view.walk().map(|n| n.key.clone()).collect::<Vec<_>>();
    let original = keys(&vm.render(840., 560.).unwrap());
    for (width, height, compact) in [(720., 200., false), (719.5, 340., false), (719.5, 339.5, true), (320., 176., true), (840., 560., false)] {
        let view = vm.render(width, height).unwrap();
        assert_eq!(keys(&view), original);
        for key in ["list", "results", "open", "search", "query"] {
            shown(&view, key, !compact);
        }
        for key in ["detail", "subject", "tabs", "conversation", "common", "plain", "delete"] {
            shown(&view, key, true);
        }
        shown(&view, "back", compact);
        shown(&view, "archive", false);
        shown(&view, "folders", false);
        assert_eq!(node(&view, "back").callbacks.contains_key("press"), compact);
        assert!(node(&view, "delete").callbacks.contains_key("press"));
        if !compact {
            assert_eq!(node(&view, "query").props["focus"], true);
            assert!(node(&view, "query").callbacks.contains_key("change"));
        }
    }
}

#[test]
fn the_current_frame_cannot_invoke_a_suppressed_action_even_by_id() {
    let app = r#"app Pages {
        state count = 0
        view {
            Workspace {
                Toolbar { Button("Before", id: "before", press: () => count += 1) }
                Pane(.list) { Button("Hidden", id: "hidden", press: () => count += 1) }
                Pane(.detail) { Button("After", id: "after", press: () => count += 1) }
            }
        }
    }"#;
    let mut vm = runtime(app, "");
    let view = vm.render(360., 240.).unwrap();
    shown(&view, "hidden", false);
    // The builder assigns IDs in source order before the workspace closes.
    // Another window can allocate IDs in the same interval.
    let before = node(&view, "before").callbacks["press"];
    let after = node(&view, "after").callbacks["press"];
    assert!(after > before + 1);
    for id in before + 1..after {
        assert!(vm.invoke(id, &[]).is_err(), "A hidden callback remained live");
    }
    vm.invoke(after, &[]).unwrap();
}

#[test]
fn back_and_selection_switch_panes_without_losing_edits_or_reusing_handlers() {
    let mut vm = runtime(INBOX, "");
    let wide = vm.render(900., 400.).unwrap();
    let old = node(&wide, "open").callbacks["press"];
    let detail = vm.render(380., 260.).unwrap();
    assert!(vm.invoke(old, &[]).is_err());
    press(&mut vm, &detail, "back");
    let list = vm.render(380., 260.).unwrap();
    shown(&list, "open", true);
    for key in ["detail", "back", "subject", "delete", "tabs", "conversation"] {
        shown(&list, key, false);
    }
    assert_eq!(node(&list, "query").props["focus"], true);
    let checks = r#"check reading "Move between the message and its list" {
        resize(360, 240)
        expect !screen.has("Search")
        fill("Subject", "Friday")
        click("Inbox")
        expect !screen.has("Conversation")
        expect !screen.has("Subject")
        type("Marina")
        click("Open message")
        expect screen.text("Subject") == "Friday"
        resize(720, 240)
        expect screen.text("Search") == "Marina"
        expect !screen.has("Inbox")
        expect screen.has("Back")
    }"#;
    runtime(INBOX, checks).run_check(0).unwrap();
}

#[test]
fn the_navigator_takes_over_a_narrow_workspace_and_stays_beside_a_wide_one() {
    let app = r#"app Folders {
        state browsing = false
        view {
            Workspace {
                Toolbar {
                    Button("Browse", kind: .navigate, id: "browse", press: () => browsing = !browsing)
                    Button("Return", kind: .back, id: "return", press: () => browsing = false)
                }
                TabBar(scope: .navigator, id: "places") { Text("Places") }
                Pane(.navigator, active: browsing, id: "navigation") {
                    Button("Choose", id: "choose", press: () => browsing = false)
                }
                Pane(.detail, id: "file") { Text("Resume") }
                Pane(.inspector, id: "metadata") { Text("Modified yesterday") }
            }
        }
    }"#;
    let mut vm = runtime(app, "");
    let detail = vm.render(719., 600.).unwrap();
    shown(&detail, "navigation", false);
    shown(&detail, "places", false);
    shown(&detail, "file", true);
    press(&mut vm, &detail, "browse");
    for height in [600., 230.] {
        let navigator = vm.render(719., height).unwrap();
        for key in ["navigation", "places", "choose", "browse"] {
            shown(&navigator, key, true);
        }
        for key in ["file", "metadata", "return"] {
            shown(&navigator, key, false);
        }
    }
    let navigator = vm.render(380., 240.).unwrap();
    press(&mut vm, &navigator, "choose");
    let wide = vm.render(720., 240.).unwrap();
    for key in ["navigation", "places", "file", "metadata"] {
        shown(&wide, key, true);
    }
    shown(&wide, "browse", false);
    let normal = runtime(&app.replace("active: browsing, ", ""), "").render(500., 400.).unwrap();
    shown(&normal, "navigation", false);
    shown(&normal, "browse", true);
}

#[test]
fn a_scoped_bar_follows_all_active_panes_of_its_kind_and_respects_explicit_away() {
    let app = r#"app Notes {
        state inspecting = true
        view {
            Workspace {
                Toolbar(scope: .document, id: "tools") { Text("Format") }
                TabBar(scope: .inspector, away: true, id: "hidden") { Text("Fonts", id: "fonts") }
                Toolbar(scope: .navigator, id: "absent") { Text("Pages") }
                Pane(.document, active: false, id: "closed") { Text("First") }
                Pane(.document, id: "draft") { Text("Second") }
                Pane(.document, id: "copy") { Text("Third") }
                Pane(.inspector, active: inspecting, id: "inspector") {
                    Button("Done", kind: .back, id: "done", press: () => inspecting = false)
                }
                Pane(.navigator, away: true, active: true, id: "pages") { Text("Order") }
                Toolbar { Button("Show pages", kind: .navigate, id: "show") }
            }
        }
    }"#;
    let mut vm = runtime(app, "");
    for (width, height, compact) in [(720., 220., false), (410., 340., false), (410., 220., true)] {
        let view = vm.render(width, height).unwrap();
        for key in ["absent", "hidden", "fonts", "closed", "pages", "show"] {
            shown(&view, key, false);
        }
        for key in ["draft", "copy", "tools"] {
            shown(&view, key, !compact);
        }
        shown(&view, "inspector", true);
        shown(&view, "done", compact);
        if compact {
            press(&mut vm, &view, "done");
        }
    }
    let document = vm.render(410., 220.).unwrap();
    shown(&document, "inspector", false);
    shown(&document, "tools", true);
    shown(&document, "draft", true);
}

#[test]
fn navigation_visibility_is_local_to_each_workspace() {
    let app = r#"app Standalone {
        view {
            Panel {
                Toolbar(scope: .list) {
                    Button("Previous", kind: .back, id: "previous")
                    Button("Places", kind: .navigate, id: "places")
                }
            }
        }
    }"#;
    let view = runtime(app, "").render(840., 560.).unwrap();
    shown(&view, "previous", true);
    shown(&view, "places", true);
}
