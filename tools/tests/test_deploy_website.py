"""Exercise the website script with a private site and stand-ins for both Cloudflare commands."""

import os
from pathlib import Path
import select
import shutil
import subprocess
import tempfile
import unittest


DEPLOY = Path(__file__).resolve().parents[1] / "deploy-website.sh"


class WebsiteUpload(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.bin = self.home / "bin"
        self.bin.mkdir()
        self.script = self.bin / DEPLOY.name
        shutil.copyfile(DEPLOY, self.script)
        self.site = self.home / "website"
        self.site.mkdir()
        for name in ("index.html", "index.md", "llms.txt"):
            (self.site / name).write_text("fixture")
        for name in ("assets", "armada"):
            (self.site / name).mkdir()

        # Only these commands are on PATH, even on a signed-in developer machine.
        self.env = dict(HOME=str(self.home), PATH=str(self.bin), OLO_SITE_DOMAINS="",
                        OLO_SITE_PROJECT="fixture", CLOUDFLARE_ACCOUNT_ID="a" * 32)
        for name in "dirname python3 find wc du tail cut mkdir cp cat rm grep sed sleep".split():
            (self.bin / name).symlink_to("/usr/bin/" + name)
        self.command("mktemp", r'exec /usr/bin/mktemp "${@/#\/var\/tmp/$HOME}"')
        self.command("git", 'if [[ $3 == rev-parse ]]; then echo abcdef0; fi')
        self.command("npx", ': > "$HOME/download"; exit 1')
        self.command("cf", """
case "$1 $2" in
  "auth whoami") echo '{"authenticated":true,"accounts":[{"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","name":"Fixture"}]}' ;;
  "pages get") echo '{"subdomain":"fixture.pages.dev","production_branch":"main"}' ;;
  *) exit 1 ;;
esac
""")
        self.command("timeout", """
if [[ $3 == 600 ]]; then
    shift 3
    exec /usr/bin/timeout -k 1 "$LIMIT" "$@"
fi
exec /usr/bin/timeout "$@"
""")

    def command(self, name, body):
        command = self.bin / name
        command.write_text("#!/bin/bash\n" + body)
        command.chmod(0o700)

    def test_check_reports_the_missing_account_check_without_running_npx(self):
        result = subprocess.run(["/bin/bash", self.script, "--check"], env=self.env,
                                capture_output=True, text=True, timeout=5, check=True)
        self.assertFalse((self.home / "download").exists())
        self.assertIn("skipped", result.stdout.lower())
        self.assertFalse((self.site / "dist").exists())

    def test_upload_workers_keep_the_stage_until_they_stop(self):
        # The launcher handles TERM as a clean shutdown. Its worker still
        # needs to finish reading the site after the launcher exits.
        self.command("wrangler", """
if [[ $1 == whoami ]]; then echo "You are logged in $CLOUDFLARE_ACCOUNT_ID"; exit; fi
[[ $1 == pages && $2 == deploy ]] || exit 1
exec /usr/bin/python3 -I - "$3" <<'PY'
import os, signal, sys, time
from pathlib import Path
signal.alarm(5)
signal.signal(signal.SIGTERM, lambda *_: os._exit(0))
if not os.fork():
    signal.alarm(5)
    def finish(*args):
        time.sleep(0.1)
        (Path.home() / "read").write_text((Path(sys.argv[1]) / "index.html").read_text())
        sys.exit(0)
    signal.signal(signal.SIGTERM, finish)
    (Path.home() / "ready").write_text("1")
signal.pause()
PY
""")
        os.mkfifo(self.home / "ready")
        ready = os.open(self.home / "ready", os.O_RDWR)
        self.addCleanup(os.close, ready)
        for cancel in (True, False):
            with self.subTest(cancel=cancel):
                (self.home / "read").unlink(missing_ok=True)
                env = dict(self.env, LIMIT="3" if cancel else "0.5")
                with subprocess.Popen(["/bin/bash", self.script, "--preview", "--yes"],
                                      env=env, stdout=subprocess.PIPE,
                                      stderr=subprocess.STDOUT, text=True) as deploy:
                    self.assertTrue(select.select([ready], [], [], 4)[0], "upload didn't start")
                    os.read(ready, 1)
                    if cancel:
                        deploy.terminate()
                    output, _ = deploy.communicate(timeout=2)
                    self.assertEqual(deploy.returncode, 143 if cancel else 1, output)
                    self.assertEqual((self.home / "read").read_text(), "fixture")
                    self.assertFalse(list(self.home.glob("deploy-website-*")))
                    self.assertFalse((self.site / "dist").exists())


if __name__ == "__main__":
    unittest.main()
