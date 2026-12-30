use super::*;

fn rows(lines: &[(&str, bool)], cols: usize) -> Vec<(Vec<char>, bool)> {
    lines.iter().map(|(l, wrap)| (l.chars().chain(std::iter::repeat(' ')).take(cols).collect(), *wrap)).collect()
}

fn url(h: &Hover) -> &str {
    match &h.target {
        LinkTarget::Url(u) => u,
        LinkTarget::FilePath { path, .. } => path,
    }
}

/// A page of a host's own is opened here at the name it was given
/// (a cookie for localhost isn't one for 127.0.0.1), at the port its
/// forward has here.
#[test]
fn a_hosts_page_keeps_its_name_here() {
    let at = |url: &str| parse_localhost_url(url).map(|(host, port, tmpl)| (host, port, tmpl.replacen("{PORT}", "5173", 1)));
    assert_eq!(at("http://localhost:5173/sign-in?next=/"), Some(("localhost".into(), 5173, "http://localhost:5173/sign-in?next=/".into())));
    assert_eq!(at("http://localhost:8080?x=1"), Some(("localhost".into(), 8080, "http://localhost:5173?x=1".into())));
    assert_eq!(at("http://localhost:8080#top"), Some(("localhost".into(), 8080, "http://localhost:5173#top".into())));
    assert_eq!(at("HTTPS://LOCALHOST:8443/SignIn?next={PORT}#Top"), Some(("localhost".into(), 8443, "https://localhost:5173/SignIn?next={PORT}#Top".into())));
    assert_eq!(at("http://127.0.0.1:8000/a"), Some(("127.0.0.1".into(), 8000, "http://127.0.0.1:5173/a".into())));
    assert_eq!(at("http://0.0.0.0:3000"), Some(("127.0.0.1".into(), 3000, "http://localhost:5173".into())));
    assert_eq!(at("https://[::1]:9000/x"), Some(("::1".into(), 9000, "https://localhost:5173/x".into())));
    assert_eq!(at("http://example.com:80/"), None);
}

#[test]
fn an_address_is_found_whole_wherever_it_is_pointed_at() {
    let none = |_: usize, _: usize| None;
    // On one row: the address without the full stop after it.
    let one = rows(&[("see https://example.com/a(b)c. ok", false)], 40);
    let h = hover(&one, 0, 8, &none).unwrap();
    assert!(!h.named);
    assert_eq!(url(&h), "https://example.com/a(b)c");
    assert_eq!((h.cells.first(), h.cells.last(), h.cells.len()), (Some(&(0, 4)), Some(&(0, 28)), 25));
    assert!(hover(&one, 0, 1, &none).is_none(), "a word isn't one");
    assert!(hover(&one, 0, 3, &none).is_none(), "nor a space");
    // A line of the program's wrapped by the terminal over two
    // rows: the whole address from either row.
    let wrapped = rows(&[("open https://example.com/a/very/long/pa", true), ("th/to/a/page?q=1 now", false)], 39);
    for (r, c) in [(0, 10), (1, 3)] {
        let h = hover(&wrapped, r, c, &none).unwrap();
        assert_eq!(url(&h), "https://example.com/a/very/long/path/to/a/page?q=1");
        assert_eq!((h.cells[0], *h.cells.last().unwrap()), ((0, 5), (1, 15)));
    }
    assert!(hover(&wrapped, 1, 18, &none).is_none());
    // A word the program broke over rows itself (Claude Code's way).
    let broken = rows(&[("⏺ See https://github.com/anthropics/claude-", false), ("  code/issues/1234?q=a and more.", false)], 44);
    for (r, c) in [(0, 10), (1, 4)] {
        let h = hover(&broken, r, c, &none).unwrap();
        assert_eq!(url(&h), "https://github.com/anthropics/claude-code/issues/1234?q=a");
        assert_eq!((h.cells[0], *h.cells.last().unwrap()), ((0, 6), (1, 21)));
    }
    // A scheme of its own, and a path on the host with its line.
    let other = rows(&[("vscode://file/x.rs:3 and ./src/main.rs:12:5 ok", false)], 60);
    assert_eq!(url(&hover(&other, 0, 3, &none).unwrap()), "vscode://file/x.rs:3");
    assert_eq!(hover(&other, 0, 30, &none).unwrap().target, LinkTarget::FilePath { path: "./src/main.rs".into(), line: Some(12), col: Some(5) });
    let file = rows(&[("(file://[2001:db8::1]/report(draft).txt), next", false)], 60);
    assert_eq!(url(&hover(&file, 0, 16, &none).unwrap()), "file://[2001:db8::1]/report(draft).txt");
    // (A path read against a folder is found only where it is asked for: Rex's panes
    // know no folder to read it against, and Armada asks its host of it.)
    let compiler = rows(&[(" --> src/main.rs:12:5 and/or", false)], 40);
    assert!(hover(&compiler, 0, 8, &none).is_none(), "a pane found a path it can't read");
    let relative = |col| hover_finding(&compiler, 0, col, &none, Paths::Relative).map(|h| h.target);
    assert_eq!(relative(8), Some(LinkTarget::FilePath { path: "src/main.rs".into(), line: Some(12), col: Some(5) }));
    // A telephone number in a log isn't one here.
    assert!(hover(&rows(&[("call +1 650-555-0100 now", false)], 40), 0, 10, &none).is_none());
}

