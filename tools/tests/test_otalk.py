"""Exercise the pilot scripts without starting a desktop, building Rust or using a real profile."""

import hashlib
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import Mock, patch

DEV = Path(__file__).resolve().parents[1] / "dev"


def script(name, **env):
    with patch.dict(os.environ, env):
        return runpy.run_path(str(DEV / name))


class PilotTest(unittest.TestCase):
    def test_layout_capture_keeps_the_window_pixels_at_fractional_scale(self):
        from PIL import Image
        from struct import pack

        driver = script("otalk-layouts")
        with tempfile.TemporaryDirectory() as folder:
            session = Mock(scratch=Path(folder), out=Path(folder))
            width, height = 10, 9
            pixels = bytes(range(4 * width)) * 4 + bytes(4 * width * 5)
            data = pack("<II", width, height) + pixels

            def save(op, *, path, format, as_shown):
                self.assertEqual((op, format, as_shown), ("screenshot", "rgba", mode == "night"))
                Path(path).write_bytes(data)

            session.ipc.side_effect = save
            window = {"frame": dict(x=1, y=2, width=4, height=3)}
            for mode in ("light", "dark", "night"):
                driver["Layouts"].frame_picture(session, mode, window, mode, 1.5)
                with Image.open(Path(folder) / f"{mode}.png") as image:
                    self.assertEqual(image.size, (6, 4))
                    self.assertEqual(image.tobytes(), pixels[128:152] + bytes(72))
                self.assertFalse((Path(folder) / "frame.rgba").exists())
            for data in (b"short", pack("<II", width, height) + pixels[:-1], pack("<II", 0, height)):
                with self.assertRaises(ValueError):
                    driver["Layouts"].frame_picture(session, "invalid", window, mode, 1.5)
                self.assertFalse((Path(folder) / "frame.rgba").exists())
                self.assertFalse((Path(folder) / "invalid.png").exists())

    def test_upkeep_reads_the_visible_property_value_beside_its_caption(self):
        driver = script("otalk-layouts")
        area = dict(width=840, height=560)
        for language in ("en", "de"):
            words = driver["captions"]("upkeep", language)

            def text(label):
                return words.get(label, label)

            def node(role, label, y=20, **props):
                x = 132 if role == "Label" and "value" in props else 12
                return dict(role=role, name=text(label), x=x, y=y, width=100, height=22, enabled=True, clickable=True, **props)

            def errors(state, *nodes):
                return list(driver["check_controls"](state, nodes, area, text))

            opening = [node("Button", name) for name in ("New Job", "History", "Mark Done")]
            opening += [node("ListItem", "Furnace filter", selected=True, value="2026-12-24"),
                        node("ListItem", "Smoke alarms", y=56, value="2026-12-27"),
                        node("ListItem", "Dryer vent", y=92, value="2027-02-15"),
                        node("TextInput", "Done on", value="2026-12-27"), node("Label", "Due")]
            due = node("Label", "Due", value="2026-12-24")
            self.assertFalse(errors("upkeep", *opening, due))
            self.assertTrue(errors("upkeep", *opening))
            self.assertTrue(errors("upkeep", *opening, dict(due, value="2026-12-27")))
            self.assertTrue(errors("upkeep", *opening, dict(due, offscreen=True)))

            saved = [node("Button", name) for name in ("Edit", "History", "Undo")]
            saved += [dict(node("Button", "Mark Done"), enabled=False, clickable=False),
                      node("ListItem", "Garden lights", selected=True), node("Label", "Job", value="Garden lights"),
                      node("Label", "Due"), dict(due, value="2024-02-29"), node("Label", "Last done")]
            last = node("Label", "Last done", value="2024-01-31")
            self.assertFalse(errors("upkeep-recorded", *saved, last))
            self.assertTrue(errors("upkeep-recorded", *saved, dict(last, value="2024-02-01")))

    def test_upkeep_keeps_the_job_and_first_due_date_through_validation(self):
        driver = script("otalk-layouts")
        area = dict(width=840, height=560)
        for lang in ("en", "de"):
            words = driver["captions"]("upkeep", lang)

            def text(key):
                return words.get(key, key)

            base = dict(role="Button", enabled=True, clickable=True, x=12, y=20, width=72, height=24)
            field = dict(base, role="TextInput", name=text("Job"), value="Guest towels")
            date = dict(field, name=text("First due"), value="2024-02-29")
            save = dict(base, name=text("Save Job"))
            controls = [dict(field, name=text("Interval"), value="1", x=100),
                        dict(base, name=text("Decrease {}").format(text("Interval")), enabled=False, clickable=False),
                        dict(base, name=text("Increase {}").format(text("Interval")), x=192),
                        dict(base, name=text("Calendar for {}").format(text("First due"))), dict(base, name=text("Cancel"))]

            def errors(state, *extra):
                return list(driver["check_controls"]("upkeep-" + state, [*controls, *extra], area, text))

            disabled = dict(save, clickable=False, enabled=False)
            invalid = dict(date, value="2023-02-29")
            warning = dict(base, role="Error", name=text("A job already has this name."))
            duplicate = dict(field, value="Dryer vent")
            draft = dict(field, value="  SMOKE   alarms ")
            self.assertFalse(errors("duplicate", draft, date, disabled, warning))
            for changed in ("SMOKE   alarms", "  SMOKE alarms "):
                self.assertTrue(errors("duplicate", dict(draft, value=changed), date, disabled, warning))
            self.assertTrue(errors("duplicate", draft, date, save, warning))
            self.assertFalse(errors("valid", field, date, save))
            self.assertTrue(errors("valid", field, invalid, save))
            self.assertTrue(errors("valid", field, date, disabled))
            self.assertFalse(errors("invalid", field, invalid, disabled, dict(warning, name="Invalid date")))
            self.assertTrue(errors("invalid", field, invalid, disabled))
            self.assertFalse(errors("edit", duplicate, date, disabled, warning))
            for shown in (("Feb 29, 2024", "29 Feb 2024") if lang == "en" else ("Feb. 29, 2024", "29. Feb. 2024")):
                self.assertFalse(errors("edit", duplicate, dict(date, value=shown), disabled, warning))
                self.assertTrue(errors("edit", duplicate, dict(date, value=shown.replace("29", "28")), disabled, warning))
                self.assertTrue(errors("invalid", field, dict(date, value=shown), disabled, warning))
            self.assertTrue(errors("edit", duplicate, date, save, warning))
            self.assertTrue(errors("edit", duplicate, date, disabled, dict(warning, name="Another error")))

    def test_upkeep_hides_the_job_editor_while_confirming_in_a_tile(self):
        driver = script("otalk-layouts")
        button = dict(role="Button", x=18, y=60, width=80, height=24, enabled=True, clickable=True)
        keep = dict(button, name="Weiter bearbeiten")
        discard = dict(button, x=135, name="Verwerfen")
        question = dict(button, role="Label", y=15, name="Änderungen verwerfen?")
        words = driver["captions"]("upkeep", "de")

        def errors(*nodes):
            return list(driver["check_controls"]("upkeep-confirm", nodes, dict(width=330, height=207), lambda s: words.get(s, s)))

        self.assertFalse(errors(keep, discard, question))
        self.assertTrue(errors(discard, question))
        self.assertTrue(errors(dict(keep, offscreen=True), discard, question))
        self.assertTrue(errors(keep, discard, question, dict(button, role="TextInput", name="Aufgabe")))

    def test_game_review_checks_both_windows_after_shutdown(self):
        shutdown = script("otalk-game")["check_shutdown"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sam, calculator = root / "otalk.log", root / "otalk-calculator.log"
            sam.touch()
            with self.assertRaises(FileNotFoundError):
                shutdown(root)
            calculator.touch()
            for path in (sam, calculator):
                path.write_bytes(b"Memory block wasn't deallocated\n" * 2)
                with self.assertRaisesRegex(RuntimeError, f"{path.name} reported 2"):
                    shutdown(root)
                path.write_bytes(b"")
            shutdown(root)

    def test_game_menu_measures_the_descender_inside_the_highlight(self):
        measure = script("otalk-game")["menu_padding"]
        item = dict(x=0, y=20, width=200, height=20)

        class Picture:
            height = 120
            bottom = 72

            def __getitem__(self, point):
                x, y = point
                if (40 <= x < 100 and 48 <= y < 67) or (x == 96 and 67 <= y < self.bottom):
                    return (255, 255, 255, 255)
                if 40 <= y < 80:
                    return (20, 100, 230, 255)
                return (40, 50, 60, 255)

        pixels = Picture()
        with patch("PIL.Image.open") as opened:
            image = opened.return_value.__enter__.return_value
            image.load.return_value = pixels
            image.height = pixels.height
            self.assertEqual(measure("row", (0, 0), item, 2), dict(above=8, below=8))
            pixels.bottom -= 1
            self.assertEqual(measure("row", (0, 0), item, 2), dict(above=8, below=9))
            pixels.bottom -= 1
            with self.assertRaisesRegex(RuntimeError, "8 px above and 10 px below"):
                measure("row", (0, 0), item, 2)

    def test_menu_measurements_resolve_only_the_label_they_cover(self):
        others = script("otalk-game")["other_menu_findings"]
        label = dict(level="review", kind="off-centre", text="“Change Game” sits 1 px high")
        current = dict(surface=1, findings=[label])
        parent = dict(surface=2, findings=[label, dict(label, kind="overflow"), dict(label, text="“Hide” sits high")])
        unrelated = dict(surface=3, findings=[label])
        reviews = [current, parent, unrelated]
        self.assertEqual([ok for _, ok in others(reviews, current, 2)], [True, False, False, False])
        self.assertFalse(any(ok for _, ok in others(reviews, current, None)))

    def test_deskcalc_exposes_the_complete_recalled_expression_and_an_empty_line(self):
        layouts = script("otalk-layouts")
        area = dict(width=266, height=84)
        total = "+".join(map(str, range(11, 27)))
        for language, name in (("en", "Expression"), ("de", "Ausdruck")):
            captions = layouts["captions"]("calculator", language)

            def errors(state, *nodes):
                return list(layouts["calculator_display_errors"](nodes, area, lambda s: captions.get(s, s),
                                                               "calculator-" + state, False))

            line = dict(role="TextInput", name=name, x=24, y=38, width=218, height=28,
                        enabled=True, clickable=True, focused=True)
            result = dict(line, value="296")
            label = dict(role="Label", name=total + " =", x=26, y=20, width=216, height=16)
            self.assertFalse(errors("compact-result", result, label))
            self.assertTrue(errors("compact-result", result, dict(label, name="…25+26 =")))
            self.assertTrue(errors("compact-result", result, dict(label, y=24)))
            recalled = dict(line, value=total)
            self.assertFalse(errors("compact-recall", recalled))
            self.assertTrue(errors("compact-recall", recalled, label))
            self.assertTrue(errors("recall", dict(recalled, value="…25+26")))
            self.assertFalse(errors("cleared", line))
            self.assertTrue(errors("cleared", recalled))
            self.assertTrue(errors("cleared", dict(line, focused=False)))
            self.assertTrue(errors("cleared"))
            self.assertFalse(errors("oldest", dict(line, value="2+10")))
            self.assertTrue(errors("oldest", dict(line, value="1+10")))

    def test_a_preview_border_and_caption_do_not_count_as_a_capture(self):
        from PIL import Image, ImageDraw

        painted = script("otalk-layouts")["preview_painted"]
        for scale in (1, 1.25, 1.5, 1.75, 2):
            window = dict(content=dict(x=45, y=62), frame=dict(x=40, y=36))
            well = dict(role="Image", x=16, y=16, width=150, height=112)
            frame = Image.new("RGB", (round(192 * scale), round(184 * scale)), "#1a2b36")
            drawing = ImageDraw.Draw(frame)
            box = tuple(round(x * scale) for x in (21, 42, 171, 132))
            drawing.rectangle(box, outline="white", width=round(scale))
            drawing.text((round(54 * scale), round(136 * scale)), "2560 × 1600 px")
            self.assertFalse(painted(frame, window, [well], scale))
            drawing.rectangle(box, fill="#5395fe")
            self.assertFalse(painted(frame, window, [dict(well, busy=True)], scale))
            self.assertTrue(painted(frame, window, [well], scale))
            self.assertFalse(painted(frame, window, [dict(well, x=110)], scale))

    def test_screenshot_opening_fits_both_the_destination_and_actions(self):
        fit = script("otalk-layouts")["screenshot_fit_errors"]
        area = dict(width=676, height=322)
        folder = dict(role="ComboBox", name="Save in", x=400, y=208, width=260, height=24)
        names = ("Copy to Clipboard", "Record…", "New Screenshot", "Save")
        buttons = [dict(folder, role="Button", name=name, x=16 + 160 * i, y=282, width=130) for i, name in enumerate(names)]

        def errors(*items):
            return list(fit(items, area, lambda s: s))

        self.assertFalse(errors(folder, *buttons))
        self.assertFalse(errors(dict(folder, y=247), *buttons))
        self.assertTrue(errors(dict(folder, y=120), *buttons))
        self.assertTrue(errors(dict(folder, y=270), *buttons))
        self.assertTrue(errors(folder, dict(buttons[0], y=246), *buttons[1:]))
        self.assertTrue(errors(folder, *buttons, dict(folder, role="ScrollBar", enabled=True)))
        self.assertTrue(errors(*buttons))

        area["height"] = 344
        footer = [dict(b, y=304) for b in buttons]
        caption = dict(role="Label", name="2560 × 1600 px", x=296, y=271, width=84, height=17)
        self.assertFalse(errors(folder, caption, *footer))
        self.assertTrue(errors(folder, dict(caption, y=294), *footer))
        self.assertTrue(errors(folder, dict(caption, offscreen=True), *footer))

    def test_screenshot_save_tracks_the_name_and_extension_in_both_languages(self):
        layouts = script("otalk-layouts")
        area = dict(width=840, height=560)
        name = layouts["PNG_LIMIT"]
        self.assertEqual(len((name + ".png").encode()), 255)
        self.assertEqual(len((name + ".webp").encode()), 256)
        for language, save, copy, fmt, png, webp, long, missing in (
                ("en", "Save", "Copy to Clipboard", "Save as", "PNG image", "WebP image",
                 "Shorten the name. The limit is 255 bytes including the extension.", "Enter a name for the screenshot."),
                ("de", "Sichern", "In die Zwischenablage kopieren", "Speichern als", "PNG-Bild", "WebP-Bild",
                 "Kürzen Sie den Namen. Er darf mit der Dateiendung höchstens 255 Byte lang sein.",
                 "Geben Sie einen Namen für das Bildschirmfoto ein.")):
            captions = layouts["captions"]("screenshot", language)

            def errors(state, *nodes, size=area):
                return list(layouts["screenshot_errors"](nodes, size, lambda s: captions.get(s, s), "screenshot-" + state))

            field = dict(role="TextInput", name="Name", x=20, y=30, width=205, height=24, enabled=True, clickable=True)
            entry = dict(field, value=name)
            warning = dict(role="Error", name=long, x=20, y=60, width=210, height=58)
            menu = dict(field, role="ComboBox", name=fmt, y=124, value=webp)
            original = dict(menu, value=png)
            clipboard = dict(field, role="Button", name=copy, y=160, width=180)
            active = dict(clipboard, name=save, x=215, width=84)
            disabled = dict(active, enabled=False, clickable=False)
            self.assertFalse(errors("empty", field, original, dict(warning, name=missing), clipboard, disabled))
            self.assertTrue(errors("empty", field, original, clipboard, disabled))
            self.assertFalse(errors("limit", entry, original, clipboard, active))
            self.assertFalse(errors("restored", entry, original, clipboard, active))
            self.assertTrue(errors("restored", entry, original, clipboard, disabled))
            self.assertTrue(errors("restored", entry, original, warning, clipboard, active))
            self.assertFalse(errors("long", entry, menu, warning, clipboard, disabled))
            self.assertTrue(errors("long", entry, menu, warning, clipboard, active))
            self.assertTrue(errors("long", entry, menu, warning, dict(clipboard, enabled=False), disabled))
            self.assertTrue(errors("long", entry, original, warning, clipboard, disabled))
            self.assertTrue(errors("long", entry, menu, dict(warning, y=70), clipboard, disabled))
            self.assertTrue(errors("long", entry, menu, dict(warning, name=missing), clipboard, disabled))
            self.assertTrue(errors("long", entry, menu, warning, warning, clipboard, disabled))
            tight = dict(width=330, height=207)
            clipped = [dict(n, offscreen=True) for n in (entry, menu, warning)]
            scroll = dict(role="ScrollBar", x=300, y=88, width=14, height=23, enabled=True)
            self.assertFalse(errors("long", *clipped, scroll, clipboard, disabled, size=tight))
            compact = dict(clipboard, name="Copy" if language == "en" else "Kopieren")
            self.assertFalse(errors("long", *clipped, scroll, compact, disabled, size=tight))
            self.assertTrue(errors("long", *clipped, scroll, dict(compact, clickable=False), disabled, size=tight))
            self.assertTrue(errors("long", *clipped, clipboard, disabled, size=tight))
            self.assertTrue(errors("long", *clipped, scroll, clipboard, active, size=tight))
            self.assertTrue(errors("long", *clipped, scroll, clipboard, disabled))

    def test_the_quiz_track_reaches_under_the_status(self):
        check = script("otalk-layouts")["track_errors"]
        area = dict(width=840, height=560)
        bar = dict(role="ProgressBar", name="Spanish phrases", x=16, y=60, width=808, height=14)
        value = dict(role="Label", name="Progress", x=684, y=42, width=140, height=16)

        def errors(track, reading):
            return list(check([track, reading], area, bar["name"], value["name"], full=True))

        self.assertFalse(errors(bar, value))
        self.assertTrue(errors(dict(bar, width=656), value))
        self.assertTrue(errors(bar, dict(value, y=60)))
        self.assertTrue(errors(dict(bar, x=19, width=805), value))

        # The toolbar and list share the smaller inset in a short tile.
        for height, inset in ((204, 12), (207, 12), (270, 12), (271, 16)):
            area = dict(width=330, height=height)
            track = dict(bar, x=inset, width=330 - 2 * inset)
            status = dict(value, x=330 - inset - value["width"])
            self.assertFalse(errors(track, status), height)
            self.assertTrue(errors(dict(track, width=track["width"] - 4), dict(status, x=status["x"] - 4)))
            self.assertTrue(errors(dict(track, x=inset + 4, width=track["width"] - 4), status))

    def test_form_scrollbars_leave_room_for_the_field_frame_and_readings(self):
        check = script("otalk-layouts")["form_gap_errors"]
        area = dict(width=330, height=207)
        bar = dict(role="ScrollBar", x=300, y=30, width=14, height=136)
        down = dict(bar, role="Button", name="Nach unten scrollen", y=166, height=14)
        field = dict(role="TextInput", name="Name", x=16, y=120, width=272, height=24)
        label = dict(role="Label", name="Level", x=272, y=16, width=22, height=16)
        slider = dict(role="Slider", x=16, y=36, width=278, height=20)
        self.assertFalse(list(check([bar, down, field, label, slider], area)))
        clipped = dict(slider, name="Sprache", y=86, height=7.33)
        self.assertTrue(list(check([bar, clipped], area)))
        self.assertFalse(list(check([bar, dict(clipped, offscreen=True)], area)))
        for role in ("CheckBox", "TextInput", "ComboBox", "Label"):
            full = dict(field, role=role, height=16 if role == "Label" else 24)
            self.assertFalse(list(check([bar, full], area)))
            for y in (30, 159):
                partial = dict(full, height=7, y=y)
                self.assertTrue(list(check([bar, partial], area)))
                self.assertFalse(list(check([bar, dict(partial, offscreen=True)], area)))
        for item in [field, label, slider, dict(slider, role="ComboBox", height=24, y=166)]:
            flush = dict(item, width=item["width"] + 6)
            self.assertEqual(len(list(check([bar, down, flush], area))), 1)
            self.assertFalse(list(check([bar, down, dict(flush, offscreen=True)], area)))
            self.assertFalse(list(check([dict(bar, offscreen=True), dict(down, offscreen=True), flush], area)))
            self.assertFalse(list(check([bar, down, dict(flush, y=180)], area)))

    def test_quiz_cards_need_a_whole_phrase_beside_the_correct_group(self):
        check = script("otalk-layouts")["check_controls"]
        area = dict(width=330, height=207)
        label = dict(role="Label", x=20, y=167, width=47, height=16.34, enabled=True)
        group = dict(label, name="Up next")
        phrase = dict(label, name="Thank you", x=115, width=59)
        reviewed = dict(group, name="Reviewed", width=57)
        front = dict(phrase, name="Good morning", width=83)
        back = dict(label, name="Buenos días", x=222, width=72)
        study = dict(label, role="List", name="Study cards", x=12, y=156, width=306, height=39)
        button = dict(role="Button", x=12, y=126, width=80, height=24, enabled=True, clickable=True)
        fixed = [dict(button, name="Restart"), dict(button, name="Reveal", x=235),
                 dict(label, name="Prompt", value="Please", y=76),
                 dict(label, name="Progress", value="1 of 6 remembered", x=209, y=38, width=109, height=16),
                 dict(label, role="ProgressBar", name="Spanish phrases", value="17%", x=12, y=56, width=306, height=14)]

        def errors(*labels, app="quiz", well=study):
            return list(check(app, [*fixed, well, *labels], area, str))

        self.assertFalse(errors(group, phrase, dict(reviewed, offscreen=True)))
        # The old 330×207 tree still called this 1.83-point fragment visible.
        self.assertTrue(errors(dict(group, y=161.17), dict(phrase, x=38, y=191.17, height=1.83)))
        self.assertTrue(errors(group, dict(phrase, height=2)))
        self.assertTrue(errors(group, dict(phrase, offscreen=True)))
        self.assertTrue(errors(reviewed, phrase))
        self.assertTrue(errors(dict(group, clickable=True), phrase))
        self.assertTrue(errors(group, dict(phrase, x=22)))
        self.assertTrue(errors(group, dict(phrase, y=100)))
        self.assertFalse(errors(dict(group, y=130), phrase, well=dict(study, y=120, height=75)))
        self.assertFalse(errors(reviewed, front, back, app="quiz-reviewed"))
        self.assertTrue(errors(group, front, back, app="quiz-reviewed"))
        self.assertTrue(errors(reviewed, front, app="quiz-reviewed"))
        self.assertTrue(errors(reviewed, front, dict(back, x=180), app="quiz-reviewed"))
        self.assertTrue(errors(reviewed, front, dict(back, y=174), app="quiz-reviewed"))

        german = script("otalk-layouts")["captions"]("quiz", "de")
        def translate(s):
            return german.get(s, s)

        nodes = [dict(item, name=translate(item["name"])) for item in [*fixed, study, reviewed, front, back]]
        self.assertEqual(nodes[-1]["name"], "Buenos días")
        self.assertEqual(nodes[-3]["name"], "Geübt")
        self.assertTrue(list(check("quiz-reviewed", nodes, area, translate)))
        next(n for n in nodes if n["name"] == "Fortschritt")["value"] = "1 von 6 gewusst"
        self.assertFalse(list(check("quiz-reviewed", nodes, area, translate)))

        finished = [fixed[0], dict(fixed[2], name="Completion", value="All six remembered"),
                    dict(fixed[3], value="6 of 6 remembered"), dict(fixed[4], value="100%"),
                    study, reviewed, front, back]
        self.assertFalse(list(check("quiz-complete", finished, area, str)))
        self.assertTrue(list(check("quiz-complete", finished + [fixed[1]], area, str)))
        self.assertTrue(list(check("quiz-complete", finished[1:], area, str)))
        self.assertTrue(list(check("quiz-complete", [*finished[:1], fixed[2], *finished[2:]], area, str)))

    def test_german_sweeps_include_the_compact_controls(self):
        tools = script("otalk-layouts")
        with patch.object(sys, "argv", ["otalk-layouts", "quiz", "mixer", "--language", "de", "--small"]):
            self.assertEqual(tools["options"]().apps, ["quiz", "mixer"])
        captions = tools["captions"]("mixer", "de")
        self.assertEqual(captions["Left output"], "Ausgang links")
        self.assertEqual(captions["Speech"], "Sprache")
        self.assertEqual(captions["Voice"], "Stimme")

    def test_compare_painted_answers_even_when_the_agent_name_survives_a_cut(self):
        tools = script("otalk-layouts")
        area = dict(width=330, height=207)
        cards = dict(role="List", name="Lernkarten", x=12, y=156, width=306, height=39)
        answer = dict(role="Label", name="Buenos días", x=224, y=167, width=71.77, height=16)
        heading = dict(answer, name="Geübt", x=20, width=36)
        widths = tools["list_label_widths"]
        full = widths([cards, heading, answer], area, cards)
        self.assertEqual(full, {"Buenos días": 71.77, "Geübt": 36})

        def errors(*nodes):
            return list(tools["shortened_labels"](full, widths(nodes, area, cards)))

        self.assertFalse(errors(heading, dict(answer, x=214)))
        self.assertFalse(errors(dict(answer, offscreen=True), dict(answer, y=100, width=41)))
        self.assertTrue(errors(heading, dict(answer, width=68.82)))

    def test_quiz_wheels_to_the_reviewed_card_and_returns_to_the_top(self):
        tools = script("otalk-layouts")
        layouts = tools["Layouts"]
        driver = layouts.__new__(layouts)
        driver.scale, driver.profile = 1.5, Path("private")
        window = dict(content=dict(x=52, y=75, width=330, height=207))
        cards = dict(role="List", name="Study cards", x=12, y=156, width=306, height=39)
        bar = dict(role="ScrollBar", x=302, y=158, width=14, height=35)
        driver.cli = Mock(return_value={"installed": [{"id": "quiz"}]})
        driver.kit = Mock(return_value="started 12")
        driver.appearance = Mock()
        driver.prepare = Mock()
        driver.settled = Mock()
        driver.activate = Mock()
        driver.reading = Mock()
        driver.record = Mock(return_value=(window, [cards, bar]))

        def wait(what, ready, **kwargs):
            if what != "quiz":
                bottom = driver.kit.call_args.args == ("wheel", 30)
                for value in ("0.00", "1.00"):
                    self.assertEqual(ready(window, [cards, dict(bar, value=value)]), (value == "1.00") == bottom)
                label = dict(role="Label", name="Good morning" if bottom else "Thank you", x=108, y=165, width=83, height=16)
                self.assertTrue(ready(window, [cards, bar, label]))
                self.assertFalse(ready(window, [cards, bar, dict(label, offscreen=True)]))
            return window, [cards, bar]

        driver.wait_for = wait
        with patch.object(sys, "argv", ["otalk-layouts", "quiz", "--small", "--theme", "dark", "--scale", "1.5"]):
            driver.sweep("quiz", tools["options"]())
        self.assertEqual([c.args for c in driver.kit.call_args_list if c.args[0] in ("move", "wheel")],
                         [("move", 217, 250), ("wheel", 30), ("wheel", -30)] * 2)
        self.assertEqual([c.args for c in driver.record.call_args_list if c.args[0] == "quiz-reviewed"],
                         [("quiz-reviewed", f"reviewed-{size}", "dark", 1.5, True) for size in ("330x207", "408x204")])
        self.assertEqual([c.args[0] for c in driver.activate.call_args_list],
                         ["Reveal", "Remembered"] * 5 + ["Restart"])
        self.assertEqual([c.args[1] for c in driver.reading.call_args_list],
                         [f"{i} of 6 remembered" for i in (2, 3, 4, 5, 6, 0)])

    def test_sorting_activity_by_cpu_keeps_the_process_that_started_the_range(self):
        check = script("otalk-layouts")["check_controls"]
        box = dict(x=20, width=420, height=20, enabled=True, clickable=True)
        sample = dict(box, y=12, role="Label", name="Example data")
        cpu = dict(box, y=40, role="ColumnHeader", name="% CPU", value="ascending")
        names = ("Timer", "Calendar", "Sketch", "Postbox", "Photo Album", "Atlas", "Sound Desk", "Map Studio")
        rows = [dict(box, role="Row", name=name + "  101  example", selected=True, y=70 + 20*i)
                for i, name in enumerate(names)]

        def errors():
            return list(check("activity-range", [sample, cpu, *rows], dict(width=900, height=620), str))

        self.assertFalse(errors())
        rows[-1]["selected"] = False
        self.assertTrue(errors())
        rows[-1]["selected"] = True
        cpu["value"] = "descending"
        self.assertTrue(errors())
        cpu["value"] = "ascending"
        rows[4]["offscreen"] = True
        self.assertTrue(errors())

    def test_tracker_forward_must_reach_a_visible_disabled_arrow(self):
        check = script("otalk-layouts")["check_controls"]
        row = dict(role="ListItem", x=20, width=130, height=18, enabled=True, clickable=True)
        path = [dict(row, name="Music", y=60, selected=True), dict(row, name="Concert notes.txt", y=80)]
        forward = dict(role="Button", name="Forward", x=32, y=26, width=20, height=20, enabled=False)

        def errors(*extra):
            return list(check("tracker-forward", [*path, *extra], dict(width=330, height=207), str))

        self.assertFalse(errors(forward))
        self.assertTrue(errors())
        for flag in ("enabled", "offscreen", "clickable"):
            self.assertTrue(errors(dict(forward, **{flag: True})), flag)

    def test_tracker_back_keeps_both_arrows_and_the_parent_button_reachable(self):
        check = script("otalk-layouts")["check_controls"]
        button = dict(role="Button", width=22, y=32, height=20, enabled=True, clickable=True)
        back, forward, up = [dict(button, name=name, x=6 + i * 28) for i, name in enumerate(("Back", "Forward", "Up"))]
        row = dict(button, role="ListItem", x=12, width=100, name="Music", y=72, selected=False)

        def errors(*nodes):
            return list(check("tracker-back", nodes, dict(width=330, height=207), str))

        self.assertFalse(errors(row, back, forward, up))
        self.assertTrue(errors(row, back, dict(forward, enabled=False), up))
        self.assertTrue(errors(row, back, dict(forward, x=30), dict(up, x=54)))
        self.assertTrue(errors(dict(row, selected=True), back, forward, up))
        self.assertTrue(errors(row, dict(row, name="Concert notes.txt", y=92), back, forward, up))

    def test_stepper_review_checks_the_limit_and_each_named_button(self):
        layouts = script("otalk-layouts")
        captions = layouts["captions"]("fieldbook", "de")
        row = dict(y=25, height=24, width=24, enabled=True, clickable=True, role="Button")
        less = dict(row, x=15, name="Anzahl verringern", enabled=False)
        entry = dict(row, x=45, width=40, name="Anzahl", role="TextInput", value="1")
        more = dict(row, x=91, name="Anzahl erhöhen")

        def errors(*nodes):
            return list(layouts["stepper_errors"](nodes, dict(width=330, height=207),
                                                   lambda name: captions.get(name, name), "Count", 1, 999))

        self.assertFalse(errors(less, entry, more))
        self.assertTrue(errors(dict(less, enabled=True), entry, more))
        self.assertTrue(errors(less, entry, dict(more, x=82)))
        self.assertTrue(errors(less, entry, dict(more, name="Increase Count")))
        self.assertTrue(errors(less, entry, dict(more, offscreen=True)))

    def test_fieldbook_review_clears_the_selection_when_saving_reorders_totals(self):
        check = script("otalk-layouts")["fieldbook_totals"]
        chart = dict(role="List", name="Birds by species", value="43", x=15, y=55, width=370, height=420)
        row = dict(role="ListItem", enabled=True, clickable=True, x=16, width=340, height=40)
        first = dict(row, y=60, name="Mallard", value="18")
        second = dict(row, y=100, name="American coot", value="17")

        def errors(*nodes, saved=True):
            return list(check(nodes, dict(width=840, height=560), str, saved=saved))

        self.assertFalse(errors(chart, first, second))
        self.assertTrue(errors(dict(chart, value="34"), first, second))
        self.assertTrue(errors(chart, first, dict(second, y=40)))
        self.assertTrue(errors(chart, dict(first, selected=True), second))
        self.assertTrue(errors(chart, first, dict(second, selected=True)))
        self.assertTrue(errors(chart, first, dict(first, name="Gadwall", selected=True), second))
        self.assertTrue(errors(chart, dict(first, value="18 B"), second))
        before = dict(chart, value="34")
        mallard = dict(first, y=140, value="9")
        self.assertFalse(errors(before, dict(mallard, selected=True), second, saved=False))
        self.assertTrue(errors(before, mallard, second, saved=False))

    def test_fieldbook_removal_warning_names_the_unsaved_changes_in_both_languages(self):
        layouts = script("otalk-layouts")
        area = dict(width=840, height=560)
        for lang in ("en", "de"):
            captions = layouts["captions"]("fieldbook", lang)

            def text(name):
                return captions.get(name, name)

            row = dict(x=432, y=80, width=290, height=24, role="Label")
            question = dict(row, name=text("Remove this sighting?"))
            warning = "Deine ungespeicherten Änderungen gehen verloren." if lang == "de" else "Your unsaved changes will be lost."
            detail = dict(row, y=110, name=warning)
            cancel = dict(row, y=148, width=100, role="Button", name=text("Cancel"), clickable=True, enabled=True)
            remove = dict(cancel, x=550, name=text("Remove"))
            selected = dict(row, x=18, height=48, role="ListItem", name="Gadwall", value="4", selected=True, enabled=False)
            name = dict(row, x=24, width=50, y=86, name="Gadwall")
            count = dict(name, x=280, width=8, name="4")

            def errors(message, sighting=selected, number=count):
                nodes = [sighting, name, number, question, message, cancel, remove]
                return list(layouts["check_controls"]("fieldbook-confirm", nodes, area, text))

            self.assertFalse(errors(detail))
            self.assertTrue(errors(dict(detail, name="Gadwall · 4")))
            self.assertTrue(errors(detail, dict(selected, selected=False)))
            self.assertTrue(errors(detail, dict(selected, clickable=True)))
            self.assertTrue(errors(detail, number=dict(count, y=98)))

    def test_fieldbook_validates_count_before_and_after_blur(self):
        layouts = script("otalk-layouts")
        area = dict(width=840, height=560)
        for language in ("en", "de"):
            captions = layouts["captions"]("fieldbook", language)

            def text(name):
                return captions.get(name, name)

            button = dict(y=210, x=440, width=90, height=24, enabled=True, clickable=True, role="Button")
            species = dict(button, y=80, name=text("Species"), role="TextInput", value="Gadwall")
            remove = dict(button, name=text("Remove"))
            problem = dict(button, y=140, role="Error", name=text("Enter 1 to 999."))
            for state, raw, dirty, invalid in (
                    ("limit", "999", True, False), ("blank", "", False, True), ("over", "1000", False, True),
                    ("blur", "1000", False, True), ("original", "4", False, False)):
                count = dict(button, name=text("Count"), role="TextInput", y=112, x=544, width=36, focused=state != "blur")
                if raw:
                    count["value"] = raw
                note = dict(button, y=170, name=text("Note"), role="TextInput", focused=state == "blur")
                less = dict(button, name=text("Decrease {}").format(text("Count")), x=514, y=112, width=24, enabled=not invalid)
                more = dict(button, name=text("Increase {}").format(text("Count")), x=586, y=112, width=24,
                            enabled=not invalid and raw != "999")
                save = dict(button, name=text("Save Changes"), x=675, enabled=dirty)
                items = [species, remove, note, count, less, more, save] + ([problem] if invalid else [])

                def errors(tree):
                    return list(layouts["check_controls"]("fieldbook-" + state, tree, area, text))

                with self.subTest(state=state, language=language):
                    self.assertFalse(errors(items))
                    for control in (less, more, save):
                        self.assertTrue(errors([dict(n, enabled=not n["enabled"]) if n is control else n for n in items]))
                    self.assertTrue(errors([n for n in items if n is not count]))
                    self.assertTrue(errors([dict(n, value="100") if n is count else n for n in items]))
                    self.assertTrue(errors([dict(n, focused=False) for n in items]))
                    self.assertTrue(errors(items[:-1] if invalid else [*items, problem]))

    def test_fieldbook_reviews_both_ends_of_the_outing_list(self):
        layouts = script("otalk-layouts")
        area = dict(width=330, height=207)
        rows = [dict(role="ListItem", name=name, x=16, y=74 + i * 30, width=284, height=30, clickable=True, enabled=True)
                for i, name in enumerate(layouts["OUTINGS"])]

        def errors(state, nodes):
            return list(layouts["check_controls"]("fieldbook-" + state, nodes, area, str))

        for state, selected in (("first", 0), ("last", 2)):
            tree = [dict(n, selected=i == selected) for i, n in enumerate(rows)]
            self.assertFalse(errors(state, tree))
            self.assertTrue(errors(state, rows))
            self.assertTrue(errors(state, [tree[0], dict(tree[1], selected=True), tree[2]]))
            self.assertTrue(errors(state, [tree[0], dict(tree[1], y=10), tree[2]]))
            self.assertTrue(errors(state, tree[:-1]))

    def test_fieldbook_keeps_a_short_row_for_a_bird_without_notes(self):
        layouts = script("otalk-layouts")
        area = dict(width=330, height=207)
        long = dict(role="ListItem", name=layouts["LONG_SPECIES"], value="1", enabled=True, clickable=True,
                    x=16, y=74, width=284, height=48)
        caption = dict(role="Label", name="Low over the water", x=22, y=98, width=112, height=16)
        short = dict(long, name="Marsh wren", y=122, height=30, selected=True)

        def errors(*nodes):
            return list(layouts["check_controls"]("fieldbook-rows", nodes, area, str))

        self.assertFalse(errors(long, caption, short))
        self.assertTrue(errors(long, short))
        self.assertTrue(errors(long, caption, dict(short, selected=False)))
        self.assertTrue(errors(long, caption, dict(short, height=48)))
        self.assertTrue(errors(dict(long, name="Northern…"), caption, short))

    def test_fieldbook_rejects_a_non_leap_date_in_a_translated_form(self):
        layouts = script("otalk-layouts")
        captions = layouts["captions"]("fieldbook", "de")
        area = dict(width=840, height=560)
        site = dict(x=540, y=90, width=200, height=24, role="TextInput", name="Ort", value="Cedar Landing")
        date = dict(site, y=126, name="Datum", value="2027-02-29")
        calendar = dict(x=748, y=126, width=24, height=24, role="Button", name="Kalender für Datum", enabled=True, clickable=True)
        problem = dict(x=540, y=158, width=220, height=20, role="Error", name="Gib ein gültiges Datum ein.")
        start = dict(x=600, y=188, width=140, height=24, role="Button", name="Exkursion starten", enabled=False)

        def errors(state, field, action, *extra):
            nodes = [site, field, action, *extra]
            return list(layouts["check_controls"](state, nodes, area, lambda name: captions.get(name, name)))

        bad = "fieldbook-bad-date"
        self.assertFalse(errors(bad, date, start, calendar, problem))
        self.assertTrue(errors(bad, date, dict(start, enabled=True), calendar, problem))
        self.assertTrue(errors(bad, date, start, problem))
        self.assertTrue(errors(bad, date, start, calendar, problem, problem))
        self.assertFalse(errors("fieldbook-new-site", dict(date, value="2028-02-29"), dict(start, enabled=True), calendar))

    def test_narrow_pantry_review_requires_the_extra_quantity_and_a_way_back(self):
        layouts = script("otalk-layouts")
        area = dict(width=330, height=207)
        row = dict(x=8, width=72, height=24, enabled=True, clickable=True, role="Button")
        nodes = [dict(row, y=30, name="Recipes"), dict(row, x=240, y=30, name="Reset"),
                 dict(row, x=95, y=30, role="Label", name="Progress", value="1 of 18 checked"),
                 dict(row, y=95, role="CheckBox", name="Blueberries", checked=False),
                 dict(row, x=125, y=95, role="Label", name="Blueberries amount", value="1/2 cup more, have 1 cup")]

        def errors(tree):
            return list(layouts["check_controls"]("pantry", tree, area, str))

        self.assertFalse(errors(nodes))
        self.assertTrue(errors(nodes[1:]))
        self.assertTrue(errors([*nodes[:-1], dict(nodes[-1], value="1 1/2 cups")]))
        self.assertTrue(errors([*nodes[:-2], dict(nodes[-2], checked=True), nodes[-1]]))

    def test_clatter_tracks_the_pad_cursor_separately_from_the_playing_step(self):
        driver = script("otalk-layouts")
        area = dict(width=330, height=207)
        item = dict(x=10, y=72, width=20, height=20, enabled=True, clickable=True)
        for language in ("en", "de"):
            labels = driver["captions"]("clatter", language)

            def text(key):
                return labels.get(key, key)

            nodes = [dict(item, role="Table", name=text("Pattern") + ", 4 rows, 8 columns"),
                     dict(item, role="Button", name=text("Play")), dict(item, role="Button", name=text("Rhythm")),
                     dict(item, role="ComboBox", name="Tempo", value=text("Medium"))]
            for step in range(1, 9):
                nodes.append(dict(item, role="ColumnHeader", name=text(f"Step {step}"), selected=False))
            for voice, hits in (("Thud", [1, 6]), ("Knock", [8]), ("Rattle", [1, 2, 4, 5, 7]), ("Honk", [5, 8])):
                nodes.append(dict(item, role="RowHeader", name=text(voice)))
                for step in range(1, 9):
                    label = text(voice) + ", " + text(f"Step {step}")
                    nodes.append(dict(item, role="CheckBox", name=label, checked=step in hits))
            nodes[-1]["focused"] = True
            if language == "de":
                self.assertEqual(nodes[-1]["name"], "Hupe, Schritt 8")

            def errors():
                return list(driver["check_controls"]("clatter", nodes, area, text))

            self.assertFalse(errors())
            for node, key in ((nodes[4], "selected"), (nodes[-1], "focused"), (nodes[-1], "checked"), (nodes[-2], "clickable")):
                node[key] = not node[key]
                self.assertTrue(errors(), key)
                node[key] = not node[key]

    def test_clatter_counts_only_new_streams_that_played_out(self):
        played = script("otalk-layouts")["clatter_played"]
        stream = b"fakesound: stream 12: S16Le 48000 Hz\n"
        self.assertFalse(played(stream + b"fakesound: stream 11: drained\nfakesound: stream 12: flushed\n"))
        self.assertTrue(played(stream + b"fakesound: stream 12: drained\n"))

    def test_roster_calendar_keeps_the_date_and_its_translated_mark(self):
        driver = script("otalk-layouts")
        words = driver["captions"]("roster", "de")
        area = dict(width=840, height=560)
        label = dict(x=20, y=40, width=90, height=24, role="Label", enabled=True)
        field = dict(label, role="TextInput", name="Datum", value="2028-02-29")
        button = dict(label, role="Button", clickable=True)
        day = dict(button, name="Dienstag, 29. Februar 2028", value="Gebucht", selected=True)
        controls = [dict(label, role="CheckBox", name="Geschlossen"), dict(button, name="Kalender für Datum"),
                    dict(button, name="Schichten"), dict(label, name="Auswahl", value="2028-02-29"), field]

        def errors(nodes, size=area):
            return list(driver["check_controls"]("roster-date", nodes, size, lambda t: words.get(t, t)))

        self.assertFalse(errors([*controls, day]))
        self.assertTrue(errors([*controls, dict(day, value="Booked")]))
        self.assertTrue(errors(controls))
        self.assertFalse(errors(controls, dict(width=330, height=207)))
        self.assertTrue(errors([*controls, day], dict(width=330, height=207)))

    def test_roster_checks_cell_contrast_and_opaque_fills_across_the_current_column(self):
        check = script("otalk-layouts")["roster_contrast"]
        frame = dict(x=50, y=40, width=340, height=237)
        window = dict(frame=frame, content=dict(x=55, y=65, width=330, height=207))
        nodes = [dict(role="CheckBox", name=f"Morning shift, {day}", x=100 + i * 30,
                      y=60, width=20, height=20, checked=i == 0)
                 for i, day in enumerate(("Monday", "Tuesday", "Wednesday"))]

        def errors(tuesday, wednesday):
            colors = {(24, 134): (20, 20, 20), (230, 190): (80, 140, 255),
                      (290, 190): tuesday, (350, 190): wednesday}
            with patch("PIL.Image.open") as opened:
                opened.return_value.__enter__.return_value.getpixel.side_effect = colors.__getitem__
                return list(check("grid", window, nodes, 2, str, "roster-disabled"))

        visible, faint = (55, 55, 55), (25, 25, 25)
        self.assertFalse(errors(visible, visible))
        self.assertIn("contrast", errors(faint, faint)[0])
        self.assertIn("changed the fill", errors((55, 60, 65), visible)[0])

    def test_roster_review_distinguishes_disabled_cells_from_a_locked_keyboard_cursor(self):
        driver = script("otalk-layouts")
        frame = dict(width=330, height=207)
        row = dict(x=4, y=8, width=20, height=20, enabled=True)
        head = [dict(row, role="Table", name="Schedule, 3 rows, 7 columns"),
                dict(row, role="Label", name="Selection", value="2")]
        head.extend(dict(row, role="ColumnHeader", name=day, selected=i == 1) for i, day in enumerate(driver["COLUMNS"]))
        head.extend(dict(row, role="RowHeader", name=shift) for shift in driver["ROWS"])
        cells = [dict(row, role="CheckBox", name=f"{shift}, {day}", enabled=False, checked=(i, j) in ((0, 0), (1, 1)))
                 for i, shift in enumerate(driver["ROWS"]) for j, day in enumerate(driver["COLUMNS"])]
        closed = dict(row, role="CheckBox", name="Closed", checked=True)
        locked = dict(row, role="CheckBox", name="Locked", checked=False)

        def errors(state, *extra):
            return list(driver["check_controls"](state, [*head, *cells, *extra], frame, str))

        self.assertFalse(errors("roster-disabled", closed, locked))
        cells[9]["focused"] = True
        self.assertTrue(errors("roster-disabled", closed, locked))
        closed["checked"], locked["checked"] = False, True
        notice = dict(row, role="Label", name="Published", y=37)
        self.assertFalse(errors("roster-locked", closed, locked, notice))
        for y in (26, 150):
            self.assertTrue(errors("roster-locked", closed, locked, dict(notice, y=y)))
        cells[9]["clickable"] = True
        self.assertTrue(errors("roster-locked", closed, locked, notice))
        cells[9]["clickable"] = False
        cells[8]["checked"], cells[9]["checked"] = False, True
        self.assertTrue(errors("roster-locked", closed, locked, notice))

    def test_the_desktop_lint_opens_each_layout_demo_in_its_own_profile(self):
        with tempfile.TemporaryDirectory() as home:
            apps = script("ui-lint", TSESSION_DIR=home)["apps"](home)
            layouts = script("otalk-layouts")["DEMOS"]
            self.assertCountEqual(layouts, script("otalk-pilot")["DEMOS"])
            for app in layouts:
                commands = [args for name, args, _, _ in apps if name.startswith("otalk's ") and args[-2:] == ["demo", app]]
                self.assertEqual(commands, [["otalk", "--profile", str(Path(home) / f".otalk-{app}"), "demo", app]])

    def test_host_upgrade_refreshes_only_existing_olo_copies_of_otalk(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            refresh = script("host-upgrade", HOME=tmp)["upgrade_armada_skills"]
            root = DEV.parents[1]
            current = (root / ".claude/skills/otalk/SKILL.md").read_bytes()
            ours = home / ".agents/skills/otalk/SKILL.md"
            custom = home / ".claude/skills/otalk/SKILL.md"
            self.assertEqual(refresh(root, False), [])
            self.assertFalse(ours.exists())
            for file in (ours, custom):
                file.parent.mkdir(parents=True)
            old = b"<!-- Kept up to date by Olo; earlier copy -->"
            ours.write_bytes(old)
            custom.write_text("My own instructions")
            self.assertEqual(refresh(root, True), ["otalk (.agents)"])
            self.assertEqual(ours.read_bytes(), old)
            self.assertEqual(refresh(root, False), ["otalk (.agents)"])
            self.assertEqual(ours.read_bytes(), current)
            self.assertEqual(custom.read_text(), "My own instructions")
            self.assertEqual(refresh(root, False), [])
            custom.unlink()
            custom.parent.rmdir()
            checkout = home / "checkout"
            checkout.mkdir()
            (checkout / "SKILL.md").write_bytes(old)
            custom.parent.symlink_to(checkout, target_is_directory=True)
            self.assertEqual(refresh(root, False), [])
            self.assertEqual((checkout / "SKILL.md").read_bytes(), old)

    def test_recovery_uses_the_jato_dev_host_for_children(self):
        previous = os.umask(0o077)
        try:
            with tempfile.TemporaryDirectory() as tmp:
                target = Path(tmp)
                program = target / "jato-dev/otalk"
                program.parent.mkdir()
                program.touch()
                faults = script("otalk-faults", TSESSION_PROFILE="jato-dev", CARGO_TARGET_DIR=tmp, TMPDIR=tmp)
                self.assertEqual(faults["PROGRAM"], program)
                with patch.object(sys, "argv", ["otalk-faults", "--case", "editor"]), \
                     patch.object(faults["Run"], "ok", autospec=True) as init, \
                     patch.object(faults["Run"], "editor", autospec=True) as check, \
                     patch("os.geteuid", return_value=1000), patch("resource.setrlimit"), patch("builtins.print"):
                    faults["main"]()
                runner = check.call_args.args[0]
                init.assert_called_once_with(runner, "init", "atlas")
                self.assertEqual(runner.env["TSESSION_PROFILE"], "jato-dev")
                self.assertEqual(Path(runner.command[0]), program)
        finally:
            os.umask(previous)

    def test_direct_activation_stops_after_both_ready_and_waiting(self):
        previous = os.umask(0o077)
        try:
            faults = script("otalk-faults")
        finally:
            os.umask(previous)
        with tempfile.TemporaryDirectory() as tmp:
            original, app = Path(tmp) / "before", Path(tmp) / "after"
            for folder in (original, app):
                folder.mkdir()
                (folder / "active.json").write_text("{}")
            (app / "objects").mkdir()
            (app / "objects" / ("a" * 64)).touch()
            (app / "drafts").mkdir()
            phases = ["draft", "checking", "ready", "waiting"]
            journal = app / "drafts/edit.json"
            def write(n):
                journal.write_text(json.dumps({"events": [{"phase": p} for p in phases[:n]]}))
            write(2)
            first = ["source-object", "draft-and-checking"]
            self.assertEqual(faults["publication_writes"](original, app), (first, phases[:2]))
            write(3)
            with self.assertRaises(AssertionError):
                faults["publication_writes"](original, app)
            write(4)
            self.assertEqual(faults["publication_writes"](original, app), (first + ["ready-and-waiting"], phases))

    def test_only_the_new_private_desktop_opts_into_otalk(self):
        session = script("otalk")["Session"]
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, OLO_SOCKET="inherited"):
            root = Path(tmp)
            runner = session(root, root)
            runner.run = Mock(return_value="{}")
            runner.desktop = Mock(return_value={"OLO_SOCKET": str(root / "somewhere-else")})
            with self.assertRaisesRegex(RuntimeError, "private desktop"):
                runner.kit("start")
            with self.assertRaisesRegex(RuntimeError, "private desktop"):
                runner.cli("compare", "hours", "draft")
            runner.desktop.return_value["OLO_SOCKET"] = str(root / "run/server")
            current = {"language": "de", "otalk_enabled": False}
            runner.ipc = Mock(side_effect=[{"settings": current}, {}, {"settings": dict(current, otalk_enabled=True)}])
            runner.kit("start", opt_in=False)
            runner.ipc.assert_not_called()
            runner.kit("start")
            self.assertEqual(runner.ipc.call_args_list[1].kwargs["settings"], {"language": "de", "otalk_enabled": True})
            runner.cli("compare", "hours", "draft")
            self.assertEqual(runner.run.call_args.kwargs["env"]["OLO_SOCKET"], str(root / "run/server"))
            self.assertNotIn("OLO_SOCKET", runner.env)
            runner.ipc.side_effect = [{"settings": current}, {}, {"settings": current}]
            with self.assertRaisesRegex(RuntimeError, "Experimental"):
                runner.kit("start")

    def test_session_ignores_caller_handoffs_and_cleans_up_partial_startup(self):
        session = script("otalk")["Session"]
        handoffs = ("WAYLAND_SOCKET", "OLO_RESTORE", "OLO_RESTARTED", "OLO_MOVED", "OLO_UPGRADE_FD", "OLO_HOME",
                    "OLO_APP_SERVER_SETTINGS", "TSESSION_SETTINGS")
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, dict.fromkeys(handoffs, "inherited")):
            root = Path(tmp)
            runner = session(root, root)
            self.assertFalse(set(handoffs) & runner.env.keys())
            runner.cli = Mock()
            runner.kit = Mock(side_effect=[RuntimeError("startup failed"), None])
            with self.assertRaisesRegex(RuntimeError, "startup failed"):
                runner.exercise(Mock())
            self.assertEqual([c.args[0] for c in runner.kit.call_args_list], ["start", "stop"])

    def test_experimental_build_includes_the_desktop_controls(self):
        module = script("otalk", TSESSION_PROFILE="debug")
        artifact = {"reason": "compiler-artifact", "target": {"name": "otalk", "kind": ["bin"]},
                    "executable": "/build/debug/otalk"}
        with patch("shutil.which", return_value="jato"), patch("subprocess.run") as run:
            run.side_effect = [Mock(returncode=0, stdout="old Jato"), Mock(stdout=json.dumps(artifact))]
            self.assertEqual(module["build"](Path("/build"), experimental=True), Path(artifact["executable"]))
            args = run.call_args.args[0]
            self.assertEqual(args[:3], ["jato", "dev", "build"])
            self.assertNotIn("--cargo-profile", args)
            packages = {args[i + 1] for i, flag in enumerate(args) if flag == "-p"}
            self.assertTrue({"olo-preferences", "olo-deskbar", "olo-palette", "app_server", "olo-otalk"} <= packages)

    def test_olo_stages_the_otalk_host_and_notice_without_installing_the_pilot(self):
        audit = script("otalk-pilot")["audit"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            host, source = root / "apps/otalk", root / "data/otalk"
            for path in (host, source, root / "tools"):
                path.mkdir(parents=True)
            (root / "Cargo.lock").write_text("")
            release = root / "tools/release.sh"
            normal = (DEV.parent / "release.sh").read_text()
            metadata = {"packages": [{"manifest_path": str(host / "Cargo.toml"), "dependencies": [],
                                      "targets": [{"name": "otalk", "kind": ["bin"]}]}]}
            with patch.dict(audit.__globals__, ROOT=root, HOST=host, SOURCE=source, ROOTS=[host, source]), \
                    patch("subprocess.check_output", return_value=json.dumps(metadata)):
                release.write_text(normal)
                audit()
                for unsafe in (normal.replace("for b in target/release/olo-*", "for b in target/release/*"),
                               normal.replace("bin/olo-otalk", "bin/otalk"),
                               normal.replace("data/otalk/LICENSE-Ply3", "LICENSE"),
                               normal + "\ncp -r data/otalk $SHARE/\n",
                               normal + "\ncp target/release/otalk bin/\n"):
                    release.write_text(unsafe)
                    with self.assertRaises(SystemExit):
                        audit()

    def test_build_uses_the_reported_target_for_cli_and_desktop(self):
        for runner, target in (("jato", "shared"), ("jato", "managed target"), ("cargo", "shared")):
            cases = [("debug", "debug", False), ("debug", "debug", True), ("release", "release", False), ("release", "release", True)]
            if runner == "jato":
                cases.extend([("debug", "jato-dev", False), ("jato-dev", "jato-dev", False)])
            else:
                cases.append(("jato-dev", "debug", False))
            for profile, reported, pinned in cases:
                with self.subTest(runner=runner, target=target, profile=profile, reported=reported, pinned=pinned), tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp).resolve()
                    shared = root / "shared"
                    program = root / target / reported / "otalk"
                    for path in (shared / profile / "otalk", program):
                        path.parent.mkdir(parents=True, exist_ok=True)
                        path.touch(mode=0o700)
                    module = script("otalk", TSESSION_PROFILE=profile, CARGO_TARGET_DIR=str(shared))
                    messages = [
                        {"reason": "compiler-artifact", "target": {"name": "otalk", "kind": ["lib"]}, "executable": None},
                        {"reason": "compiler-artifact", "target": {"name": "otalk", "kind": ["bin"]}, "executable": str(program)},
                        {"reason": "compiler-artifact", "target": {"name": "olo-preview", "kind": ["bin"]},
                         "executable": str(program.parent / "olo-preview")},
                        {"reason": "build-finished", "success": True},
                    ]
                    args = ["otalk", "--build", "--out", str(root / "out")]
                    if pinned:
                        args.append("--cargo-profile")
                    with patch.object(sys, "argv", args), \
                            patch("shutil.which", return_value=runner if runner == "jato" else None), \
                            patch("tempfile.TemporaryDirectory", return_value=tempfile.TemporaryDirectory(dir=tmp)), \
                            patch("subprocess.run") as run, patch.object(module["Session"], "exercise", autospec=True) as exercise:
                        help_output = [Mock(returncode=0, stdout="old Jato")] if runner == "jato" else []
                        run.side_effect = [*help_output, Mock(stdout="\n".join(map(json.dumps, messages)))]
                        module["main"]()
                    command = ["jato", "dev", "build"] if runner == "jato" else ["cargo", "build"]
                    if profile == "release":
                        command.append("--release")
                    elif runner == "jato" and pinned:
                        command.append("--cargo-profile")
                    command += ["--message-format=json-render-diagnostics", "-p", "olo-otalk", "-p", "app_server",
                                "-p", "olo-session", "-p", "olo-bus", "-p", "olo-fakesound", "-p", "olo-preview"]
                    if runner == "jato":
                        self.assertEqual(run.call_args_list[0].args[0], ["jato", "--help"])
                    self.assertEqual(run.call_count, 2 if runner == "jato" else 1)
                    run.assert_called_with(command, cwd=module["ROOT"], check=True, stdout=subprocess.PIPE, text=True)
                    session = exercise.call_args.args[0]
                    with patch("subprocess.run", return_value=Mock(returncode=0, stdout="{}")) as launch:
                        session.cli("status", "hours")
                        session.kit("run", "otalk")
                    cli, desktop = launch.call_args_list
                    self.assertEqual(cli.args[0][0], program)
                    self.assertEqual(desktop.kwargs["env"]["CARGO_TARGET_DIR"], str(root / target))
                    self.assertEqual(desktop.kwargs["env"]["TSESSION_PROFILE"], reported)

    def test_build_keeps_exported_programs_together_until_the_session_ends(self):
        for app, profile, flags, folder, failure in [
            ("hours", "debug", [], "jato-dev", None),
            ("experimental", "debug", [], "jato-dev", None),
            ("experimental", "debug", ["--cargo-profile"], "debug", None),
            ("hours", "release", [], "release", None),
            ("hours", "debug", [], "jato-dev", "build"),
            ("hours", "debug", [], "jato-dev", "session"),
        ]:
            with self.subTest(profile=profile, flags=flags, failure=failure), tempfile.TemporaryDirectory() as tmp:
                scratch = tempfile.TemporaryDirectory(dir=tmp)
                target = Path(scratch.name).resolve()
                module = script("otalk", TSESSION_PROFILE=profile)
                names = ["otalk", "olo-app-server", "olo-session", "olo-bus", "olo-fakesound"]
                if app == "experimental":
                    names.extend(["olo-preferences", "olo-deskbar", "olo-palette"])
                compiler_dirs = {key: os.environ.get(key) for key in ("CARGO_TARGET_DIR", "TMPDIR")}

                def build(command, **options):
                    self.assertNotIn("env", options)
                    self.assertEqual({key: os.environ.get(key) for key in compiler_dirs}, compiler_dirs)
                    if command == ["jato", "--help"]:
                        return Mock(returncode=0, stdout="--export-executables DIR")
                    self.assertEqual(command[:3], ["jato", "dev", "build"])
                    self.assertEqual("--cargo-profile" in command, bool(flags))
                    self.assertEqual("--release" in command, profile == "release")
                    # Only the private dev desktop shares the layout tests'
                    # feature selection. A release carries regular binaries.
                    if folder == "jato-dev":
                        self.assertIn("--lib", command)
                        self.assertEqual(command[command.index("--test") + 1], "experimental")
                        self.assertEqual([command[i + 1] for i, arg in enumerate(command) if arg == "--bin"], names)
                        self.assertNotIn("olo-preview", command)
                        for package in ("olo-kit", "olo-kit-base", "otalk-*", "olo-activity", "olo-disk-usage",
                                        "olo-screenshot", "olo-tracker"):
                            self.assertIn(package, command)
                    else:
                        self.assertNotIn("--test", command)
                    self.assertFalse(any(arg.startswith("--message-format") for arg in command))
                    self.assertEqual(options["cwd"], module["ROOT"])
                    destination = Path(command[command.index("--export-executables") + 1])
                    self.assertEqual(destination, target / folder)
                    self.assertFalse(destination.exists())
                    root = destination / "jato-new"
                    root.mkdir(parents=True)
                    if failure == "build":
                        raise subprocess.CalledProcessError(101, command)
                    records = []
                    for i, name in enumerate(names):
                        path = root / str(i) / name
                        path.parent.mkdir()
                        path.touch(mode=0o700)
                        records.append({"name": name, "path": str(path)})
                    return Mock(returncode=0, stdout=json.dumps({"directory": str(root), "executables": records}))

                def exercise(session, args):
                    self.assertEqual(session.program, target / folder / "otalk")
                    self.assertEqual(session.env["TSESSION_PROFILE"], folder)
                    self.assertEqual(session.env["CARGO_TARGET_DIR"], str(target))
                    self.assertEqual(session.env["TSESSION_TARGET"], str(target))
                    self.assertTrue(all(session.program.with_name(name).is_file() for name in names))
                    if failure == "session":
                        raise RuntimeError("session failed")

                argv = ["otalk", "--build", app, "--out", str(Path(tmp) / "report"), *flags]
                with patch.object(sys, "argv", argv), patch("shutil.which", return_value="jato"), \
                        patch("tempfile.TemporaryDirectory", return_value=scratch), patch("subprocess.run", side_effect=build) as run, \
                        patch.object(module["Session"], "exercise", autospec=True, side_effect=exercise) as session:
                    if failure:
                        with self.assertRaises(subprocess.CalledProcessError if failure == "build" else RuntimeError):
                            module["main"]()
                    else:
                        module["main"]()
                    self.assertEqual(run.call_count, 2)
                    self.assertEqual(session.call_count, int(failure != "build"))
                    self.assertFalse(target.exists())

    def test_build_rejects_an_executable_from_the_wrong_profile(self):
        for profile, flags, runner, reported in [
            ("debug", ["--cargo-profile"], "jato", "jato-dev"),
            ("release", [], "jato", "debug"),
            ("release", [], "jato", "jato-dev"),
            ("debug", [], None, "jato-dev"),
            ("debug", [], "jato", "other"),
        ]:
            module = script("otalk", TSESSION_PROFILE=profile)
            with self.subTest(profile=profile, flags=flags, runner=runner, reported=reported), \
                    patch.object(sys, "argv", ["otalk", "--build", *flags]), patch("shutil.which", return_value=runner), \
                    patch("subprocess.run") as run, patch.object(module["Session"], "exercise") as exercise:
                run.return_value.stdout = json.dumps({"reason": "compiler-artifact", "target": {"name": "otalk", "kind": ["bin"]},
                                                      "executable": f"/target/{reported}/otalk"})
                with self.assertRaisesRegex(SystemExit, "did not report"):
                    module["main"]()
                exercise.assert_not_called()

    def test_build_never_uses_an_old_binary_when_the_executable_is_missing(self):
        with tempfile.TemporaryDirectory() as tmp:
            old = Path(tmp) / "debug" / "otalk"
            old.parent.mkdir()
            old.touch(mode=0o700)
            module = script("otalk", TSESSION_PROFILE="debug", CARGO_TARGET_DIR=tmp)
            with patch.object(sys, "argv", ["otalk", "--build"]), patch("shutil.which", return_value="jato"), \
                    patch("subprocess.run") as run, patch.object(module["Session"], "exercise") as exercise:
                for path, message in ((None, "did not report"), (Path(tmp) / "release" / "otalk", "did not report"),
                                      (Path(tmp) / "missing" / "debug" / "otalk", "file is missing")):
                    run.return_value.stdout = json.dumps({"reason": "compiler-artifact", "target": {"name": "otalk", "kind": ["bin"]},
                                                          "executable": str(path) if path else None})
                    with self.subTest(path=path), self.assertRaisesRegex(SystemExit, message):
                        module["main"]()
                exercise.assert_not_called()

    def test_cargo_profile_requires_a_build(self):
        with patch.object(sys, "argv", ["otalk", "--cargo-profile"]), patch("sys.stderr"), patch("subprocess.run") as run:
            with self.assertRaises(SystemExit) as refused:
                script("otalk")["main"]()
            self.assertEqual(refused.exception.code, 2)
            run.assert_not_called()

    def test_failed_jato_build_does_not_retry_with_cargo(self):
        module = script("otalk", TSESSION_PROFILE="debug")
        with patch.object(sys, "argv", ["otalk", "--build"]), patch("shutil.which", return_value="jato"), \
                patch("subprocess.run", side_effect=[Mock(returncode=0, stdout="old Jato"), subprocess.CalledProcessError(101, "jato")]) as run, \
                patch.object(module["Session"], "exercise") as exercise:
            with self.assertRaises(subprocess.CalledProcessError):
                module["main"]()
            self.assertEqual(run.call_count, 2)
            self.assertEqual(run.call_args.args[0][:3], ["jato", "dev", "build"])
            exercise.assert_not_called()

    def test_pilot_checks_art_before_an_archive_is_requested(self):
        pilot = script("otalk-pilot")
        export = pilot["export_icons"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            catalog = root / pilot["ICON_NAMES"]
            catalog.parent.mkdir(parents=True)
            source = root / "data/icons/svg"
            source.mkdir(parents=True)
            (source / "calendar.svg").write_text("calendar")
            with patch.dict(export.__globals__, ROOT=root):
                catalog.write_text('icons!("calendar", "otalk-effects",);')
                with self.assertRaisesRegex(SystemExit, "otalk-train"):
                    export(root / "absent", {"otalk-train"})
                with self.assertRaisesRegex(SystemExit, "otalk-effects.svg"):
                    export(root / "missing", {"calendar"})
                (source / "otalk-effects.svg").symlink_to(source / "calendar.svg")
                with self.assertRaisesRegex(SystemExit, "following links"):
                    export(root / "link", {"calendar"})
                catalog.write_text('icons!("../../outside",);')
                with self.assertRaisesRegex(SystemExit, "icon names"):
                    export(root / "invalid", set())
                catalog.write_text('icons!("calendar",);')
                with self.assertRaisesRegex(SystemExit, "recolour.txt"):
                    export(root / "missing-theme", {"calendar"})

    def test_icon_sources_and_exports_reject_linked_directories(self):
        pilot = script("otalk-pilot")
        read = pilot["read_asset"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "outside").mkdir()
            (root / "outside/calendar.svg").write_text("not an Olo icon")
            (root / "svg").symlink_to(root / "outside")
            for path in ("svg/calendar.svg", "svg/missing.svg", "../calendar.svg", "/calendar.svg"):
                with self.subTest(path=path), self.assertRaises(SystemExit):
                    read(root, Path(path), optional=True)

            def linked_output(command, samples):
                (samples.parent / "icons").symlink_to(root / "outside")
                return []

            with self.assertRaisesRegex(SystemExit, "Symbolic link in pilot output"):
                pilot["export_samples"](root / "stage", linked_output)

    def test_archive_contains_the_binary_that_passed_the_offline_test(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp)
            binary = target / "release/otalk"
            binary.parent.mkdir()
            archive = target / "pilot.tar.gz"
            for name in ("olo-activity", "olo-screenshot"):
                (binary.parent / name).write_bytes(name.encode())
                (binary.parent / name).chmod(0o700)
            trace = target / "offline.jsonl"
            # Replace the build output at the end of the probe, as a concurrent
            # build can. The bundle must still contain the tested executable.
            binary.write_text(f'''#!/usr/bin/python3
import json, os, shutil, sys
from pathlib import Path
args = sys.argv[3:] if sys.argv[1] == "--profile" else sys.argv[1:]
assert Path(os.environ["HOME"]) == Path.cwd()
assert Path(os.environ["XDG_RUNTIME_DIR"]) == Path.cwd()
assert os.environ["OLO_POOL_PORT"] == "0"
assert not {{"WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DBUS_SESSION_BUS_ADDRESS"}} & os.environ.keys()
if args[0] in ("demo", "access", "probe"):
    assert sys.argv[1] == "--profile"
    folder = Path(sys.argv[2]).relative_to(Path.cwd())
    with Path({str(trace)!r}).open("a") as output:
        print(json.dumps([str(folder), *args]), file=output)
if args[0] == "samples":
    dest = Path(args[1])
    dest.mkdir()
    (dest / "source").write_text("tested")
    source = Path({str(DEV.parents[1] / "data/otalk/apps")!r})
    shutil.copytree(source.parent / "layers", dest / "layers")
    packages = []
    for app in sorted(source.glob("*/manifest.json")):
        folder = dest / "apps" / app.parent.name
        shutil.copytree(app.parent, folder)
        manifest = folder / "manifest.json"
        fields = dict(dependencies={{}}, access=[], assets=[], features=[])
        fields.update(json.loads(manifest.read_text()))
        manifest.write_text(json.dumps(fields))
        files = [str(p.relative_to(folder)) for p in folder.rglob("*") if p.is_file()]
        packages.append(dict(id=fields["id"], files=files))
    print(json.dumps(packages))
elif args[0] in ("init", "demo"):
    ids = ["hours", "billing", "notebook"] if args[0] == "init" else [args[1]]
    print(json.dumps(dict(installed=[dict(id=name) for name in ids])))
elif args[0] == "access":
    print(json.dumps(dict(requests=[])))
elif args[0] in ("layer", "check"):
    assert args[1] == "sam"
    print(json.dumps(True))
elif sys.argv[1] == "version":
    print(json.dumps(dict.fromkeys("host language kit package database window client worker data sharing".split(), 1)))
elif sys.argv[1] == "guide":
    print(json.dumps(dict(version=1, request="in", response="out")) if sys.argv[2] == "api" else "Test language")
else:
    assert args[0] == "probe"
    if sys.argv[-1] == "--safe":
        Path({str(binary)!r}).write_text("#!/usr/bin/python3\\n")
    print(json.dumps({{"controls": 3, "safe": True}}))
''')
            binary.chmod(0o700)
            tested = binary.read_bytes()
            pilot = script("otalk-pilot", CARGO_TARGET_DIR=tmp)
            handoffs = ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DBUS_SESSION_BUS_ADDRESS")
            with patch.dict(os.environ, dict.fromkeys(handoffs, "inherited")), \
                    patch.dict(pilot["main"].__globals__, audit=Mock()), \
                    patch.object(sys, "argv", ["otalk-pilot", "--archive", str(archive), "--desktop-dir", str(binary.parent)]):
                pilot["main"]()
            self.assertNotEqual(tested, binary.read_bytes())
            calls = [json.loads(line) for line in trace.read_text().splitlines()]
            for demo in pilot["DEMOS"]:
                self.assertEqual([call for call in calls if call[2] == demo], [
                    [demo, "demo", demo, "--no-open"],
                    [demo, "access", demo],
                    [demo, "probe", demo],
                ])
            with tarfile.open(archive) as files:
                self.assertEqual(files.extractfile("otalk/bin/otalk").read(), tested)
                self.assertEqual(files.extractfile("otalk/share/olo/otalk/source").read(), b"tested")
                digest = json.load(files.extractfile("otalk/contents.json"))["sha256"]
                self.assertIn("RELEASE-NOTES.md", digest)
                self.assertIn("share/olo/otalk/apps/rex/app.otalk", digest)
                self.assertIn("share/olo/otalk/layers/sam-trails.otalk", digest)
                for name in ("olo-activity", "olo-screenshot"):
                    self.assertEqual(files.extractfile("otalk/bin/" + name).read(), name.encode())
                    self.assertEqual(files.getmember("otalk/bin/" + name).mode, 0o755)
                self.assertIn("skills/otalk/SKILL.md", digest)
                names = set(pilot["icon_names"]())
                self.assertTrue({"calculator", "otalk-clatter", "otalk-effects", "otalk-fieldbook", "otalk-pantry",
                                 "otalk-train", "otalk-upkeep", "music", "todo-done"} <= names)
                data = DEV.parents[1] / "data"
                art = {data / "icons/svg" / f"{name}.svg" for name in names}
                for theme in ("amiga", "aqua", "beos", "flat", "platinum"):
                    folder = data / "themes" / theme / "icons"
                    art.add(folder / "recolour.txt")
                    art.update(p for p in (folder / "svg").glob("*.svg") if p.stem in names)
                expected = {"share/olo/" + str(p.relative_to(data)): p for p in art}
                self.assertEqual(set(expected), {p for p in digest if p.startswith(("share/olo/icons/", "share/olo/themes/"))})
                for path, source in expected.items():
                    self.assertEqual(files.extractfile("otalk/" + path).read(), source.read_bytes(), path)
                self.assertIn("share/olo/words/de.txt", digest)
                for demo in pilot["DEMOS"]:
                    for path in ("manifest.json", "app.otalk", "checks.otalk", "spec.md", "catalogs/en.json", "catalogs/de.json"):
                        self.assertIn(f"share/olo/otalk/apps/{demo}/{path}", digest)
                for module in ("pantry/recipes.otalk", "fieldbook/survey.otalk", "upkeep/jobs.otalk"):
                    self.assertIn(f"share/olo/otalk/apps/{module}", digest)
                for path in ("packages.json", "formats.json", "client.json", "language.md"):
                    self.assertIn("share/olo/otalk/" + path, digest)
                for name, expected in digest.items():
                    data = files.extractfile("otalk/" + name).read()
                    self.assertEqual(hashlib.sha256(data).hexdigest(), expected, name)

    def test_hidden_then_presented_is_a_successful_frame(self):
        cost = script("otalk-cost")
        path = Mock()
        path.read_text.side_effect = [json.dumps({"revision": rev, "status": state}) for rev, state in
                                      [("old", "presented"), ("new", "submitted"), ("new", "hidden"), ("new", "presented")]]
        self.assertEqual(cost["presentation"](path, "new")["status"], "presented")

    def test_waiting_for_a_tile_does_not_start_another_paint(self):
        layouts = script("otalk-layouts")["Layouts"]
        driver = layouts.__new__(layouts)
        driver.place = lambda _: ("frame", {"width": 1200})
        review = dict(width=1190, height=710, scale=1, dark=False, findings=[])
        calls = []

        def menu(**request):
            calls.append(request)
            if request == {"review": True}:
                return [dict(review, surface=1), dict(review, surface=2)]
            # A busy display acknowledges a picture on the second query.
            # Asking for another review would start a different drawing.
            return {"ready": calls[-2] == request}

        def wait_for(_, ready, seconds):
            waiting = dict(surface=1, frame={"width": 1200}, content=review)
            self.assertFalse(ready(waiting, [dict(role="Image", busy=True)]))
            self.assertFalse(calls)
            for turn in range(8):
                window = dict(surface=1 if turn == 0 else 2, frame={"width": 1200}, content=review)
                nodes = [dict(name="Start" if turn < 2 else "Resume")]
                if ready(window, nodes):
                    return window, nodes
            self.fail("Each retry started another drawing.")

        driver.menu = menu
        driver.wait_for = wait_for
        window, nodes = driver.settled("zoomed", "light", 1)
        self.assertEqual(window["surface"], 2)
        self.assertEqual(nodes[0]["name"], "Resume")
        self.assertEqual(driver.review["surface"], 2)
        self.assertEqual(calls, [
            {"review": True}, {"window_picture": 1},
            {"review": True}, {"window_picture": 2},
            {"review": True}, {"window_picture": 2}, {"window_picture": 2},
            {"review": True}, {"window_picture": 2}, {"window_picture": 2},
        ])

    def test_picture_waits_for_the_requested_surface_scale_and_look(self):
        from PIL import Image
        from struct import pack

        with tempfile.TemporaryDirectory() as tmp:
            session = script("otalk")["Session"](Path(tmp), Path(tmp))
            session.failures = []
            window = {"title": "Hours", "surface": 14}
            review = dict(window, dark=True, scale=1.5, width=660, height=648, findings=[])
            replies = iter([[dict(review, **wrong)] for wrong in
                            ({"surface": 15}, {"scale": 1}, {"dark": False}, {"resizing": True}, {}, {}, {})])
            reports = iter(["Other (660×648 at 1.5×): 0 findings"] + ["Hours (660×648 at 1.5×): 0 findings"] * 2)
            events = []

            def menu(**request):
                if request.get("review"):
                    events.append("review")
                    return next(replies)
                self.assertEqual(request, {"window_picture": 14})
                events.append("picture")
                return {"ready": events.count("picture") == 2}

            def kit(op, *_):
                if op == "review":
                    return next(reports)
                events.append(op)

            pixels = bytes(range(24))

            def ipc(op, *, path, format, as_shown):
                self.assertEqual((op, format, as_shown), ("screenshot", "rgba", False))
                events.append(op)
                Path(path).write_bytes(pack("<II", 3, 2) + pixels)

            session.kit, session.menu, session.ipc = kit, menu, ipc
            with patch("time.sleep"):
                session.capture("dark-1.5", window, [], 1.5, True)
            self.assertEqual(events, ["review"] * 6 + ["picture", "picture", "screenshot"])
            with Image.open(Path(tmp) / "dark-1.5.png") as image:
                self.assertEqual(image.size, (3, 2))
                self.assertEqual(image.tobytes(), pixels)
            self.assertFalse(list(Path(tmp).rglob("*.rgba")))
            self.assertEqual(json.loads((Path(tmp) / "dark-1.5.review.json").read_text()), review)

    def test_refresh_requires_the_output_to_report_120_hz(self):
        refresh = script("otalk-cost")["refresh"]
        session = Mock()
        session.kit.return_value = "{'type': 'error'}"
        session.ipc.return_value = {"outputs": [{"name": "test", "current_mode": {"refresh": 60_000}}]}
        with self.assertRaises(RuntimeError):
            refresh(session, 120)
        session.ipc.return_value["outputs"][0]["current_mode"]["refresh"] = 120_000
        self.assertEqual(refresh(session, 120), {"test": 120_000})

    def test_each_edit_has_first_and_last_latency_and_requires_typing_before_the_first_frame(self):
        cost = script("otalk-cost")
        response = {"times": {"compile_us": 5}, "receipt": {"revision": "new"}}
        edits, rows = [], []
        for i, (first, second, keys) in enumerate(((500, 600, [101]), (120, 260, [110]), (450, 130, [120]),
                                                   (770, 780, [99, 775]), (700, 800, []), (300, None, [101]))):
            marks = [{"window": j, "revision": "new", "status": "presented" if t else "timeout", "presented_us": t}
                     for j, t in enumerate((first, second), 1)]
            edit, samples = cost["classify"](i, response, 100, marks, keys, True)
            edits.append(edit)
            rows.extend(samples)
        self.assertEqual([e["status"] for e in edits], ["measured"] * 3 + ["no_overlap", "no_overlap", "incomplete"])
        summary = cost["latencies"](edits, rows)
        self.assertEqual(summary["first_layer_us"], 400)
        self.assertEqual(summary["first_layer_latest_us"], 500)
        self.assertEqual(summary["earliest"], {"samples": 2, "p50_us": 20, "p95_us": 30})
        self.assertEqual(summary["latest"], {"samples": 2, "p50_us": 160, "p95_us": 350})
        self.assertEqual([summary["per_window"][w]["p95_us"] for w in ("1", "2")], [350, 160])
        self.assertEqual(summary["typing_attempts_without_overlap"], 2)
        self.assertEqual(summary["missing_presentations"], 1)
        self.assertEqual(summary["measured_presentations"], 4)
        self.assertIsNone(cost["percentiles"]([])["p95_us"])

    def test_stage_timings_follow_the_window_that_presented_each_edit(self):
        stages = script("otalk-cost")["stages"]
        rows = []
        for edit, pair in enumerate([[(10, 20), (15, 45)], [(10, 50), (20, 25)]], start=1):
            for window, (submitted, presented) in enumerate(pair, start=1):
                rows.append(dict(window=window, edit_status="measured", index=edit,
                                 submitted_us=submitted, presented_us=presented, save_overlap_us=3))
        rows.append(dict(window=2, edit_status="incomplete", index=3, submitted_us=1))
        result = stages(rows)
        self.assertEqual(result["earliest"]["submitted_to_presented_us"], dict(samples=2, p50_us=5, p95_us=10))
        self.assertEqual(result["latest"]["submitted_to_presented_us"], dict(samples=2, p50_us=30, p95_us=40))
        self.assertEqual(result["earliest"]["save_overlap_us"]["samples"], 2)
        rows[1]["submitted_us"] = 60
        with self.assertRaisesRegex(RuntimeError, "presented before submitted"):
            stages(rows)

    def test_fresh_profiles_keep_first_layers_separate_and_reject_missing_samples(self):
        cost = script("otalk-cost")
        profiles = []
        args = Mock(profiles=2, edits=2, windows=2, typing=True, series="novel", watch=False)

        def record(session, config, raw):
            self.assertEqual(raw, "One pinned layer")
            self.assertFalse(session.profile.exists())
            profiles.append(session.profile)
            edits = [dict(earliest_us=t, latest_us=t+1, status="measured") for t in (100*len(profiles), 20, 35)]
            return dict(startup_us=400), edits, [None] * 6

        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            out = Path(folder)
            with patch.dict(cost["repeat"].__globals__, record=record), patch.object(Path, "read_text", side_effect=["One pinned layer"]) as read:
                cost["repeat"](args, out)
            read.assert_called_once()
            self.assertEqual(len(set(profiles)), 2)
            self.assertFalse(any(p.parent.exists() for p in profiles))
            summary = json.loads((out / "summary.json").read_text())
            self.assertEqual(summary["first_layer"]["latest"], dict(samples=2, p50_us=101, p95_us=201))
            self.assertEqual(summary["subsequent_edits"]["earliest"], dict(samples=4, p50_us=20, p95_us=35))
            retry = out / "other"
            retry.mkdir()
            with patch.dict(cost["repeat"].__globals__, record=lambda *_: ({}, [], [])):
                with self.assertRaisesRegex(RuntimeError, "Incomplete"):
                    cost["repeat"](args, retry)
            self.assertFalse((retry / "summary.json").exists())

    def test_two_windows_in_one_compositor_frame_retain_both_stage_traces(self):
        stages = script("otalk-cost")["stages"]
        rows = [dict(window=w, edit_status="measured", index=1,
                     submitted_us=t, presented_us=30) for w, t in [(1, 10), (2, 25)]]
        for order in (rows, rows[::-1]):
            result = stages(order)
            self.assertEqual(result["earliest"]["submitted_to_presented_us"]["p50_us"], 20)
            self.assertEqual(result["latest"]["submitted_to_presented_us"]["p50_us"], 5)
        rows[1]["submitted_us"] = 34
        with self.assertRaisesRegex(RuntimeError, "Window 2 reported"):
            stages(rows)

    def test_missing_layout_samples_stay_out_of_stage_percentiles(self):
        stages = script("otalk-cost")["stages"]
        rows = [dict(window=1, edit_status="measured", index=i, presented_us=20, layout_paint_us=t)
                for i, t in enumerate([None, 7, 0], start=1)]
        self.assertEqual(stages(rows)["earliest"]["layout_paint_us"], dict(samples=2, p50_us=0, p95_us=7))

    def test_watch_measurement_requires_a_new_revision_of_the_same_app(self):
        cost = script("otalk-cost")
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder, patch("subprocess.Popen") as spawn:
            root = Path(folder)
            session = Mock(profile=root / "profile", env={})
            destination = session.profile / "hours/layers/weekly-totals.otalk"
            destination.parent.mkdir(parents=True)
            edit = root / "layer"
            reader, writer = os.pipe()
            child = spawn.return_value
            child.stdout = os.fdopen(reader, "rb")
            watcher = cost["Watcher"](session)
            try:
                self.assertEqual(spawn.call_args.args[0][-4:], ["watch", "hours", "--apply", "--timings"])
                times = {"compile_us": 23, "check_us": 65, "save_overlap_us": 14, "activation_us": 82}
                receipt = {"id": "hours", "previous": "base", "revision": "next"}
                with os.fdopen(writer, "w") as stream:
                    for message in [{"active": "base", "changed": False}] * 2 + [
                        {"receipt": receipt},
                        {"receipt": receipt, "times": dict(times, save_overlap_us=66)},
                        {"receipt": receipt, "times": times},
                        {"receipt": dict(receipt, revision="stale"), "times": times},
                        {"receipt": dict(receipt, previous="next"), "times": times},
                        {"receipt": dict(receipt, id="other", previous="next"), "times": times},
                        {"receipt": dict(receipt, previous="next", revision="another"), "times": dict(times, check_us=True)},
                        {"ok": False, "error": "Check failed"},
                    ]:
                        print(json.dumps(message), file=stream)
                watcher.ready("base")
                for _ in range(2):
                    edit.write_text("Missing or impossible timings")
                    with self.assertRaisesRegex(RuntimeError, "timings"):
                        watcher.save(edit)
                edit.write_text("New behavior")
                typed = Mock()
                start, reply = watcher.save(edit, typed)
                self.assertEqual(reply, {"receipt": receipt, "times": times})
                typed.assert_called_once()
                self.assertFalse(edit.exists())
                self.assertEqual(destination.read_text(), "New behavior")
                for error in ["stale", "stale", "unrelated", "timings", "Check failed", "Watcher stopped"]:
                    edit.write_text("Another edit")
                    with self.assertRaisesRegex(RuntimeError, error):
                        watcher.save(edit)
            finally:
                watcher.close()
            child.terminate.assert_called_once()
            child.wait.assert_called_once()
            self.assertTrue(child.stdout.closed)

    def test_a_collapsed_list_is_a_failure_even_if_no_rows_were_drawn(self):
        check = script("otalk-layouts")["collapsed_collection_errors"]
        stops = dict(role="List", name="Stops", width=180, height=120)
        jobs = dict(role="Table", name="Jobs", width=120, height=0)
        failures = list(check([dict(stops, width=0), jobs]))
        self.assertEqual(len(failures), 2)
        self.assertIn("Stops", failures[0])
        self.assertIn("Jobs", failures[1])
        self.assertFalse(list(check([stops, dict(stops, offscreen=True, width=0),
                                     dict(jobs, covered=True), dict(jobs, role="ColumnHeader")])))

    def test_hours_keeps_the_selected_entry_visible_beside_and_above_the_editor(self):
        check = script("otalk-layouts")["check_controls"]
        log = dict(role="List", name="Entries", x=16, y=128, width=300, height=138)
        other = dict(role="ListItem", x=20, y=140, width=272, height=24, name="Wed 09:00 Atlas")
        row = dict(other, y=234, selected=True, name="Thu 09:00 Ferry")

        def findings(width, item):
            errors = check("hours", [log, other, item], dict(width=width, height=560), lambda name: name)
            return [error for error in errors if "Ferry" in error]

        for width in (360, 480, 720, 840):
            self.assertFalse(findings(width, row))
            self.assertTrue(findings(width, dict(row, y=246, height=18)))
            self.assertTrue(findings(width, dict(row, y=343, offscreen=True)))
            self.assertTrue(findings(width, dict(row, selected=False)))

    def test_timed_changes_check_the_threshold_and_project_order_in_both_windows(self):
        verify = script("otalk-cost")["verify_behavior"]
        nodes = [{"name": "Week total", "value": "6 h 45"}, {"name": "Ferry total", "value": "3 h 15"},
                 {"name": "Atlas total", "value": "3 h 30"}, {"value": "3 over 75 min"}]
        trees = [dict(surface=n, title="Hours", nodes=list(nodes)) for n in (1, 2)]
        verify(trees, 2, "novel", 15)
        with self.assertRaisesRegex(RuntimeError, "Missing or duplicate"):
            verify(trees[:1] * 2, 2, "novel", 15)
        with self.assertRaisesRegex(RuntimeError, "project order"):
            verify(trees, 2, "alternating", 16)
        trees[1]["nodes"].pop()
        with self.assertRaisesRegex(RuntimeError, "75 min"):
            verify(trees, 2, "novel", 15)
        verify(trees, 2, "alternating", 15)

    def test_reload_waits_for_a_new_server_and_a_reconnected_window(self):
        module = script("otalk")
        with tempfile.TemporaryDirectory() as tmp:
            session = module["Session"](Path(tmp), Path(tmp))
            session.server_pid = Mock(side_effect=[42, 42, None, 43, 43, 43])
            session.inspect = Mock(side_effect=[ConnectionResetError(), ({"id": 1}, ["restored"]), ({"id": 1}, ["visible"])])
            log = Path(tmp) / "desks/pilot/app_server.log"
            log.parent.mkdir(parents=True)
            log.write_text("")
            session.kit = Mock(side_effect=lambda _: log.write_text("the veil fades\n"))
            with patch("time.sleep") as sleep:
                _, nodes = session.reload(lambda tree: len(tree) == 1)
            sleep.assert_called_with(0.5)
        self.assertEqual(nodes, ["visible"])
        self.assertEqual(session.server_pid.call_count, 6)
        self.assertEqual(session.inspect.call_count, 3)

    def test_the_input_target_belongs_to_the_focused_window(self):
        module = script("otalk")
        with tempfile.TemporaryDirectory() as tmp:
            scratch = Path(tmp)
            session = module["Session"](scratch, scratch)
            session.pid = 120
            path = scratch / "run/olo-test.sock"
            desktop = scratch / "desks/pilot/env.json"
            desktop.parent.mkdir(parents=True)
            desktop.write_text(json.dumps({"OLO_SOCKET": str(path)}))
            size = {"width": 512, "height": 700}
            windows = [{"pid": 120, "title": "Hours", "surface": i, "focused": i == 2, "content": size} for i in (1, 2)]
            trees = [dict(size, title="Hours", surface=i, nodes=[{"name": f"note-{i}"}]) for i in (1, 2)]
            with patch("socket.socket") as socket:
                connection = socket.return_value.__enter__.return_value
                reply = connection.makefile.return_value.__enter__.return_value
                reply.readline.side_effect = [json.dumps({"windows": windows}), json.dumps(trees)]
                window, nodes = session.inspect()
                self.assertEqual(window["surface"], 2)
                self.assertEqual(nodes[0]["name"], "note-2")
                desktop.write_text(json.dumps({"OLO_SOCKET": str(scratch / "outside.sock")}))
                with self.assertRaises(RuntimeError):
                    session.windows()
                self.assertEqual(connection.connect.call_count, 2)

    def test_night_uses_dark_with_the_night_light_on(self):
        with tempfile.TemporaryDirectory() as tmp:
            session = script("otalk")["Session"](Path(tmp), Path(tmp))
            settings = {"appearance": {"night_light": {}}}

            def ipc(op, **args):
                if op == "set_settings":
                    appearance = args["settings"]["appearance"]
                    appearance["effective_theme"] = appearance["theme"]
                    appearance["night_light_active"] = appearance["night_light"]["mode"] == "on"
                return {"settings": settings}

            session.ipc = ipc
            self.assertEqual(session.appearance("night"), {"theme": "dark", "night_light_active": True})
            self.assertEqual(session.appearance("dark"), {"theme": "dark", "night_light_active": False})
            self.assertEqual(session.appearance("light"), {"theme": "light", "night_light_active": False})

    def test_two_grouped_windows_are_separated_before_measuring(self):
        cost = script("otalk-cost")
        session = Mock()
        tabs = [{"id": 42, "app_id": "hours", "group": 9}, {"id": 43, "app_id": "hours", "group": 9}]
        visible = [{"id": 42, "app_id": "hours", "content": {"x": 20, "width": 50}},
                   {"id": 43, "app_id": "hours", "content": {"x": 80, "width": 50}}]
        # An IPC reply can arrive before the group and new frames appear in list_windows.
        session.windows.side_effect = [
            tabs, tabs, [dict(visible[0], settling=True), visible[1]], visible,
            [dict(visible[0], covered=True), visible[1]], visible,
        ]
        def ipc(op, **kwargs):
            if op == "arrange" and session.windows.call_count < 4:
                raise RuntimeError("windows 42 and 43 are tabs of one group")
        session.ipc.side_effect = ipc
        with patch("time.sleep"):
            cost["side_by_side"](session)
        ops = session.ipc.call_args_list
        self.assertEqual([op.args[0] for op in ops], ["group_app", "arrange"])
        self.assertEqual(ops[0].kwargs, {"app_id": "hours", "grouped": False})
        self.assertEqual(session.windows.call_count, 6)
        self.assertEqual([w["x"] for w in ops[-1].kwargs["windows"]], [0, 0.5])

    def test_two_windows_can_be_listed_before_automatic_grouping(self):
        cost = script("otalk-cost")
        session = Mock()
        pair = [{"id": i, "app_id": "hours", "content": {"x": i * 50, "width": 50}} for i in (1, 2)]
        session.windows.side_effect = [pair, [dict(w, group=77) for w in pair], pair, pair]
        with patch("time.sleep"):
            cost["side_by_side"](session)
        self.assertEqual([op.args[0] for op in session.ipc.call_args_list], ["group_app", "arrange"])
        self.assertEqual(session.windows.call_count, 4)

    def test_novel_edits_change_a_visible_threshold_and_returns_are_labelled(self):
        cost = script("otalk-cost")
        raw = (DEV.parents[1] / "data/otalk/layers/weekly-totals.otalk").read_text()
        novel = list(cost["changes"](raw, "novel", 25))
        self.assertEqual(novel[0], ("first", raw))
        self.assertEqual(len({text for _, text in novel}), 26)
        self.assertEqual({kind for kind, _ in novel[1:]}, {"novel"})
        self.assertIn("r.minutes > 5", novel[1][1])
        self.assertIn("over 125 min", novel[-1][1])
        self.assertIn(".reversed()", novel[1][1])
        self.assertNotIn(".reversed()", novel[2][1])
        alternating = list(cost["changes"](raw, "alternating", 5))
        self.assertEqual([kind for kind, _ in alternating], ["first", "novel"] + ["returning"] * 4)
        self.assertEqual(alternating[2][1], raw)
        self.assertEqual(alternating[1][1], alternating[3][1])
        edits = [{"index": i, "change": kind, "status": "measured", "earliest_us": i * 10, "latest_us": i * 20}
                 for i, (kind, _) in enumerate(alternating)]
        grouped = cost["latencies"](edits, [])["by_change"]
        self.assertEqual(grouped["novel"]["earliest"]["samples"], 1)
        self.assertEqual(grouped["returning"]["latest"]["samples"], 4)
        self.assertEqual(grouped["returning"]["latest"]["p95_us"], 100)

    def test_story_undoes_and_redoes_the_note_without_losing_focus(self):
        with tempfile.TemporaryDirectory() as tmp:
            session = script("otalk")["Session"](Path(tmp), Path(tmp))
            field = dict(name="Note", role="TextInput", focused=False, value="Review the tide chart",
                         x=0, y=0, width=150, height=30)
            window = {"surface": 9, "content": {"x": 10, "y": 10}}
            grouped = False
            days = {"Week total": "6 h 45", "Monday total": "2 h 00", "Tuesday total": "1 h 15",
                    "Wednesday total": "1 h 30", "Thursday total": "2 h 00"}
            projects = {"Week total": "6 h 45", "Atlas total": "3 h 30", "Ferry total": "3 h 15"}

            def wait(predicate):
                totals = projects if grouped else days
                nodes = [field.copy(), *({"name": key, "value": value} for key, value in totals.items())]
                self.assertTrue(predicate(nodes), nodes)
                return window, nodes

            def kit(op, *args):
                if op == "click":
                    field["focused"] = True
                if op == "type":
                    field["value"] += args[0]

            def client(_, data):
                nonlocal grouped
                req = json.loads(data)
                op = req["op"]
                grouped = op in ("apply", "redo")
                result = {}
                if op == "batch":
                    failure = dict(req["expect"][0], status="failed")
                    result = {"valid": True, "draft": "draft", "before": {"evidence": [failure]}}
                if op == "preview":
                    for side, totals in (("before", days), ("after", projects)):
                        controls = [{"props": {"name": k, "content": v}, "children": []} for k, v in totals.items()]
                        result[side] = {"view": {"nodes": controls}, "effects": []}
                return {"ok": True, "revision": op, "result": result}

            removed = []

            def menu(invoke_in):
                self.assertEqual(invoke_in["surface"], 9)
                self.assertTrue(grouped)
                if invoke_in["command"] == "undo":
                    removed.append(field["value"][-1])
                    field["value"] = field["value"][:-1]
                else:
                    field["value"] += removed.pop()
                return {"ok": True}

            session.wait, session.kit, session.cli, session.menu = wait, kit, client, menu
            session.capture = Mock()
            restored = session.story()
            nodes = wait(restored)[1]
            self.assertEqual(nodes[0]["value"], "Review the tide chart, pier 3")
            nodes[0]["focused"] = False
            self.assertFalse(restored(nodes))
            self.assertEqual([call.args[0] for call in session.capture.call_args_list],
                             ["before", "applied", "text-undo", "text-redo", "undone"])

    def test_typing_during_the_switch_must_survive(self):
        cost = script("otalk-cost")
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "measure"
            exe.write_text("""#!/usr/bin/python3
import sys, time
from pathlib import Path
assert sys.argv[3:5] == ["measure", "hours"]
for _ in range(200):
    if Path(sys.argv[2]).exists():
        break
    time.sleep(.01)
else:
    raise RuntimeError("No input arrived during the edit.")
print('{"receipt":{"revision":"new"}}')
""")
            exe.chmod(0o700)
            cost["dev"]["PROGRAM"] = exe
            session = Mock(profile=Path(tmp) / "keystroke", env={})
            field = {"name": "Note", "role": "TextInput", "focused": True, "value": "pier"}

            def wait(predicate):
                self.assertTrue(predicate([field]))
                return {}, [field]

            def type_key(op, events):
                self.assertEqual(op, "synthetic")
                self.assertEqual([e["pressed"] for e in events], [True, False])
                field["value"] = field["value"][:2] + "a" + field["value"][2:]
                session.profile.touch()

            session.wait.side_effect = wait
            session.ipc.side_effect = type_key
            start, response, keys = cost["measure"](session, "example.otalk", True)
            self.assertEqual(response["receipt"]["revision"], "new")
            self.assertGreaterEqual(keys[0], start)
            self.assertEqual(field["value"], "pi" + "a" * len(keys) + "er")
            self.assertFalse(session.wait.call_args.args[0]([dict(field, value="pier")]))

    def test_incomplete_frame_samples_and_stationary_scroll_are_rejected(self):
        measured = script("otalk-workload")["measured_frames"]
        first = {"scrolls": [[0, 0, 0, 220]]}
        with self.assertRaisesRegex(RuntimeError, "1200 of 1201"):
            measured("search", [{"frames": 1201, "marks": [first] * 1200}])
        with self.assertRaisesRegex(RuntimeError, "position"):
            measured("scroll", [{"frames": 2, "marks": [first, first]}])
        moved = {"scrolls": [[0, 15, 0, 220]]}
        pair = {"scrolls": first["scrolls"] + moved["scrolls"]}
        with self.assertRaisesRegex(RuntimeError, "position"):
            measured("scroll", [{"frames": 2, "marks": [pair, pair]}])
        with self.assertRaisesRegex(RuntimeError, "position"):
            measured("scroll", [{"frames": 1, "marks": [first]}, {"frames": 1, "marks": [moved]}])
        self.assertEqual(measured("scroll", [{"frames": 2, "marks": [first, moved]}]), [first, moved])

    def test_process_counts_include_worker_thread_switches(self):
        sample = script("otalk-cost")["sample_processes"]
        with tempfile.TemporaryDirectory() as tmp:
            proc = Path(tmp)
            (proc / "stat").write_text("10 (pilot) S " + "1 " * 24)
            for tid in (10, 11):
                task = proc / "task" / str(tid)
                task.mkdir(parents=True)
                (task / "children").write_text("")
                (task / "status").write_text(f"voluntary_ctxt_switches: {tid}\nnonvoluntary_ctxt_switches: 1\n")
            with patch.dict(sample.__globals__, Path=lambda p: proc):
                self.assertEqual(sample(10)[10]["switches"], 23)


if __name__ == "__main__":
    unittest.main()
