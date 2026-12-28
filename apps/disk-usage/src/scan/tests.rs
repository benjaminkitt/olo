use super::*;

fn wait(scan: &Scan) {
    while scan.running() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn sorting_keeps_child_ranges_and_neighbouring_folders_intact() {
    let mut tree = Tree::sample(
        Path::new("/sample"),
        [("A".into(), 20, true, ROOT), ("B".into(), 40, true, ROOT), ("C".into(), 5, false, 1), ("D".into(), 15, false, 1), ("E".into(), 20, false, 2), ("F".into(), 20, false, 2)],
    );
    let ranges = |tree: &Tree| tree.nodes.iter().map(Node::range).collect::<Vec<_>>();
    let links = ranges(&tree);
    let sorted = [vec![2, 1], vec![4, 3], vec![5, 6]];
    let order = |tree: &Tree| [tree.children(ROOT, 0), tree.children(1, 0), tree.children(2, 0)];
    assert_eq!(order(&tree), sorted);
    tree.sort_all();
    assert_eq!(order(&tree), sorted);
    assert_eq!(ranges(&tree), links);
    assert_eq!(tree.order.len(), tree.nodes.len() - 1);
    tree.nodes[3].size = 18;
    tree.sort_children(1);
    assert_eq!(order(&tree), [vec![2, 1], vec![3, 4], vec![5, 6]]);
    assert_eq!(ranges(&tree), links);
}

#[test]
fn sizes_add_up_and_hard_links_count_once() {
    let scratch = crate::test_dir::new("disk-usage-");
    let dir = scratch.path().to_owned();
    std::fs::create_dir_all(dir.join("a/b")).unwrap();
    std::fs::write(dir.join("a/b/big"), vec![1u8; 256 * 1024]).unwrap();
    std::fs::write(dir.join("a/small"), b"hi").unwrap();
    std::fs::hard_link(dir.join("a/b/big"), dir.join("twin")).unwrap();
    std::os::unix::fs::symlink("/usr", dir.join("link")).unwrap();
    let scan = start(dir.clone(), || {});
    wait(&scan);
    let t = scan.tree.read().unwrap();
    assert!(t.sorted);
    let a = t.find(&dir.join("a")).unwrap();
    let big = t.find(&dir.join("a/b/big")).unwrap();
    let twin = t.find(&dir.join("twin")).unwrap();
    let (b, w) = (t.nodes[big as usize].size, t.nodes[twin as usize].size);
    assert!(b.max(w) >= 256 * 1024 && b.min(w) == 0, "one of the links counts: {b} {w}");
    assert_eq!(t.nodes[ROOT as usize].files, 4);
    let sum: u64 = t.direct(ROOT).iter().map(|&c| t.nodes[c as usize].size).sum();
    assert!(t.nodes[ROOT as usize].size >= sum && t.nodes[ROOT as usize].size - sum <= 64 * 1024, "the root's own blocks only");
    assert_eq!(t.children(ROOT, 0)[0], if t.nodes[big as usize].size > 0 { a } else { twin });
    assert_eq!(t.path(big), dir.join("a/b/big"));
    assert!(t.is_inside(big, a) && !t.is_inside(a, big));
    drop(t);
    let mut t = scan.tree.write().unwrap();
    let before = t.nodes[ROOT as usize].size;
    let a_size = t.nodes[a as usize].size;
    t.remove(&[a]);
    assert_eq!(t.nodes[ROOT as usize].size, before - a_size);
    assert_eq!(t.find(&dir.join("a")), None);
    assert!(t.direct(ROOT).windows(2).all(|w| t.nodes[w[0] as usize].size >= t.nodes[w[1] as usize].size));
    // Put back (Undo of Move to Trash): as it was.
    t.put_back(&[a]);
    assert_eq!(t.nodes[ROOT as usize].size, before);
    assert_eq!(t.nodes[ROOT as usize].files, 4);
    assert_eq!(t.find(&dir.join("a")), Some(a));
    assert_eq!(t.children(ROOT, 0)[0], if t.nodes[big as usize].size > 0 { a } else { twin });
}

#[test]
fn a_surviving_hard_link_keeps_the_blocks_through_folder_removal_and_undo() {
    let scratch = crate::test_dir::new("disk-usage-links-");
    let root = scratch.path();
    let paths = ["first", "second", "third"].map(|folder| root.join(folder).join("copy"));
    for p in &paths {
        std::fs::create_dir(p.parent().unwrap()).unwrap();
    }
    std::fs::write(&paths[0], vec![7; 128 * 1024]).unwrap();
    for p in &paths[1..] {
        std::fs::hard_link(&paths[0], p).unwrap();
    }
    let scan = start(root.to_owned(), || {});
    wait(&scan);
    let mut tree = scan.tree.write().unwrap();
    let mut ids = paths.map(|path| tree.find(&path).unwrap());
    ids.sort_unstable();
    let [first, second, third] = ids;
    let folder = tree.nodes[second as usize].parent;
    let original = tree.nodes.iter().map(|n| (n.size, n.files)).collect::<Vec<_>>();
    let allocation = original[first as usize].0;
    assert!(allocation > 0);
    let total = original[0].0;
    let without_folder = total - original[folder as usize].0;
    let check = |tree: &Tree, owner: NodeId, bytes: u64, files: u64| {
        assert_eq!((tree.nodes[0].size, tree.nodes[0].files), (bytes, files));
        assert_eq!(tree.nodes[owner as usize].size, allocation);
        let rows = tree.children(ROOT, 0);
        assert!(rows.windows(2).all(|w| tree.nodes[w[0] as usize].size >= tree.nodes[w[1] as usize].size));
    };
    for _ in 0..2 {
        tree.remove(&[first]);
        check(&tree, second, total, 2);
        tree.remove(&[folder]);
        check(&tree, third, without_folder, 1);
        tree.remove(&[third]);
        assert_eq!(tree.nodes[0].size, without_folder - allocation);
        tree.put_back(&[folder]);
        check(&tree, second, total, 1);
        tree.put_back(&[third]);
        check(&tree, second, total, 2);
        tree.put_back(&[first]);
        check(&tree, first, total, 3);
        assert_eq!(tree.nodes.iter().map(|n| (n.size, n.files)).collect::<Vec<_>>(), original);
    }
}

fn folder_with_shared_blocks() -> crate::UsagePane {
    let mut tree = Tree::sample(Path::new("/sample"), [("source".into(), 128, false, ROOT), ("B".into(), 4, true, ROOT), ("copy".into(), 0, false, 2), ("small".into(), 4, false, 2)]);
    tree.nodes[3].inode = 1;
    tree.nodes[2].files = 2;
    tree.nodes[0].files = 3;
    tree.link_path(1);
    tree.link_path(3);
    tree.links.insert(tree.nodes[1].identity(), vec![1, 3]);
    tree.sort_all();
    let mut view = crate::UsagePane::empty();
    view.scan = Some(Scan { tree: Arc::new(RwLock::new(tree)), progress: Arc::new(Progress::default()) });
    view.removed(&[1], false);
    view.folder = 2;
    assert_eq!(view.rows(), [3, 4]);
    view.select_item(Some(4));
    view.list.select_row(1);
    view
}

#[test]
fn undo_cancels_a_held_double_click_only_when_the_rows_move() {
    use olo_kit::{MouseButton, WindowOptions, lint};
    let _lint = lint::Lint::new();
    for hosted in [false, true] {
        let window = olo_kit::open_window(WindowOptions::new("DiskUsage", 780., 560.), move |_| {
            let mut view = folder_with_shared_blocks();
            view.host = hosted.then(Default::default);
            view
        });
        lint::settle(&window);
        let at = lint::drawn(&window, |cx| cx.update_main_view(|view: &mut crate::UsagePane, _| view.list.row_bounds(1).center()).unwrap());
        // A double click must start on the same row. Hold its second press through Undo.
        for (down, clicks) in [(true, 1), (false, 1), (true, 2)] {
            lint::drawn(&window, move |cx| cx.headless_clicks(at, MouseButton::Left, down, Default::default(), clicks)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        }
        let result = lint::drawn(&window, |cx| {
            cx.update_main_view(|view: &mut crate::UsagePane, _| {
                let pressed = view.list.pending_open_row();
                view.scan.as_ref().unwrap().tree.write().unwrap().generation += 1;
                view.rows();
                let unchanged = view.list.pending_open_row();
                view.restored(crate::Purpose::Undo, vec![(1, "/sample/source".into())]);
                view.rows();
                (pressed, unchanged, view.list.pending_open_row())
            })
            .unwrap()
        });
        window.close();
        assert_eq!(result, (Some(1), Some(1), None), "hosted={hosted}");
    }
}

#[test]
fn undo_keeps_the_keyboard_on_the_highlighted_file_after_a_link_changes_size() {
    let mut view = folder_with_shared_blocks();
    view.restored(crate::Purpose::Undo, vec![(1, "/sample/source".into())]);
    let rows = view.rows();
    assert_eq!(rows, [4, 3]);
    view.sync_row(&rows);
    assert_eq!(view.list.state().single(), Some(0));
    assert_eq!(view.list.state().cursor(), Some(0));
    view.removed(&[4], true);
    assert_eq!(view.list.state().cursor(), None);
    assert_eq!(view.list.state().anchor, None);
}

#[test]
fn a_batch_updates_one_allocation_and_keeps_hidden_children_out_of_undo() {
    let mut tree = Tree::sample(
        Path::new("/sample"),
        [
            ("A".into(), 128, true, ROOT),
            ("B".into(), 0, true, ROOT),
            ("C".into(), 0, true, ROOT),
            ("one".into(), 128, false, 1),
            ("two".into(), 0, false, 1),
            ("three".into(), 0, false, 2),
            ("four".into(), 0, false, 3),
        ],
    );
    tree.nodes[0].files = 4;
    tree.nodes[1].files = 2;
    for name in 4..=7 {
        tree.nodes[name as usize].inode = 4;
        tree.link_path(name);
    }
    tree.links.insert(tree.nodes[4].identity(), vec![4, 5, 6, 7]);
    tree.sort_all();
    let before = tree.generation;
    let check = |tree: &Tree, owner: NodeId, folder: NodeId, files: u64| {
        assert_eq!((tree.nodes[0].size, tree.nodes[0].files), (128, files));
        assert_eq!(tree.nodes[owner as usize].size, 128);
        assert_eq!(tree.children(ROOT, 0)[0], folder);
    };

    tree.remove(&[1, 4, 6, 1]);
    check(&tree, 7, 3, 1);
    assert_eq!(tree.generation, before + 1);
    tree.remove(&[ROOT, 1, 6]);
    assert_eq!(tree.generation, before + 1);
    tree.put_back(&[6, 1]);
    check(&tree, 5, 1, 3);
    assert!(!tree.present(4));
    tree.remove(&[6, 1]);
    check(&tree, 7, 3, 1);
    tree.put_back(&[4, 1, 6]);
    check(&tree, 4, 1, 4);
    assert_eq!(tree.generation, before + 4);
}
