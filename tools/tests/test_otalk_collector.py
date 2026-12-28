"""Exercise private DiskUsage restore fixtures and controls without opening a desktop."""

import json
from pathlib import Path
import runpy
import tempfile
import unittest


demo = runpy.run_path(str(Path(__file__).resolve().parents[1] / "dev/otalk-collector"))


class CollectorTests(unittest.TestCase):
    def test_short_and_full_ready_labels_keep_the_count_and_total(self):
        area = dict(width=346, height=220)
        for language, count, noun, size in (("en", 23, "23 items", "92.0 KB"),
                                             ("de", 2, "2 Objekte", "236 KB"),
                                             ("nl", 1, "1 onderdeel", "12,0 KB")):
            text = demo["captions"](language)
            full = text("Collector: {} — {}").format(noun, size)
            button = dict(role="Button", name=full, enabled=True, clickable=True, x=18, y=182, width=126, height=24)

            def check(**values):
                return demo["ready_button"]([{**button, **values}], area, text, count, size)

            for caption in (full, f"{noun} · {size}", f"{count} · {size}"):
                self.assertTrue(check(value=caption))
            for bad in (dict(enabled=False), dict(role="Label"), dict(clickable=False), dict(offscreen=True),
                        dict(name=full + "0"), dict(name=size), dict(name=full.replace(str(count), "99", 1))):
                self.assertFalse(check(value=full, **bad))
            for caption in (size, noun, "…", f"{count} · …", full[:-1]):
                self.assertFalse(check(value=caption))

    def test_all_groups_reach_both_commands_for_each_numbered_item(self):
        text = demo["captions"]("de")
        labels = [f"{i}. Track {i:02}.txt · 4,0 KB" for i in range(1, 24)]
        actions = []
        for i, label in enumerate(labels, 1):
            path = ["Sammler", "1…20" if i <= 20 else "21…23", label]
            for verb, action in (("view", "Zeigen"), ("drop", "Aus dem Sammler entfernen")):
                actions.append(dict(path=path, label=action, command=f"collector-{verb}:{i}", enabled=True))

        def errors(entries):
            return list(demo["entry_errors"](entries, labels, 0, text))

        self.assertEqual(demo["groups"](labels[:20]), [])
        self.assertEqual(demo["groups"](labels), ["1…20", "21…23"])
        self.assertFalse(errors(actions))
        self.assertTrue(errors(actions[:40]))
        for bad in (dict(enabled=False), dict(label="Zeigen"), dict(command="collector-remove:23"),
                    dict(command=actions[1]["command"]), dict(path=["Sammler", "1…20", labels[-1]])):
            self.assertTrue(errors([*actions[:-1], dict(actions[-1], **bad)]))

    def test_mixed_menu_and_visible_chip_actions_stay_distinct(self):
        text = demo["captions"]("en")
        area = dict(width=360, height=560)
        labels = ["1. Music · changed", "2. Photos · 12.0 KB"]
        entries = [dict(command=f"collector-{verb}:1", label=action, enabled=True, path=["Collector", label])
                   for label, pair in zip(labels, (("show", "remove"), ("view", "drop")))
                   for verb, action in zip(pair, ("Show", "Remove from Collector"))]
        check = demo["entry_errors"]
        self.assertFalse(list(check(entries, labels, 1, text)))
        self.assertTrue(list(check(entries[:2], labels, 1, text)))
        self.assertTrue(list(check(entries, labels[::-1], 1, text)))
        show = dict(role="Button", name="Show Music", x=24, y=495, width=80, height=20, enabled=True, clickable=True)
        close = dict(show, name="Remove Music from the Collector", x=104, width=12)
        photo = dict(close, name="Remove Photos from the Collector", x=213)
        more = dict(show, name="+1", value="+1", x=130, width=28)

        def errors(*nodes):
            return list(demo["chip_errors"](nodes, area, text, ["Music"], ["Photos"]))

        self.assertFalse(errors(show, close, photo))
        self.assertFalse(errors(show, close, more))
        self.assertTrue(errors(show, close, photo, dict(show, name="Show Photos", x=133)))
        self.assertTrue(errors(close, photo))
        for bad in (dict(name="+2"), dict(value="+2"), dict(enabled=False), dict(role="Label")):
            self.assertTrue(errors(show, close, dict(more, **bad)))

    def test_only_ready_menus_can_receive_a_click(self):
        window = dict(content=dict(x=0, y=0, width=360, height=560), focused=True)
        menu = dict(role="Button", x=18, y=480, width=137, height=24, enabled=True, clickable=True,
                    name="Collector: 2 items — 236 KB", value="2 items · 236 KB")
        more = dict(menu, x=123, y=515, width=32, name="+1", value="+1")
        close = dict(menu, x=82, y=515, width=12, name="Remove Music from the Collector")
        trash = dict(menu, x=190, name="Move to Trash")
        delete = dict(trash, y=515, name="Delete…")

        def point(key, button=more):
            return demo["allowed_point"](window, [menu, close, button, trash, delete], demo["captions"]("en"),
                                         key, 0, "ready", names=["Music", "Photos"], total="236 KB")

        self.assertEqual(point("menu"), (86, 492))
        self.assertEqual(point("more"), (139, 527))
        with self.assertRaises(RuntimeError):
            point("show")
        for change in (dict(enabled=False), dict(x=211), dict(value="+2"), dict(role="Label")):
            with self.assertRaises(RuntimeError):
                point("more", dict(more, **change))

    def test_only_generated_entries_supply_ready_identities(self):
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory).resolve()
            island = scratch / "home" / "Island"
            for folder in ("Music", "Photos"):
                (island / folder).mkdir(parents=True)
            for case in demo["CASES"]:
                disk = demo["fixture"](scratch, case)
                window, = json.loads(demo["window_state"]("olo.otalk." + "a" * 24, "revision", disk))
                saved = json.loads(window)
                self.assertEqual(saved["state"], dict(stage="ready", pending="", collector=True))
                self.assertEqual(saved["native"], {"disk": disk})
                self.assertTrue(all(Path(name).is_relative_to(island) for name in disk["collected"]))
                if case in ("legacy", "many"):
                    self.assertEqual(set(disk), {"root", "folder", "collected"})
                if case in ("changed", "mixed"):
                    self.assertEqual(disk["identities"][0], dict(device=0, inode=0, directory=True))
                if case in ("mixed", "ready", "grouped"):
                    first = 1 if case == "mixed" else 0
                    ready = disk["collected"][first:]
                    self.assertEqual(len(ready), {"mixed": 1, "ready": 2, "grouped": 23}[case])
                    for name, item in zip(ready, disk["identities"][first:], strict=True):
                        path = Path(name)
                        entry = path.lstat()
                        self.assertTrue(item == dict(device=entry.st_dev, inode=entry.st_ino, directory=path.is_dir()))
                if case == "many":
                    self.assertEqual(len(disk["collected"]), 12)
                    self.assertGreater(len(Path(disk["collected"][0]).name), 40)

    def test_launcher_must_stay_in_the_private_home(self):
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory).resolve()
            session = demo["Collector"](scratch, scratch)
            profile = scratch / "diskusage"
            check = demo["isolated"]
            check(scratch, profile, session.env)
            for name in ("HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR", "TSESSION_DIR"):
                with self.assertRaises(RuntimeError):
                    check(scratch, profile, {**session.env, name: str(scratch.parent)})
            with self.assertRaises(RuntimeError):
                check(scratch, scratch / "unrelated", session.env)

    def test_a_file_row_must_show_both_cells_at_full_height(self):
        rows = demo["driver"]["disk_file_rows"]
        area = dict(width=346, height=220)
        field = dict(role="ColumnHeader", name="Name", x=18, y=104, width=180, height=17)
        size = dict(field, name="Größe", x=198, width=76)
        row = dict(role="Row", name="Music  12,0 KB", enabled=True, x=18, y=122, width=310, height=20)
        text = demo["captions"]("de")

        def valid(*items):
            return list(rows([field, size, *items], area, text))

        self.assertEqual(valid(row), [row])
        self.assertEqual(valid(dict(row, height=8), row), [row])
        for height in (19.996704, 19.995728):
            last = dict(row, height=height)
            self.assertEqual(valid(last), [last])
        for bad in [dict(offscreen=True), dict(covered=True), dict(height=19.9), dict(height=19.5), dict(height=19), dict(y=116), dict(width=206),
                    dict(name="Music  1"), dict(name="Music"), dict(name="Music\n  12,0 KB"), dict(name="  12,0 KB")]:
            self.assertFalse(valid(dict(row, **bad)), bad)
        self.assertFalse(list(rows([field, row], area, text)))
        self.assertFalse(list(rows([field, dict(size, y=122), row], area, text)))
        self.assertTrue(list(rows([field, dict(size, name="Size"), dict(row, name="Photos  4.0 KB  1")], area)))

    def test_only_a_visible_review_control_can_receive_a_click(self):
        window = dict(content=dict(x=20, y=20, width=840, height=560), focused=True)

        def node(name, x, enabled=True):
            return dict(role="Button", name=name, enabled=enabled, clickable=enabled, x=x, y=420, width=94, height=24)

        menu = node("Collector: 2 items, 2 unverified", 10)
        show = node("Show Music", 110)
        close = node("Remove Missing from the Collector", 220)
        trash, delete = node("Move to Trash", 320, False), node("Delete…", 420, False)
        base = [menu, show, close, trash, delete]

        def target(action, tree=base, owner=window):
            return demo["allowed_point"](owner, tree, str, action, 2, "legacy")

        self.assertEqual(target("menu"), (77, 452))
        self.assertEqual(target("show"), (177, 452))
        self.assertEqual(target("missing"), (287, 452))
        with self.assertRaises(RuntimeError):
            target("show", owner=dict(window, focused=False))
        for tree in [base + [dict(show)], [menu, show, close, dict(trash, x=111), delete],
                     [menu, show, close, dict(trash, enabled=True), delete],
                     [dict(menu, name="Collector: 12 items, 12 unverified"), show, close, trash, delete],
                     [menu, dict(show, covered=True), close, trash, delete]]:
            with self.assertRaises(RuntimeError):
                target("show", tree)

    def test_item_uses_the_new_selection_after_dismissing_the_music_menu(self):
        check = demo["added_photos"]
        area = dict(width=840, height=560)
        music = dict(role="Row", x=12, y=98, width=310, height=20, name="Music  224 KB")
        photos = dict(music, y=118, name="Photos  12.0 KB", selected=True)
        review = dict(role="Button", x=12, y=480, width=94, height=20, name="Show Music")
        added = dict(review, x=140, name="Remove Photos from the Collector")
        self.assertTrue(check([music, photos, review, added], area))
        for rows in ([music, photos, dict(added, name="Remove Music from the Collector")],
                     [music, photos, added], [music, photos, review, dict(added, offscreen=True)],
                     [dict(music, selected=True), photos, review, added]):
            self.assertFalse(check(rows, area))

    def test_review_choices_and_shortcut_must_match_the_active_menu(self):
        match = demo["popup_match"]

        def popup(labels):
            return dict(nodes=[dict(role="MenuItem", name=name, enabled=True) for name in labels])

        labels = ["Show", "Remove from Collector"]
        self.assertIsNotNone(match([popup(labels)], labels))
        for trees in [[popup([*labels, "Close"])], [popup(labels[::-1])], [popup(labels)] * 2, []]:
            self.assertIsNone(match(trees, labels))
        blocked = [dict(command=cmd, enabled=False) for cmd in ("trash", "delete", "collector-trash", "collector-delete")]
        add = dict(command="collect", enabled=True, keys="⌘D")
        safe = demo["safe_to_add"]
        self.assertTrue(safe([add, *blocked]))
        self.assertFalse(safe([add, dict(add), *blocked]))
        self.assertFalse(safe([dict(add, enabled=False), *blocked]))
        self.assertFalse(safe([add, *blocked[:-1]]))
        self.assertFalse(safe([add, *blocked[:-1], dict(blocked[-1], enabled=True)]))

    def test_a_translated_compact_button_retains_its_complete_action(self):
        for lang, heading, short, full, delete in [
                ("en", "12 unverified", "Trash", "Move to Trash", "Delete…"),
                ("de", "12 ungeprüft", "Papierkorb", "In den Papierkorb legen", "Löschen …"),
                ("nl", "12 te checken", "Prullenbak", "Verplaatsen naar prullenbak", "Verwijderen…")]:
            text = demo["captions"](lang)
            area = dict(width=346, height=220)
            button = dict(role="Button", name=heading, enabled=True, clickable=True, x=14, y=185, width=90, height=24)
            trash = dict(button, name=short, x=128, value=full, enabled=False, clickable=False)
            tree = [button, trash, dict(trash, name=delete, x=240)]
            self.assertIs(demo["heading"](tree, area, text, 12, "many"), button)
            self.assertFalse(list(demo["action_errors"](tree, area, text, True)))
            self.assertTrue(list(demo["action_errors"](tree, area, text, False)))
            trash["value"] = short
            self.assertTrue(list(demo["action_errors"](tree, area, text, True)))


if __name__ == "__main__":
    unittest.main()
