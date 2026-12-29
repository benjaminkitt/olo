"""Unit and CLI tests for tools/dev/github-watch using fake HTTP and gh stand-ins."""

import io
import json
import os
from pathlib import Path
import runpy
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


TOOL = Path(__file__).resolve().parents[1] / "dev" / "github-watch"
MOD = runpy.run_path(str(TOOL))


def make_pr(
    number,
    *,
    state="open",
    draft=False,
    merged_at=None,
    updated_at="2026-12-28T10:00:00Z",
    head_sha="aaaa111122223333",
    labels=(),
    title="Fix thing",
    user="alice",
):
    return {
        "number": number,
        "state": state,
        "draft": draft,
        "merged_at": merged_at,
        "updated_at": updated_at,
        "head": {"sha": head_sha},
        "labels": [{"name": name} for name in labels],
        "title": title,
        "user": {"login": user},
        "html_url": f"https://github.com/acme/demo/pull/{number}",
    }


def make_issue(
    number,
    *,
    state="open",
    updated_at="2026-12-28T10:00:00Z",
    comments=0,
    labels=(),
    title="Bug report",
    user="bob",
    is_pr=False,
    merged_at=None,
):
    item = {
        "number": number,
        "state": state,
        "updated_at": updated_at,
        "comments": comments,
        "labels": [{"name": name} for name in labels],
        "title": title,
        "user": {"login": user},
        "html_url": f"https://github.com/acme/demo/issues/{number}",
    }
    if is_pr:
        pr_meta = {"url": f"https://api.github.com/repos/acme/demo/pulls/{number}"}
        if merged_at is not None:
            pr_meta["merged_at"] = merged_at
        item["pull_request"] = pr_meta
    return item


class FakeApi:
    """In-memory GitHub REST stand-in with ETag, Link pagination, and error injection."""

    def __init__(self):
        self.routes = {}
        self.calls = []
        self.next_errors = []

    def set_pages(self, prefix, pages, *, etag='"e1"', poll_interval=None, use_repo_id_links=False):
        self.routes[prefix] = (etag, pages, poll_interval, use_repo_id_links)

    def set_single(self, endpoint, payload, *, status=200):
        self.routes[endpoint] = (None, (status, payload), None, False)

    def __call__(self, endpoint, *, etag=None, timeout=60):
        self.calls.append((endpoint, etag))
        HttpResponse = MOD["HttpResponse"]
        PollError = MOD["PollError"]
        if self.next_errors:
            raise self.next_errors.pop(0)
        if endpoint in self.routes and isinstance(self.routes[endpoint][1], tuple):
            status, payload = self.routes[endpoint][1]
            if status != 200:
                raise PollError(f"HTTP {status}", status=status, fatal=status in (401, 404))
            return HttpResponse(status=200, headers={}, body=json.dumps(payload))

        base = endpoint.split("&page=")[0]
        if base.startswith("repositories/42/"):
            base = "repos/acme/demo/" + base[len("repositories/42/") :]
        page = 1
        if "&page=" in endpoint:
            page = int(endpoint.split("&page=")[1].split("&")[0])
        if base not in self.routes:
            raise PollError(f"HTTP 404 for {endpoint}", status=404, fatal=True)
        cur_etag, pages, poll_interval, use_id = self.routes[base]
        headers = {}
        if poll_interval is not None:
            headers["x-poll-interval"] = str(poll_interval)
        if page == 1 and etag and cur_etag and etag == cur_etag:
            headers["etag"] = cur_etag
            return HttpResponse(status=304, headers=headers, body="")
        data = pages[page - 1]
        if page == 1 and cur_etag:
            headers["etag"] = cur_etag
        if page < len(pages):
            link_base = base.replace("repos/acme/demo/", "repositories/42/", 1) if use_id else base
            headers["link"] = f'<https://api.github.com/{link_base}&page={page + 1}>; rel="next"'
        return HttpResponse(status=200, headers=headers, body=json.dumps(data))


