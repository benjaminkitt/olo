"""Check the off-line comparisons without a Rex server or a Mac project."""

import contextlib
import io
from pathlib import Path
import runpy
import unittest


CHECK = runpy.run_path(str(Path(__file__).resolve().parents[1] / "dev/otalk-rex-coverage"))


class MacReference(unittest.TestCase):
    def test_only_the_two_mac_app_release_settings_are_omitted_on_olo(self):
        verify = CHECK["olo_registration"]
        rules = ["client.update.set_channel", "client.update.set_automation"]
        self.assertEqual(verify(rules), [])
        for missing in [[], rules[:1], rules + ["client.update.accept"], rules + ["client.quick_terminal.toggle"]]:
            with self.subTest(missing=missing):
                self.assertTrue(verify(missing))

    def test_the_detail_inventory_keeps_every_behavior_and_its_source(self):
        rows = CHECK["read_list"]("details")
        check = CHECK["check_details"]
        check(rows)
        name = next(name for name, row in rows.items() if row["inferred"])
        with self.assertRaisesRegex(ValueError, "inventory changed"):
            check({key: row for key, row in rows.items() if key != name})
        for change in ({"behavior": "Different outcome"}, {"inferred": False}, {"lines": [1, 2]}):
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, "inventory changed"):
                check({**rows, name: {**rows[name], **change}})

    def test_a_closed_comparison_needs_an_observation_and_implementation(self):
        rows = CHECK["read_list"]("details")
        name = next(iter(rows))
        for missing in ("observed", "location"):
            record = {**rows[name], "remaining": "", missing: None}
            with self.subTest(missing=missing), self.assertRaisesRegex(ValueError, "Missing implementation"):
                CHECK["check_details"]({**rows, name: record})

    def test_descriptions_can_contain_code_and_shortcuts_have_an_order(self):
        rows = {"app.one": {"mac_keys": ["ctrl+a", "ctrl+b"]}}
        row = ('<tr><td><span id="action-one"></span>A <code>value</code></td>'
               '<td><code>app.one</code><span hidden><code>hint</code></span></td>'
               '<td><code>ctrl+a</code>, <code>ctrl+b</code></td></tr>')
        with contextlib.redirect_stdout(io.StringIO()):
            CHECK["compare_mac_page"](rows, "<table>" + row + "</table>")
        for page in (row + row, "", row.replace("app.one", "app.two"), row.replace("ctrl+b", "ctrl+a"),
                     row.replace("<code>app.one</code>", "")):
            with self.subTest(page=page), self.assertRaises(ValueError):
                CHECK["compare_mac_page"](rows, page)

    def test_an_empty_client_or_a_changed_binding_cannot_pass(self):
        rows = {"one": {"arguments": {"key": {"type": "string", "required": True}}, "remaining": "Compare."}}
        schema = dict(type="object", properties={"key": {"type": "string"}}, required=["key"], additionalProperties=False)
        declaration = dict(id="one", provider="editor", supported=True, aliases=[], args=schema)
        action = dict(name="one", kind="client", args=schema)
        report = dict(alternate=True, commands=[declaration], bridge=[], registration=[action])
        legacy = dict(workspace=["one"], bridge=[])
        effective = dict(actions=[], bindings=[dict(action="one", keys=["ctrl+n"], args={"key": "a"})])
        compare = CHECK["compare"]
        self.assertEqual(compare(rows, report, legacy, {"one": action}, effective), ([], []))
        self.assertTrue(compare(rows, report, legacy, {}, effective)[0])
        for args in ({}, {"unknown": "a"}, {"key": 3}, {"key": True}):
            with self.subTest(args=args):
                effective["bindings"][0]["args"] = args
                self.assertTrue(compare(rows, report, legacy, {"one": action}, effective)[0])

    def binding_problems(self, name, schema, args):
        action = dict(name=name, kind="client", args=schema)
        command = dict(id=name, provider=name, supported=True, aliases=[], args=schema)
        report = dict(alternate=True, commands=[command], bridge=[], registration=[action])
        binding = dict(action=name, keys=["ctrl+n"])
        if args is not Ellipsis:
            binding["args"] = args
        effective = dict(actions=[], bindings=[binding])
        problems, _ = CHECK["compare"]({}, report, dict(workspace=[name], bridge=[]), {name: action}, effective)
        return problems

    def test_only_missing_or_null_arguments_default_to_an_empty_object(self):
        for args in (Ellipsis, None, {}):
            self.assertEqual(self.binding_problems("client.sidebar.toggle", None, args), [])
        for bad in (False, 0, "", [], ["key"], "not an object"):
            with self.subTest(args=bad):
                self.assertTrue(self.binding_problems("client.sidebar.toggle", None, bad))

    def test_effective_binding_obeys_numeric_limits(self):
        for name, key, field, valid, invalid in (
                ("pane.arrange", "percent", dict(type="integer", minimum=1, maximum=99), (1, 99), (0, 100, 1.5, True)),
                ("pane.resize", "amount", dict(type="number", exclusiveMinimum=0), (0.1, 1), (0, -1, float("inf"), float("nan")))):
            schema = dict(type="object", properties={key: field}, additionalProperties=False)
            for value in valid:
                with self.subTest(name=name, value=value):
                    self.assertEqual(self.binding_problems(name, schema, {key: value}), [])
            for value in invalid:
                with self.subTest(name=name, value=value):
                    self.assertTrue(self.binding_problems(name, schema, {key: value}))

    def test_legacy_and_current_mode_names_must_agree(self):
        schema = dict(type="object", properties={k: {"type": "string"} for k in ("mode", "name")},
                      anyOf=[{"required": ["mode"]}, {"required": ["name"]}], additionalProperties=False)
        for args in ({"name": "layout"}, {"mode": "layout"}, {"name": "layout", "mode": "layout"}):
            self.assertEqual(self.binding_problems("client.mode.enter", schema, args), [])
        for args in ({}, {"mode": "layout", "name": "copy"}):
            self.assertTrue(self.binding_problems("client.mode.enter", schema, args))