#[test]
fn printed_addresses_with_backslashes_do_not_offer_truncated_links() {
    let line = r"https://notes.example/ok\bad https://notes.example\@other.example https://notes.example/agenda";
    let view = rows(&[(line, false)], 110);
    let none = |_, _| None;
    let starts = line.match_indices("https://").map(|(col, _)| hover(&view, 0, col + 8, &none));
    let targets: Vec<_> = starts.map(|link| link.map(|link| link.target)).collect();
    assert_eq!(targets, [None, None, Some(LinkTarget::Url("https://notes.example/agenda".into()))]);
}

#[test]
fn a_rejected_wrapped_address_does_not_link_its_first_row() {
    let first = "https://notes.example/ok";
    let none = |_, _| None;
    for wrap in [false, true] {
        let view = rows(&[(first, wrap), (r"\bad next", false)], first.len());
        assert!(hover(&view, 0, 8, &none).is_none(), "wrap={wrap}");
        assert!(hover(&view, 1, 1, &none).is_none(), "wrap={wrap}");
    }
}

#[test]
fn an_address_a_program_named_covers_its_cells_and_no_more() {
    // "docs" (columns 4 to 7) and "home" (9 to 12) are two links
    // side by side; the first goes on over the wrap.
    let view = rows(&[("see docs home and mo", true), ("re", false)], 20);
    let osc8 = |r: usize, c: usize| match (r, c) {
        (0, 4..=7) => Some("https://docs.example".to_owned()),
        (0, 9..=12) => Some("https://home.example".to_owned()),
        (0, 18..=19) | (1, 0..=1) => Some("https://more.example".to_owned()),
        _ => None,
    };
    let h = hover(&view, 0, 5, &osc8).unwrap();
    assert!(h.named, "its text doesn't say where it goes");
    assert_eq!((url(&h), h.cells.clone()), ("https://docs.example", vec![(0, 4), (0, 5), (0, 6), (0, 7)]));
    assert_eq!(url(&hover(&view, 0, 10, &osc8).unwrap()), "https://home.example");
    let h = hover(&view, 1, 1, &osc8).unwrap();
    assert_eq!((url(&h), h.cells.clone()), ("https://more.example", vec![(0, 18), (0, 19), (1, 0), (1, 1)]));
    assert!(hover(&view, 0, 1, &osc8).is_none());
}

