"""Run the published shell instructions with local stand-ins for curl and the installer."""

import html
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
NAME = "olo-installer-x86_64"
URL = f"https://github.com/benmyles/olo/releases/latest/download/{NAME}"


def commands():
    for path in ("README.md", "website/index.md"):
        blocks = re.findall(r"```sh\n(.*?)\n```", (ROOT / path).read_text(), re.S)
        yield path, next(block for block in blocks if URL in block)
    page = (ROOT / "website/index.html").read_text()
    listing = page.split('id="install-cmd">', 1)[1].split("</pre>", 1)[0]
    yield "website/index.html", re.sub(r"^\$ ", "", html.unescape(re.sub(r"<[^>]*>", "", listing)), flags=re.M)


class InstallInstructions(unittest.TestCase):
    def test_only_a_successful_download_starts_the_installer(self):
        for path, command in commands():
            # Never execute arbitrary text from the documentation.
            words = command.replace("\\\n", " ").split()
            allowed = {"curl", URL, "&&", "chmod", "+x", NAME, f"./{NAME}"}
            self.assertTrue(all(w in allowed or re.fullmatch("-[fLO]+", w) for w in words), path)
            for result in ("transfer-error", "http-error", "success"):
                with self.subTest(path=path, result=result), tempfile.TemporaryDirectory(dir="/var/tmp") as tmp:
                    folder = Path(tmp)
                    installer = folder / NAME
                    installer.write_text("#!/bin/sh\necho old > started\n")
                    installer.chmod(0o700)
                    curl = folder / "curl"
                    curl.write_text("""#!/bin/sh
case "$RESPONSE" in
    transfer-error) exit 7 ;;
    http-error) case "$1" in *f*) exit 22 ;; esac ;;
esac
printf '#!/bin/sh\\necho %s > started\\n' "$RESPONSE" > "${2##*/}"
""")
                    curl.chmod(0o700)
                    (folder / "chmod").symlink_to("/usr/bin/chmod")
                    done = subprocess.run(["/bin/sh", "-c", command], cwd=folder, timeout=4,
                                          env={"PATH": tmp, "HOME": tmp, "RESPONSE": result})
                    started = folder / "started"
                    if result == "success":
                        self.assertEqual(done.returncode, 0)
                        self.assertEqual(started.read_text(), "success\n")
                    else:
                        self.assertFalse(started.exists(), "ran the previous installer or the server error response")
                        self.assertNotEqual(done.returncode, 0)


if __name__ == "__main__":
    unittest.main()
