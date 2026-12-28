#!/usr/bin/env python3
"""Screenshot journal: Olo's visual history, kept in docs/journal/.

    journal.py add SOURCE "Title" ["What changed and why"] [--crop X Y W H]
    journal.py redo          entries.json one entry a line, README.md from it
    journal.py check [REV]   exit 1 naming what is off (REV: a commit's journal)

SOURCE is a tsession name (screenshot taken now) or an image path. --crop
is in logical pixels, as for `tsession zoom`. Images are stored at device
resolution in docs/journal/<date>/<time>-<slug>.png (tracked with Git LFS)
and listed newest first in docs/journal/README.md.

The whole journal as one self-contained page, for sharing, is built when
it is wanted (`tools/journal_html.py`: docs/journal/journal.html) and is
not kept in the repository. It was: every image embedded, 69 MB, and a
whole new copy went to Git LFS with each entry (238 copies, 12.9 GB,
half of all the repository had there), which is what ran it out of its
LFS budget (2026-11-22).

Add an entry whenever something visible changes: a new app or window, a
look-and-feel fix (with before/after), a theme. Commit it with the change.

Two items' entries join with no conflict (2026-12-08: ten builders' items
each added one, and every landing sent the rest back to a rebase of these
two files alone). entries.json is a JSON array written one entry a line,
the comma leading each line after the first:

    [
    {"time": "…", "title": "…", "caption": "…", "image": "…"}
    ,{"time": "…", …}
    ]

so an entry added is one whole line before the `]`, and no other line
changes. .gitattributes gives entries.json and README.md git's own
`union` merge, which needs nothing set up in a clone: where two sides
changed the same place, git keeps both sides' lines and reports no
conflict, by cherry-pick, rebase, merge or a stash's return alike. Two
entries added on one main land one after the other. README.md after such
a join can have them in the wrong order, or a day's heading twice:
`redo` writes it again from entries.json, and `check` says when it must.

What union does wrong, and says nothing of: where both sides changed the
same line, or lines side by side, both sides' lines are kept. An entry
both changed is there twice (its picture named twice); one removed on
one side and changed on the other comes back; a file one side wrote in
another form (the indented one before 2026-12-08) is there twice over,
the two run together and no longer JSON. `check` finds each (entries.json
not parsing, a picture or a title at its time named twice, a line not one
entry, README.md not what `redo` writes). tools/dev/test-changed checks
journal changes. The lead can also check the exact commit with
`tools/journal.py check REV`. `redo` mends what needs no
choice: it reads every entry in the file however a join left it, drops exact
repeats, and writes both files again; an entry there twice differently
it names, for a person to keep one (edit entries.json, then `redo`).
"""
import collections, datetime, json, os, re, shutil, subprocess, sys

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
DIR = os.path.join(ROOT, "docs", "journal")
DB = os.path.join(DIR, "entries.json")
README = os.path.join(DIR, "README.md")
TSESSION = os.path.join(ROOT, "tools", "dev", "tsession")


def entries_in(text):
    """Every entry `text` holds: entries.json as written (an array, one entry a line or
    indented as before), or as a union join left it (one side's lines after the other's:
    arrays run together, a comma missing between them). Only space, brackets and commas
    may stand between entries."""
    try:
        found = json.loads(text)
        if isinstance(found, list):
            return found
    except ValueError:
        pass
    decoder, found, i = json.JSONDecoder(), [], 0
    while i < len(text):
        if text[i] in " \t\r\n[],":
            i += 1
            continue
        line = text.count("\n", 0, i) + 1
        if text[i] != "{":
            raise ValueError(f"line {line}: {text[i:i + 40]!r} where an entry, a bracket or a comma should be")
        try:
            entry, i = decoder.raw_decode(text, i)
        except ValueError as why:
            raise ValueError(f"line {line}: an entry that doesn't end ({why})") from None
        found.append(entry)
    return found


def twice(entries):
    """What is there twice, as a join that kept both sides' lines leaves it: one picture
    named by two entries, or one title at one time. (A title alone may be there twice:
    "NetPositive: dark pages" is two entries of a day, each with its picture.)"""
    said = []
    for what, key in (("picture", lambda e: e["image"]), ("title at its time", lambda e: f"{e['title']} ({e['time']})")):
        counts = collections.Counter(key(e) for e in entries)
        said += [f"the {what} {k!r} is in {n} entries" for k, n in counts.items() if n > 1]
    return said


def load():
    """The journal's entries, however a join left the file: exact repeats kept once; an
    entry there twice differently is named, and nothing is written."""
    try:
        text = open(DB, encoding="utf-8").read()
    except FileNotFoundError:
        return []
    try:
        found = entries_in(text)
    except ValueError as why:
        sys.exit(f"journal: docs/journal/entries.json can't be read, even as a join leaves it: {why}")
    fields = ("time", "title", "image")
    odd = [e for e in found if not (isinstance(e, dict) and all(isinstance(e.get(f), str) for f in fields))]
    if odd:
        sys.exit(f"journal: docs/journal/entries.json holds {len(odd)} entr{'y' if len(odd) == 1 else 'ies'} without a time, a title and an image: {json.dumps(odd[0], ensure_ascii=False)[:120]}")
    entries, seen = [], set()
    for e in found:
        key = json.dumps(e, sort_keys=True)
        if key not in seen:
            seen.add(key)
            entries.append(e)
    clashes = twice(entries)
    if clashes:
        sys.exit("journal: " + "; ".join(clashes) + ", differently (a join kept both sides of a change):"
                 " keep one in docs/journal/entries.json, then tools/journal.py redo")
    if len(entries) < len(found):
        n = len(found) - len(entries)
        print(f"journal: {n} entr{'y' if n == 1 else 'ies'} a join had put there twice, kept once", file=sys.stderr)
    return entries