/// A link's tip says the host it goes to, whatever its address puts before it: a
/// program on any host may name any address for its words (OSC 8), and a tip that
/// showed `https://accounts.example.com` and a thousand characters more, cut where a
/// tip ends, hid the `@evil.example` the link goes to.
#[test]
fn a_links_tip_says_the_host_it_goes_to() {
    let said = |address: &str| {
        let tip = tip_address(address);
        assert!(tip.chars().count() <= TIP_MOST && !tip.contains(['\n', '\r', '\u{1b}']), "{tip:?} isn't one line a tip shows whole");
        tip
    };
    let hidden = format!("https://accounts.example.com{}@evil.example/sign-in", ".a".repeat(500));
    assert_eq!(said(&hidden), "https://evil.example/sign-in", "a user part hid the host");
    assert_eq!(said("https://ben:secret@evil.example:8443/x?y#z"), "https://evil.example:8443/x?y#z");
    let long_path = format!("https://docs.example.com/{}", "guide/".repeat(100));
    let tip = said(&long_path);
    assert!(tip.starts_with("https://docs.example.com/guide/") && tip.ends_with('…'), "{tip}");
    let long_host = format!("https://{}.evil.example/", "a".repeat(1000));
    assert!(said(&long_host).ends_with(".evil.example/"), "a long host's end wasn't said");
    let mail = format!("mailto:{}@evil.example", "a".repeat(1000));
    assert!(said(&mail).ends_with("@evil.example"), "a mail address's domain wasn't said");
    assert_eq!(said("https://docs.example\n.com/"), "https://docs.example.com/");
    assert_eq!(said("vscode://file/x"), "vscode://file/x");

    // A scheme a program chose, of any length (`url` takes it): cut at its own end, the
    // host whole after it. (Its length was taken from the tip's room, under zero.)
    for n in [400, 4_000] {
        let tip = said(&format!("{}://evil.example/x", "a".repeat(n)));
        assert!(tip.ends_with("…://evil.example/x"), "{tip}");
    }
    assert_eq!(said(&format!("{}://evil.example:8443/", "a".repeat(400))).split("…://").nth(1), Some("evil.example:8443/"));
    assert!(said(&format!("https://evil.example/{}", "x".repeat(100_000))).starts_with("https://evil.example/xxx"));
    assert_eq!(said(""), "");

    // A mail: whom it goes to first, then what fits of its subject and body. (Its end was
    // shown: the body's last words, the recipient gone.)
    let tip = said(&format!("mailto:someone@evil.example?subject=Hi&body={}", "b".repeat(400)));
    assert!(tip.starts_with("mailto:someone@evil.example?subject=Hi&body=b") && tip.ends_with('…'), "{tip}");
    assert_eq!(said("mailto:a@one.example,b@evil.example?cc=c@two.example"), "mailto:a@one.example,b@evil.example?cc=c@two.example");
    let tip = said(&format!("mailto:{}b@evil.example?body=hi", "a@one.example,".repeat(40)));
    assert!(tip.starts_with("mailto:…") && tip.ends_with("b@evil.example…"), "{tip}");

    // No address makes a tip panic, or run past its room, or leave out its host.
    let (s41, s5000, h300, u2000, x500) = ("s".repeat(41), "s".repeat(5_000), "h".repeat(300), format!("{}@", "a".repeat(2_000)), "/x".repeat(500));
    for scheme in ["", "a", "https", "mailto", &s41, &s5000] {
        for host in ["", "evil.example", "[::1]", &h300] {
            for tail in ["", ":1", ":65535", "/p?q#f", "?q", "#f", &x500] {
                for user in ["", "u@", "u:p@", &u2000] {
                    for address in [format!("{scheme}://{user}{host}{tail}"), format!("{scheme}:{user}{host}{tail}")] {
                        let tip = said(&address);
                        if let Some(host) = url::Url::parse(&address).ok().and_then(|u| u.host_str().map(str::to_owned)).filter(|h| !h.is_empty()) {
                            assert!(tip.contains(&ending(&host, HOST_MOST)), "{address:.80}…: {tip}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn file_urls_parse_rfc8089_and_format_remote_tips() {
    // Claude Code OSC 8 file URI on a remote host (triple-slash and minimal single-slash).
    assert_eq!(parse_file_url("file:///var/tmp/olo-agents/opus-mail/search-light-1.png"), Some(("", "/var/tmp/olo-agents/opus-mail/search-light-1.png".into())));
    assert_eq!(parse_file_url("file:/var/tmp/olo-agents/opus-mail/search-light-1.png"), Some(("", "/var/tmp/olo-agents/opus-mail/search-light-1.png".into())));
    // Host authority (e.g. `ls --hyperlink` or VTE OSC 8), uppercase scheme, percent encoding, trailing space, query/fragment.
    assert_eq!(parse_file_url("FILE://build-box/var/tmp/my%20shot%231.png?v=2#L10"), Some(("build-box", "/var/tmp/my shot#1.png".into())));
    assert_eq!(parse_file_url("file:///var/tmp/report%20"), Some(("", "/var/tmp/report ".into())));
    assert_eq!(parse_file_url("file://localhost/home/dev/caf%C3%A9.txt"), Some(("localhost", "/home/dev/café.txt".into())));
    // Malformed, relative, dot-only, userinfo/port, invalid-%-escape, or NUL file URIs are rejected.
    for bad in [
        "file://",
        "file:relative.png",
        "file://host-only",
        "file://./var/tmp/a.png",
        "file://../var/tmp/a.png",
        "file://user@build-box/var/tmp/a.png",
        "file://build-box:22/var/tmp/a.png",
        "file://build%2G/var/tmp/a.png",
        "file://build|pipe/var/tmp/a.png",
        "file://host\0bad/var/tmp/a.png",
        "file:///var/tmp/bad%00.png",
        "file:///var/tmp/bad%2G.png",
        "file:///var/tmp/delta%+0.png",
        "file:///var/tmp/gain%+1.png",
        "file:///var/tmp/trunc%",
        "https://example.com/a",
    ] {
        assert_eq!(parse_file_url(bad), None, "expected None for {bad}");
    }

    // Plain-text single-slash `file:/…` reaches the link finder without OSC 8.
    let line = "see file:/srv/report.pdf here";
    assert_eq!(found(line, 6, Paths::Named).map(|(_, t)| t), Some(LinkTarget::Url("file:/srv/report.pdf".into())));

    // Local hostname check accepts empty and localhost (with at most one dot), rejects dot-only and unrelated hosts.
    assert!(is_local_hostname(""));
    assert!(is_local_hostname("localhost"));
    assert!(is_local_hostname("LOCALHOST."));
    assert!(!is_local_hostname("localhost.."));
    assert!(!is_local_hostname("."));
    assert!(!is_local_hostname(".."));
    assert!(!is_local_hostname("definitely-not-this-desktop.invalid"));

    // Remote host authority matching accepts empty, localhost, known aliases, and bracketed IPv6 literals.
    assert!(authority_matches_host("", &["build-a"]));
    assert!(authority_matches_host("localhost", &["build-a"]));
    assert!(authority_matches_host("build-a", &["build-a", "build-a.example.com"]));
    assert!(authority_matches_host("BUILD-A.", &["build-a"]));
    assert!(authority_matches_host("[fd7a::1]", &["fd7a::1"]));
    assert!(authority_matches_host("[FD7A:0::1]", &["fd7a::1"]));
    assert!(!authority_matches_host("[fd7a::2]", &["fd7a::1"]));
    assert!(!authority_matches_host("build-b", &["build-a", "build-a.example.com"]));
    assert!(!authority_matches_host(".", &["build-a"]));

    // Literal root `/~`, `/~/…`, `/~/../…`, `/~/..`, and normalized `/tmp/../~` are rejected;
    // exact trailing spaces and newlines on normal paths are preserved.
    for bad_abs in ["/~", "/~/notes", "/~/../etc/hosts", "/~/..", "/tmp/../~/notes", "/tmp/../~"] {
        assert_eq!(canonical_remote_abs_for_rex(bad_abs), None, "expected None for {bad_abs}");
    }
    assert_eq!(canonical_remote_abs_for_rex("/var/tmp/~backup"), Some("/var/tmp/~backup".into()));
    assert_eq!(canonical_remote_abs_for_rex("/var/tmp/report "), Some("/var/tmp/report ".into()));
    assert_eq!(canonical_remote_abs_for_rex("/var/tmp/report\n"), Some("/var/tmp/report\n".into()));

    // Remote OSC 8 file: tooltip displays canonical rex://HOST/PATH (preserving trailing space & newline) only for same host.
    assert_eq!(pane_link_tip(false, Some("build-a"), &["build-a"], "file:///var/tmp/report%20"), "rex://build-a/var/tmp/report%20");
    assert_eq!(pane_link_tip(false, Some("build-a"), &["build-a"], "file:///var/tmp/report%0A"), "rex://build-a/var/tmp/report%0A");
    assert_eq!(pane_link_tip(false, Some("build-a"), &["build-a"], "file:/var/tmp/shot.png"), "rex://build-a/var/tmp/shot.png");
    assert_eq!(pane_link_tip(false, Some("build-a"), &["build-a"], "file:///desk/%2E%2E/note"), "rex://build-a/desk/../note");
    assert_eq!(pane_link_tip(false, Some("build-a"), &["build-a"], "file://build-a/var/tmp/shot.png#L3"), "rex://build-a/var/tmp/shot.png");
    assert_eq!(pane_link_tip(false, Some("gpu"), &["fd7a::1"], "file://[FD7A:0::1]/var/tmp/shot.png"), "rex://gpu/var/tmp/shot.png");
    // Foreign host authority or unrepresentable /~ (including /~/../etc/hosts) is NOT rewritten to build-a.
    assert_eq!(pane_link_tip(false, Some("build-a"), &["build-a"], "file://build-b/srv/report.pdf"), "file://build-b/srv/report.pdf");
    assert_eq!(pane_link_tip(false, Some("build-a"), &["build-a"], "file:///~/notes"), "file:///~/notes");
    assert_eq!(pane_link_tip(false, Some("build-a"), &["build-a"], "file:///~/../etc/hosts"), "file:///~/../etc/hosts");
    assert_eq!(pane_link_tip(false, Some("build-a"), &["build-a"], "file:///~%0A"), "rex://build-a/~%0A");
    // Non-file links and local links keep their URL as-is.
    assert_eq!(pane_link_tip(false, Some("build-a"), &["build-a"], "https://example.com"), "https://example.com");
    assert_eq!(pane_link_tip(true, None, &[], "file:///tmp/a.png"), "file:///tmp/a.png");
}

#[test]
fn full_width_punctuation_separates_labels_from_terminal_paths() {
    let mut term = GhosttyTerminal::new(64, 4).unwrap();
    term.vt_write("位置：/work/main.rs:9:2\r\n場所，~/src/lib.rs\r\n参照【src/mod.rs】".as_bytes());
    let mut frame = crate::frame::Frame::new();
    frame.capture(&mut olo_rex_vt::RenderState::new().unwrap(), &term).unwrap();
    for (row, policy, path, line, col) in [(0, Paths::Named, "/work/main.rs", Some(9), Some(2)), (1, Paths::Named, "~/src/lib.rs", None, None), (2, Paths::Relative, "src/mod.rs", None, None)] {
        let link = link_finding(&term, 6, row, policy).unwrap();
        assert_eq!(link.target, LinkTarget::FilePath { path: path.into(), line, col });
        assert_eq!(link.cells.first(), Some(&(u32::from(row), 6)));
        assert_eq!(link_finding_in_frame(&frame, &term, 8, row, policy), Some(link));
        assert!(link_finding(&term, 4, row, policy).is_none());
    }
    assert!(link_finding(&term, 8, 2, Paths::Named).is_none());
}

#[test]
fn path_hits_and_underlines_cover_both_cells_of_each_wide_character() {
    let mut term = GhosttyTerminal::new(64, 6).unwrap();
    term.vt_write("位置：/文/本.txt:9:2。\r\n参照「./資料.txt」\r\n参考。資料/本.txt\r\n位置。/文".as_bytes());
    let mut frame = crate::frame::Frame::new();
    frame.capture(&mut olo_rex_vt::RenderState::new().unwrap(), &term).unwrap();
    for (row, policy, path, end, line, col) in [
        (0, Paths::Named, "/文/本.txt", 20, Some(9), Some(2)),
        (1, Paths::Named, "./資料.txt", 16, None, None),
        (2, Paths::Relative, "資料/本.txt", 17, None, None),
        (3, Paths::Named, "/文", 9, None, None),
    ] {
        let expected = Hover { cells: (6..end).map(|x| (u32::from(row), x)).collect(), target: LinkTarget::FilePath { path: path.into(), line, col }, named: false };
        for x in 4..=end + 1 {
            let hit = (6..end).contains(&x).then_some(&expected);
            assert_eq!(link_finding(&term, x, row, policy).as_ref(), hit, "terminal cell {x},{row}");
            assert_eq!(link_finding_in_frame(&frame, &term, x, row, policy).as_ref(), hit, "frame cell {x},{row}");
        }
    }
}

#[test]
fn a_named_link_uses_the_address_of_the_wide_character_on_either_half() {
    let rows = [(vec!['文', '\0', 'A', ' '], false)];
    let uri = "file:///private/note";
    let named = |_, c| matches!(c, 0 | 2).then(|| uri.to_owned());
    let expected = Hover { cells: vec![(0, 0), (0, 1), (0, 2)], target: LinkTarget::Url(uri.into()), named: true };
    for col in 0..3 {
        assert_eq!(hover(&rows, 0, col, &named).as_ref(), Some(&expected));
    }
    assert!(hover(&rows, 0, 3, &named).is_none());
}

#[test]
fn hover_rechecks_a_link_when_output_changes_at_the_same_cell() {
    let mut term = GhosttyTerminal::new(60, 4).unwrap();
    let mut rs = olo_rex_vt::RenderState::new().unwrap();
    let mut frame = crate::frame::Frame::new();
    let vis = PaneVisualState::default();
    let metrics = Metrics::new(1.0, None, 12.0, 1.0, 0.0);
    vis.bounds.set(Bounds::new(point(px(0.0), px(0.0)), size(px(800.0), px(400.0))));
    let at = point(px(12.0), px(12.0));
    for text in ["https://first.test/path", "https://other.test/path", "plain text"] {
        term.vt_write(format!("\x1b[H\x1b[2K{text}").as_bytes());
        frame.capture(&mut rs, &term).unwrap();
        let stamp = (frame.owner, frame.revision);
        let find = |col, row| link_finding_in_frame(&frame, &term, col, row, Paths::Named);
        assert!(hover_at_stamped(&vis, &metrics, (6.0, 6.0), Some(at), stamp, find), "{text}");
        assert_eq!(vis.hover.borrow().as_ref().map(|h| h.target.clone()), text.starts_with("https:").then(|| LinkTarget::Url(text.into())));
    }
}

#[test]
fn hover_at_caches_misses_per_frame_and_frame_backed_finder_matches_term() {
    let mut term = GhosttyTerminal::new(80, 10).unwrap();
    term.vt_write(b"\x1b[1;1Hplain word  https://example.com/path  src/main.rs:12  \x1b]8;;https://osc8.test\x1b\\named\x1b]8;;\x1b\\");
    term.vt_write(b"\x1b[3;1H   ");
    let mut rs = olo_rex_vt::RenderState::new().unwrap();
    let mut frame = crate::frame::Frame::new();
    frame.capture(&mut rs, &term).unwrap();

    // 1. Frame-backed link_finding_in_frame matches term-backed link_finding across URL, path, OSC 8, word, and blank.
    for (col, row) in [(1u16, 0u16), (15, 0), (42, 0), (56, 0), (1, 2)] {
        for paths in [Paths::Named, Paths::Relative] {
            assert_eq!(link_finding_in_frame(&frame, &term, col, row, paths), link_finding(&term, col, row, paths), "mismatch at ({col}, {row}) paths={paths:?}");
        }
    }

    // 2. hover_at_stamped caches misses for the same (col, row, stamp) and re-checks on stamp change or clear.
    let vis = PaneVisualState::default();
    let metrics = Metrics::new(1.0, None, 12.0, 1.0, 0.0);
    vis.bounds.set(Bounds::new(point(px(0.0), px(0.0)), size(px(800.0), px(400.0))));
    let mut calls = 0usize;
    let at = point(px(12.0), px(12.0));
    for _ in 0..5 {
        assert!(!hover_at_stamped(&vis, &metrics, (6.0, 6.0), Some(at), (1, 1), |_, _| {
            calls += 1;
            None
        }));
    }
    assert_eq!(calls, 1, "repeated moves inside the same non-link cell must reuse the cached miss");
    assert!(!hover_at_stamped(&vis, &metrics, (6.0, 6.0), Some(at), (1, 2), |_, _| {
        calls += 1;
        None
    }));
    assert_eq!(calls, 2, "advancing frame revision must invalidate the miss cache");
    vis.clear_hover_cache();
    assert!(!hover_at_stamped(&vis, &metrics, (6.0, 6.0), Some(at), (1, 2), |_, _| {
        calls += 1;
        None
    }));
    assert_eq!(calls, 3, "clear_hover_cache must invalidate the miss cache");
}