class TestGithubWatchUnit(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def test_remote_repo_and_duration_validation(self):
        parse_remote = MOD["parse_github_remote"]
        self.assertEqual(parse_remote("git@github.com:acme/demo.git\n"), "acme/demo")
        self.assertEqual(parse_remote("https://github.com/acme/demo.git/"), "acme/demo")
        self.assertEqual(parse_remote("https://token@github.com/acme/demo.git"), "acme/demo")
        self.assertEqual(parse_remote("ssh://git@ssh.github.com:443/acme/demo.git"), "acme/demo")
        self.assertEqual(parse_remote("git://github.com/acme/demo"), "acme/demo")
        self.assertIsNone(parse_remote("https://example.org/acme/demo.git"))

        redact = MOD["redact_remote"]
        self.assertNotIn("secret", redact("https://user:secret@example.org/acme/demo.git"))
        self.assertNotIn("secret", redact("https://user:secret@example.org:badport/acme/demo.git"))

        validate_repo = MOD["validate_repo"]
        self.assertEqual(validate_repo("acme/demo"), "acme/demo")
        self.assertEqual(validate_repo("acme/.github"), "acme/.github")
        for bad in ("../..", "acme/..", "./demo", "acme/demo\n", " acme/demo", "-flag/repo", "acme/-flag", "acme/demo/extra"):
            with self.assertRaises(MOD["WatchError"]):
                validate_repo(bad)

        parse_duration = MOD["parse_duration"]
        self.assertEqual(parse_duration("180"), 180.0)
        self.assertEqual(parse_duration("3m"), 180.0)
        self.assertEqual(parse_duration("2h"), 7200.0)
        self.assertEqual(parse_duration("1d"), 86400.0)
        for bad in ("0s", "abc", "9" * 400):
            with self.assertRaises(ValueError):
                parse_duration(bad)

    def test_parse_http_response_handles_lf_body_crlf_duplicate_headers_and_proxy(self):
        parse_http = MOD["parse_http_response"]
        # LF-delimited headers whose body contains literal CRLF-CRLF must split at headers, not inside body.
        raw_lf = 'HTTP/2.0 200 OK\nEtag: "a"\nLink: <x>; rel="prev"\nLink: <y>; rel="next"\n\nline1\r\n\r\nline2'
        r = parse_http(raw_lf)
        self.assertEqual(r.status, 200)
        self.assertEqual(r.headers["etag"], '"a"')
        self.assertIn('rel="prev"', r.headers["link"])
        self.assertIn('rel="next"', r.headers["link"])
        self.assertEqual(r.body, "line1\r\n\r\nline2")

        raw_proxy = (
            "HTTP/1.1 200 Connection established\r\n\r\n"
            "HTTP/2.0 304 Not Modified\r\n"
            'Etag: W/"weak1"\r\n\r\n'
        )
        r2 = parse_http(raw_proxy)
        self.assertEqual(r2.status, 304)
        self.assertEqual(r2.headers["etag"], 'W/"weak1"')

    def test_parse_next_link_blocks_injection_ssrf_traversal_and_cross_repo(self):
        parse_next = MOD["parse_next_link"]
        self.assertEqual(
            parse_next('<https://api.github.com/repos/acme/demo/pulls?page=2>; rel="next"', "acme/demo", "pulls"),
            "repos/acme/demo/pulls?page=2",
        )
        self.assertEqual(
            parse_next('<https://api.github.com/repositories/12345/pulls?page=2>; rel="next"', "acme/demo", "pulls"),
            "repositories/12345/pulls?page=2",
        )
        for bad in (
            '<https://evil.example/repos/acme/demo/pulls?page=2>; rel="next"',
            '<http://api.github.com/repos/acme/demo/pulls?page=2>; rel="next"',
            '<https://api.github.com:8443/repos/acme/demo/pulls?page=2>; rel="next"',
            '<https://api.github.com:abc/repos/acme/demo/pulls?page=2>; rel="next"',
            '<https://user@api.github.com/repos/acme/demo/pulls?page=2>; rel="next"',
            '<https://api.github.com/-F@secret>; rel="next"',
            '<https://api.github.com/https://evil.example/x>; rel="next"',
            '<https://api.github.com/repos/acme/demo/pulls/../issues?page=2>; rel="next"',
            '<https://api.github.com/repos/{owner}/{repo}/pulls?page=2>; rel="next"',
            '<https://api.github.com/repos/other/repo/pulls?page=2>; rel="next"',
            '<https://api.github.com/repos/acme/demo/issues?page=2>; rel="next"',
        ):
            self.assertIsNone(parse_next(bad, "acme/demo", "pulls"), bad)

    def test_clean_text_strips_escapes_bidi_tags_and_enforces_max_len(self):
        clean = MOD["clean_text"]
        dirty = "Fix \x1b[31mred\x1b[0m\nline\u202eoverride\u061c\U000e0041\x07"
        self.assertEqual(clean(dirty), "Fix red line override")
        truncated = clean("a" * 50, max_len=20)
        self.assertLessEqual(len(truncated), 20)
        self.assertTrue(truncated.endswith("..."))

    def test_compute_retry_after_handles_int_http_date_cap_and_ratelimit_reset(self):
        retry = MOD["compute_retry_after"]
        self.assertEqual(retry({"retry-after": "45"}, now=1000.0), 45.0)
        self.assertEqual(retry({"retry-after": "99999"}, now=1000.0), 3600.0)
        self.assertEqual(retry({"retry-after": "Mon, 28 Dec 2026 12:01:00 GMT"}, now=1798459200.0), 60.0)
        self.assertEqual(retry({"x-ratelimit-remaining": "0", "x-ratelimit-reset": "1050"}, now=1000.0), 52.0)
        self.assertIsNone(retry({"x-ratelimit-remaining": "10", "x-ratelimit-reset": "1050"}, now=1000.0))

    def test_default_state_path_avoids_repo_name_collisions(self):
        with patch.dict(os.environ, {"TMPDIR": str(self.root)}, clear=False):
            p1 = MOD["default_state_path"]("foo-bar/baz")
            p2 = MOD["default_state_path"]("foo/bar-baz")
            self.assertNotEqual(p1, p2)
            self.assertIn(str(os.getuid()), p1.parent.name)

    def test_save_state_preserves_user_dir_mode_and_refuses_symlinks(self):
        user_dir = self.root / "shared"
        user_dir.mkdir(mode=0o755)
        os.chmod(user_dir, 0o755)
        state_file = user_dir / "watch.json"
        MOD["save_state"](state_file, {"version": 1, "repo": "acme/demo", "prs": {}, "issues": {}})
        # Must NOT strip permissions on a user-supplied existing directory.
        self.assertEqual(stat.S_IMODE(user_dir.stat().st_mode), 0o755)
        self.assertEqual(stat.S_IMODE(state_file.stat().st_mode), 0o600)

        # Symlink target must be refused for both load and save.
        link = user_dir / "link.json"
        link.symlink_to(state_file)
        with self.assertRaises(MOD["WatchError"]):
            MOD["load_state"](link, "acme/demo")
        with self.assertRaises(MOD["WatchError"]):
            MOD["save_state"](link, {"version": 1, "repo": "acme/demo"})

        # Corrupt and wrong-repo state files raise WatchError cleanly.
        bad_json = user_dir / "bad.json"
        bad_json.write_text("{broken")
        with self.assertRaises(MOD["WatchError"]):
            MOD["load_state"](bad_json, "acme/demo")
        bad_schema = user_dir / "schema.json"
        bad_schema.write_text(json.dumps({"repo": "acme/demo", "prs": []}))
        with self.assertRaises(MOD["WatchError"]):
            MOD["load_state"](bad_schema, "acme/demo")
        bad_ts = user_dir / "bad_ts.json"
        bad_ts.write_text(json.dumps({"repo": "acme/demo", "newest_updated": {"pulls": 123}}))
        with self.assertRaises(MOD["WatchError"]):
            MOD["load_state"](bad_ts, "acme/demo")
        with self.assertRaises(MOD["WatchError"]):
            MOD["load_state"](state_file, "other/repo")
        # Repo matching is case-insensitive, matching default_state_path and GitHub.
        loaded_ci = MOD["load_state"](state_file, "Acme/Demo")
        self.assertEqual(loaded_ci["repo"], "acme/demo")

    def test_mixed_200_304_merge_no_timestamp_regression_and_pr_merge_via_issues(self):
        api = FakeApi()
        pulls_ep = "repos/acme/demo/pulls?state=all&per_page=100&sort=updated&direction=desc"
        issues_ep = "repos/acme/demo/issues?state=all&per_page=100&sort=updated&direction=desc"
        api.set_pages(pulls_ep, [[make_pr(10, labels=("a",), title="Fix thing", updated_at="2026-12-28T10:00:00Z")]], etag='"p1"')
        api.set_pages(issues_ep, [[make_issue(10, comments=0, labels=("a",), title="Fix thing", is_pr=True, updated_at="2026-12-28T10:00:00Z")]], etag='"i1"')
        old = MOD["seed_state"]("acme/demo", request_fn=api)

        # /pulls returns 304 while /issues reports PR #10 merged + commented + relabeled + retitled.
        api.set_pages(
            issues_ep,
            [[make_issue(10, state="closed", comments=2, labels=("a", "shipped"), title="Fix thing (done)", is_pr=True, merged_at="2026-12-28T10:05:00Z", updated_at="2026-12-28T10:05:00Z")]],
            etag='"i2"',
        )
        cur, fetched, _ = MOD["poll_state"]("acme/demo", old, request_fn=api)
        self.assertTrue(fetched)
        changes = MOD["diff_states"](old, cur)
        self.assertEqual(len(changes), 1)
        self.assertEqual(
            changes[0]["details"],
            ["state open->merged", "comments 0->2", "title 'Fix thing (done)'", "labels +shipped"],
        )

        # Later lagging /pulls 200 with older timestamp and stale shared fields must not regress or emit noise.
        api.set_pages(
            pulls_ep,
            [[make_pr(10, state="open", merged_at=None, labels=("a",), title="Fix thing", updated_at="2026-12-28T10:04:00Z")]],
            etag='"p2"',
        )
        cur2, _, _ = MOD["poll_state"]("acme/demo", cur, request_fn=api)
        self.assertEqual(cur2["prs"]["10"]["updated_at"], "2026-12-28T10:05:00Z")
        self.assertEqual(cur2["prs"]["10"]["state"], "closed")
        self.assertTrue(cur2["prs"]["10"]["merged"])
        self.assertEqual(cur2["prs"]["10"]["title"], "Fix thing (done)")
        self.assertEqual(cur2["prs"]["10"]["labels"], ["a", "shipped"])
        self.assertEqual(MOD["diff_states"](cur, cur2), [])

        # Lagging /issues response must not regress comments backwards either.
        merged_stale = MOD["merge_issue_into_pr"](
            cur2["prs"]["10"],
            make_issue(10, state="open", comments=0, title="Old", is_pr=True, updated_at="2026-12-28T10:04:00Z"),
        )
        self.assertEqual(merged_stale["comments"], 2)
        self.assertEqual(merged_stale["state"], "closed")

    def test_pr_only_repo_tracks_issues_newest_and_same_second_pagination_boundary(self):
        api = FakeApi()
        pulls_ep = "repos/acme/demo/pulls?state=all&per_page=100&sort=updated&direction=desc"
        issues_ep = "repos/acme/demo/issues?state=all&per_page=100&sort=updated&direction=desc"
        # No non-PR issues exist; /issues returns PR items only.
        api.set_pages(pulls_ep, [[make_pr(1, updated_at="2026-12-28T10:00:00Z")]], etag='"p1"', use_repo_id_links=True)
        api.set_pages(
            issues_ep,
            [
                [make_issue(1, is_pr=True, updated_at="2026-12-28T10:00:00Z")],
                [make_issue(2, is_pr=True, updated_at="2026-12-28T09:00:00Z")],
            ],
            etag='"i1"',
            use_repo_id_links=True,
        )
        api.set_single("repos/acme/demo/pulls/2", make_pr(2, updated_at="2026-12-28T09:00:00Z"))
        old = MOD["seed_state"]("acme/demo", request_fn=api)
        self.assertEqual(old["newest_updated"]["issues"], "2026-12-28T10:00:00Z")

        # Two updates share the exact boundary second 10:00:00Z across page 1 and page 2: page 2 MUST be fetched.
        api.set_pages(
            issues_ep,
            [
                [make_issue(3, title="Page 1", updated_at="2026-12-28T10:00:00Z")],
                [make_issue(4, title="Page 2 same sec", updated_at="2026-12-28T10:00:00Z")],
                [make_issue(5, title="Older page 3", updated_at="2026-12-28T09:59:59Z")],
            ],
            etag='"i2"',
            use_repo_id_links=True,
        )
        cur, _, _ = MOD["poll_state"]("acme/demo", old, request_fn=api)
        self.assertIn("3", cur["issues"])
        self.assertIn("4", cur["issues"])

    def test_deleted_pr_race_404_is_non_fatal_and_closed_draft_prints_closed(self):
        api = FakeApi()
        pulls_ep = "repos/acme/demo/pulls?state=all&per_page=100&sort=updated&direction=desc"
        issues_ep = "repos/acme/demo/issues?state=all&per_page=100&sort=updated&direction=desc"
        api.set_pages(pulls_ep, [[make_pr(1)]], etag='"p1"')
        api.set_pages(issues_ep, [[make_issue(1, is_pr=True)]], etag='"i1"')
        old = MOD["seed_state"]("acme/demo", request_fn=api)

        # PR #99 appears in /issues but returns 404 when fetched; PR #100 is a closed draft.
        api.set_pages(pulls_ep, [[make_pr(100, state="closed", draft=True), make_pr(1)]], etag='"p2"')
        api.set_pages(issues_ep, [[make_issue(99, is_pr=True), make_issue(1, is_pr=True)]], etag='"i2"')
        api.set_single("repos/acme/demo/pulls/99", {}, status=404)

        cur, _, _ = MOD["poll_state"]("acme/demo", old, request_fn=api)
        changes = MOD["diff_states"](old, cur)
        self.assertEqual([c["number"] for c in changes], [100])
        self.assertIn("(closed)", changes[0]["summary"])
        self.assertNotIn("(draft)", changes[0]["summary"])

    def test_run_backoff_poll_interval_usage_exit_1_and_follow(self):
        api = FakeApi()
        pulls_ep = "repos/acme/demo/pulls?state=all&per_page=100&sort=updated&direction=desc"
        issues_ep = "repos/acme/demo/issues?state=all&per_page=100&sort=updated&direction=desc"
        api.set_pages(pulls_ep, [[make_pr(1)]], etag='"p1"', poll_interval=60)
        api.set_pages(issues_ep, [[make_issue(2)]], etag='"i1"', poll_interval=60)
        state_file = self.root / "watch.json"

        # Invalid CLI flag exits 1 (not argparse default 2).
        with patch("sys.stderr", io.StringIO()):
            self.assertEqual(MOD["run"](["--no-such-flag"]), 1)

        with patch("sys.stdout", io.StringIO()):
            MOD["run"](["--repo", "acme/demo", "--state", str(state_file), "--seed"], request_fn=api)

        # Auto-seed retry respects --timeout deadline and does not issue a seed after expiry.
        missing_state = self.root / "missing.json"
        seed_attempts = [0]
        seed_clock = [0.0]

        def failing_seed_api(endpoint, *, etag=None, timeout=60):
            seed_attempts[0] += 1
            raise MOD["PollError"]("HTTP 502", status=502, fatal=False)

        with patch("sys.stderr", io.StringIO()):
            rc_seed = MOD["run"](
                ["--repo", "acme/demo", "--state", str(missing_state), "--interval", "10s", "--timeout", "10s"],
                request_fn=failing_seed_api,
                sleep_fn=lambda s: seed_clock.__setitem__(0, seed_clock[0] + s),
                monotonic_fn=lambda: seed_clock[0],
            )
        self.assertEqual(rc_seed, 8)
        self.assertEqual(seed_attempts[0], 1)

        # Transient error backs off, then server X-Poll-Interval (60s > 10s) governs sleep, then --timeout exits 8.
        api.next_errors.append(MOD["PollError"]("HTTP 502", status=502, retry_after=None, fatal=False))
        sleeps = []
        clock = [0.0]

        def fake_sleep(secs):
            sleeps.append(secs)
            clock[0] += secs

        with patch("sys.stderr", io.StringIO()):
            rc = MOD["run"](
                ["--repo", "acme/demo", "--state", str(state_file), "--interval", "10s", "--timeout", "100s"],
                request_fn=api,
                sleep_fn=fake_sleep,
                monotonic_fn=lambda: clock[0],
            )
        self.assertEqual(rc, 8)
        self.assertEqual(sleeps[0], 10.0)
        self.assertEqual(sleeps[1], 60.0)

        # --follow emits multiple JSONL batches across consecutive polls until --timeout expires.
        follow_clock = [0.0]
        follow_step = [0]

        def follow_sleep(secs):
            follow_clock[0] += secs
            follow_step[0] += 1
            if follow_step[0] == 1:
                api.set_pages(
                    issues_ep,
                    [
                        [
                            make_issue(3, title="Second batch", updated_at="2026-12-28T10:10:00Z"),
                            make_issue(2, comments=1, updated_at="2026-12-28T10:05:00Z"),
                        ]
                    ],
                    etag='"i3"',
                    poll_interval=10,
                )

        api.set_pages(pulls_ep, [[make_pr(1)]], etag='"p1"', poll_interval=10)
        api.set_pages(issues_ep, [[make_issue(2, comments=1, updated_at="2026-12-28T10:05:00Z")]], etag='"i2"', poll_interval=10)
        out = io.StringIO()
        with patch("sys.stdout", out):
            rc_follow = MOD["run"](
                ["--repo", "acme/demo", "--state", str(state_file), "--interval", "10s", "--timeout", "15s", "--follow", "--json"],
                request_fn=api,
                sleep_fn=follow_sleep,
                monotonic_fn=lambda: follow_clock[0],
            )
        self.assertEqual(rc_follow, 8)
        batches = [json.loads(line) for line in out.getvalue().splitlines() if line.strip()]
        self.assertEqual(len(batches), 2)
        self.assertEqual(batches[0]["changes"][0]["number"], 2)
        self.assertEqual(batches[1]["changes"][0]["number"], 3)

        # Fatal 401 exits 1 immediately without sleeping.
        api.next_errors.append(MOD["PollError"]("HTTP 401", status=401, fatal=True))
        with patch("sys.stderr", io.StringIO()):
            rc = MOD["run"](
                ["--repo", "acme/demo", "--state", str(state_file), "--interval", "10s"],
                request_fn=api,
                sleep_fn=fake_sleep,
            )
        self.assertEqual(rc, 1)

    def test_gh_request_distinguishes_403_secondary_rate_limit_from_fatal_forbidden(self):
        gh_request = MOD["gh_request"]
        PollError = MOD["PollError"]

        secondary = subprocess.CompletedProcess(
            args=["gh"],
            returncode=1,
            stdout=(
                "HTTP/2.0 403 Forbidden\r\n"
                "X-RateLimit-Remaining: 4999\r\n\r\n"
                '{"message":"You have exceeded a secondary rate limit. Please wait a few minutes."}'
            ),
            stderr="gh: HTTP 403\n",
        )
        with patch.object(subprocess, "run", return_value=secondary):
            with self.assertRaises(PollError) as ctx:
                gh_request("repos/acme/demo/pulls")
        self.assertFalse(ctx.exception.fatal)
        self.assertIn("secondary rate limit", str(ctx.exception))

        forbidden = subprocess.CompletedProcess(
            args=["gh"],
            returncode=1,
            stdout=(
                "HTTP/2.0 403 Forbidden\r\n"
                "X-RateLimit-Remaining: 4999\r\n\r\n"
                '{"message":"Resource not accessible by integration"}'
            ),
            stderr="gh: HTTP 403\n",
        )
        with patch.object(subprocess, "run", return_value=forbidden):
            with self.assertRaises(PollError) as ctx2:
                gh_request("repos/acme/demo/pulls")
        self.assertTrue(ctx2.exception.fatal)
        self.assertIn("Resource not accessible", str(ctx2.exception))

    def test_cli_with_fake_gh_verifies_flags_and_304_exit_1(self):
        fake_bin = self.root / "bin"
        fake_bin.mkdir()
        counter = self.root / "phase.txt"
        counter.write_text("seed")
        cmd_log = self.root / "gh-cmds.jsonl"
        gh = fake_bin / "gh"
        gh.write_text(
            f"""#!/usr/bin/python3
import json, sys
from pathlib import Path

args = sys.argv[1:]
with open({str(cmd_log)!r}, "a") as f:
    f.write(json.dumps(args) + "\\n")
assert "--method" in args and "GET" in args and "--" in args
phase = Path({str(counter)!r}).read_text().strip()
etag = None
for i, a in enumerate(args):
    if a == "-H" and i + 1 < len(args) and args[i + 1].startswith("If-None-Match: "):
        etag = args[i + 1].split(": ", 1)[1]
endpoint = args[-1]

if "pulls" in endpoint:
    cur = '"p1"'
    if etag == cur:
        sys.stdout.write('HTTP/2.0 304 Not Modified\\r\\nEtag: "p1"\\r\\n\\r\\n')
        sys.stderr.write("gh: HTTP 304\\n")
        sys.exit(1)
    body = json.dumps([{{
        "number": 1, "state": "open", "draft": False, "merged_at": None,
        "updated_at": "2026-12-28T10:00:00Z", "head": {{"sha": "abcd1234"}},
        "labels": [], "title": "Demo PR", "user": {{"login": "alice"}},
        "html_url": "https://github.com/acme/demo/pull/1"
    }}])
    sys.stdout.write('HTTP/2.0 200 OK\\r\\nEtag: "p1"\\r\\n\\r\\n' + body)
    sys.exit(0)

if "issues" in endpoint:
    cur = '"i2"' if phase == "changed" else '"i1"'
    if etag == cur:
        sys.stdout.write(f'HTTP/2.0 304 Not Modified\\r\\nEtag: {{cur}}\\r\\n\\r\\n')
        sys.stderr.write("gh: HTTP 304\\n")
        sys.exit(1)
    items = []
    if phase == "changed":
        items.append({{
            "number": 2, "state": "open", "updated_at": "2026-12-28T11:00:00Z",
            "comments": 0, "labels": [], "title": "Fresh bug",
            "user": {{"login": "bob"}}, "html_url": "https://github.com/acme/demo/issues/2"
        }})
    sys.stdout.write(f'HTTP/2.0 200 OK\\r\\nEtag: {{cur}}\\r\\n\\r\\n' + json.dumps(items))
    sys.exit(0)
sys.exit(1)
"""
        )
        gh.chmod(0o755)
        state_file = self.root / "cli-state.json"
        env = dict(os.environ, PATH=f"{fake_bin}:{os.environ.get('PATH', '')}")

        r_seed = subprocess.run(
            [sys.executable, str(TOOL), "--repo", "acme/demo", "--state", str(state_file), "--seed"],
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_seed.returncode, 0, r_seed.stderr)

        r_quiet = subprocess.run(
            [sys.executable, str(TOOL), "--repo", "acme/demo", "--state", str(state_file), "--once"],
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_quiet.returncode, 8, r_quiet.stdout + r_quiet.stderr)

        counter.write_text("changed")
        r_hit = subprocess.run(
            [sys.executable, str(TOOL), "--repo", "acme/demo", "--state", str(state_file), "--once"],
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_hit.returncode, 0, r_hit.stdout + r_hit.stderr)
        self.assertIn("issue #2: new, opened by bob (open): Fresh bug", r_hit.stdout)


if __name__ == "__main__":
    unittest.main()