def entries_text(entries):
    """entries.json as written: one entry a line, the comma leading each after the first, so
    an entry added is a line of its own and two joined are both kept."""
    lines = [("," if i else "") + json.dumps(e, ensure_ascii=False) + "\n" for i, e in enumerate(entries)]
    return "[\n" + "".join(lines) + "]\n"


def readme_text(entries):
    out = ["# Screenshot journal", "",
           "Olo's visual evolution, newest first. Added with `tools/journal.py`",
           "(images are stored with Git LFS; run `git lfs pull` after cloning).",
           "`tools/journal_html.py` builds the whole of it as one page to share.", ""]
    day = None
    order = sorted(enumerate(entries), key=lambda ie: (ie[1]["time"], ie[0]), reverse=True)
    for _, e in order:
        d = e["time"][:10]
        if d != day:
            out += [f"## {d}", ""]
            day = d
        stamp = f"*{e['time'][11:16]}*"
        if caption := e.get("caption"):
            # The journal switched to caption paragraphs on December 27.
            # Keep older entries unchanged when adding a screenshot.
            separator = " — " if d < "2026-12-27" else "\n\n"
            stamp += f"{separator}{caption}"
        out += [f"### {e['title']}", "", stamp, ""]
        out += [f"![{e['title']}]({e['image']})", ""]
    return "\n".join(out)


def write(entries):
    open(DB, "w", encoding="utf-8").write(entries_text(entries))
    open(README, "w", encoding="utf-8").write(readme_text(entries))


def add(source, title, caption, crop):
    now = datetime.datetime.now()
    slug = re.sub(r"[^a-z0-9]+", "-", title.lower()).strip("-")[:48]
    rel = os.path.join(now.strftime("%Y-%m-%d"), f"{now:%H%M%S}-{slug}.png")
    dest = os.path.join(DIR, rel)
    entries = load()
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    if os.path.exists(source):
        from PIL import Image
        im = Image.open(source)
        if crop:
            x, y, w, h = (int(float(v) * 2) for v in crop)
            im = im.crop((x, y, x + w, y + h))
        im.save(dest, optimize=True)
    else:
        # The same Python as ours, which has PIL; the one on PATH may not.
        args = [sys.executable, TSESSION, "shot", source, dest] + (list(crop) if crop else [])
        subprocess.run(args, check=True, stdout=subprocess.DEVNULL)
    entries.append({"time": now.isoformat(timespec="seconds"), "title": title, "caption": caption, "image": rel})
    write(entries)
    print(dest)


def check(rev):
    """What is off in the journal (the working tree's, or commit `rev`'s), each said on a line
    of its own and exit 1; else one line saying it is as `redo` writes it."""
    def read(name):
        if rev:
            shown = subprocess.run(["git", "-C", ROOT, "show", f"{rev}:docs/journal/{name}"], capture_output=True)
            return shown.stdout.decode("utf-8") if shown.returncode == 0 else None
        try:
            return open(os.path.join(DIR, name), encoding="utf-8").read()
        except FileNotFoundError:
            return None

    if rev:
        listed = subprocess.run(["git", "-C", ROOT, "ls-tree", "-r", "--name-only", rev, "--", "docs/journal/"], capture_output=True, text=True, check=True).stdout
        pictures = {p.removeprefix("docs/journal/") for p in listed.splitlines()}
        there = pictures.__contains__
    else:
        there = lambda rel: os.path.isfile(os.path.join(DIR, rel))
    off = []
    text = read("entries.json")
    entries = None
    if text is None:
        off.append("there is no docs/journal/entries.json")
    else:
        try:
            entries = json.loads(text)
        except ValueError as why:
            off.append(f"entries.json isn't JSON ({why}): a join ran two forms of it together; tools/journal.py redo mends it")
    if entries is not None:
        fields = ("time", "title", "image")
        if not isinstance(entries, list) or not all(isinstance(e, dict) and all(isinstance(e.get(f), str) for f in fields) for e in entries):
            off.append("entries.json isn't a list of entries, each with its time, title and image")
            entries = None
    if entries is not None:
        off += twice(entries)
        missing = [e["image"] for e in entries if not there(e["image"])]
        if missing:
            off.append(f"{len(missing)} entr{'y' if len(missing) == 1 else 'ies'}' picture{'' if len(missing) == 1 else 's'} not in the tree: {', '.join(missing[:5])}{' …' if len(missing) > 5 else ''}")
        if text != entries_text(entries):
            off.append("entries.json isn't one entry a line, as tools/journal.py redo writes it: the next join of two entries would conflict")
        if read("README.md") != readme_text(entries):
            off.append("README.md isn't what tools/journal.py redo writes from entries.json (a join's order, a day's heading twice)")
    if off:
        for what in off:
            print(f"journal: {what}", file=sys.stderr)
        sys.exit(1)
    print(f"journal: {len(entries)} entries, one a line, each picture there; README.md as redo writes it")


def main():
    a = sys.argv[1:]
    if not a or a[0] in ("-h", "--help"):
        print(__doc__)
        return
    if a[0] == "redo":
        write(load())
        return
    if a[0] == "check" and len(a) <= 2:
        check(a[1] if len(a) == 2 else None)
        return
    if a[0] != "add" or len(a) < 3:
        sys.exit(__doc__)
    crop = None
    if "--crop" in a:
        i = a.index("--crop")
        crop = a[i + 1:i + 5]
        del a[i:i + 5]
    add(a[1], a[2], a[3] if len(a) > 3 else "", crop)


if __name__ == "__main__":
    main()
