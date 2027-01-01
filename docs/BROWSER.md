# Olo Browser

The first time you open Browser, choose **Ladybird** or **Chromium**.
Browser waits for the desktop to save your choice before it opens a
page. Cancel leaves the choice open for next time. One choice covers
all your profiles, including private windows. It survives signing out,
restarting Olo and upgrading Browser.

To switch, go to **Preferences > Browser > General > Browser engine**.
Quit Browser and reopen it. Choose **Ask when Browser opens** to see
the choice again. The Start Page, tabs, history and bookmarks belong
to Browser. Each engine keeps its own cookies and site data, so you
may need to sign in to sites again after a switch. Switching back
reuses that engine's data.

File > About Browser shows the active engine and version and checks
the engine files. You can run that check again
after replacing an incomplete download. When the first page takes time
to open, the status bar shows how much of the engine Browser has
checked. On a first visit, choose Stop to cancel the page request and
Reload to try again.

Press Enter in Address to open an address or search for words with
the provider you chose in Preferences. Down and Up select a suggestion
from your tabs, bookmarks or history. Press Enter to open that match or
Shift+Delete to remove a selected visit. Browser keeps local paths out
of searches. For a malformed address or something that looks like a
sign-in, choose Search explicitly if you mean to send it.

F6 selects Address. F5 reloads and Shift+F5 skips the cache. Ctrl+Tab
and Ctrl+Shift+Tab cycle through tabs. The other shortcuts follow
your keyboard settings.

| Action | Mac keys | Windows keys | BeOS keys |
| --- | --- | --- | --- |
| Select Address | Cmd+L | Ctrl+L | Alt+L |
| Go to tabs 1 through 8 | Cmd+1 to Cmd+8 | Ctrl+1 to Ctrl+8 | Alt+1 to Alt+8 |
| Go to the last tab | Cmd+9 | Ctrl+9 | Alt+9 |
| Reopen a closed tab | Shift+Cmd+T | Ctrl+Shift+T | Alt+Shift+T |
| Bookmark this tab | Cmd+D | Ctrl+D | Alt+D |
| Show bookmarks | Shift+Cmd+B | Ctrl+Shift+B | Alt+Shift+B |
| Show history | Cmd+Y | Ctrl+H | Alt+Y |
| Show downloads | Alt+Cmd+L | Ctrl+J | Alt+Shift+L |

When you follow a link from an open page, the address bar keeps that
page's address until the next page takes over. If you choose Stop while
the other site is still responding, Reload returns to the page you kept.
The address bar also follows a page that updates its own address as
you read. Canceling “Leave this page?” keeps the draft and its address.

To open an HTML file from this computer, choose File > Open File… or
type its path in the address bar. Browser takes a full path, a path from
your home folder such as `~/Field notes/ridge.html`, or a `file:`
address. A `#section` or `?query` after the name goes to the page. You
can also drop one HTML file on the Start Page, on another local page or
on a page that failed to open. On a website, a dropped file is offered
to the site as an upload.

Browser opens files whose names end in `.html`, `.htm` or `.xhtml`. For
any other local path the address bar says so. It offers no search,
because a search would send the path to the search provider. It lists no
website either, even if you have been to one whose address has the same
words. A `file:` address that names another computer does not open.

The address bar shows a local file's name as Tracker does, from your home
folder down if the file is in there. It keeps the encoded address if the
name is not valid text, or has a line break, an invisible character or a
mark that changes the direction it reads in, since that could pass for
another name. The joiners in Persian and Hindi names and the variation
selectors in emoji (U+200C, U+200D and U+FE00 to U+FE0F) are allowed.

A website cannot open a local file. The Hub refuses its links, scripts,
forms, redirects, frames and new windows. The app also ignores a `file:`
address that a page supplies. Reload can reopen a local page after its
process stops. It also looks again for a file that was missing, unless the
address has a `#` section.

You can bookmark local pages and reopen them from History or a saved
window. In Clear History, choose On this computer to remove visits to
local files. Your bookmarks stay in place. Browser saves the address
and reads the file again when you reopen it.

Browser is optional. Installing it leaves the current handler for links
alone. A missing engine still lets you read your list of tabs. For an
ordinary web address you can choose Open in Chrome… on the error page.
Check the site and port before you confirm. Scroll below the site to
read a long path or query. Browser sends only the address to Chrome.
It leaves cookies and form entries in Browser. Private windows and
Agent Screens do not offer that handoff.

## Choose an engine at launch

`olo-browser --engine chromium URL` and `olo-browser --engine ladybird URL`
override the saved choice for that run. Both accept `--private` and
`--profile ID`. The `--engine=chromium` form works too. A running
Browser using the same engine can take the launch. An in-place
upgrade keeps the active engine until you quit. Quit Browser before
requesting a different engine. A missing engine never sends the address
to another one. A package that includes only one engine shows the
other one disabled in the first window.

On a desktop, agents can invoke `about-app` and read the value of the
`Browser engine` group. The desktop setting `browser.engine` holds
`ask`, `ladybird` or `chromium`. The first choice uses
`SetBrowserEngine` and waits for `Ok` after the write. On Agent
Screens, Browser uses Ladybird to mask sensitive fields before a
picture leaves the renderer.

### Engine differences

Chromium runs in a separate windowless [CEF](https://github.com/chromiumembedded/cef)
worker. Olo displays the frames and handles input and dialogs. The
Chromium adapter supports navigation, Find, downloads, printing and
media playback. It exposes the main document to accessibility tools.
Clear Site Data applies to the current origin.
Embedded sites can retain data in other partitions.

Browser requires DMA-BUF frames on a desktop or a hardware Agent
Screen. If the engine cannot start GPU rendering or the desktop
rejects a frame, Browser explains the problem and offers Reload.
Only an Agent Screen or test desktop configured for software rendering
can request shared bitmaps.

After the first frame, About Browser shows **Compositor GPU** or
**Software rendering**. Agents can read `DMA-BUF` or `Shared bitmap`
in the visible Document node's `detail` field.

Both engines include H.264, HEVC (H.265) Main and Main 10, VP9, AV1
and AAC playback. Chromium can decode HEVC in software when its GPU
decoder cannot play the stream. Video decoding and the GPU that draws
the page are separate choices. No codec download is needed at startup.
Neither engine includes Widevine for protected streams.

Use Ladybird for the Olo Web Inspector, site permissions for devices,
screen sharing, Picture in Picture and Browser's subtitle menu.
Chromium declines device requests. Both engines show which site
will receive the files you choose, including an embedded site.
Save Download lets you choose a new file name. Closing a tab with a
transfer in progress can stop the
transfer. The Hub, renderer budgets and per-page process reports
described below apply to Ladybird.

## Profiles

`olo-browser profiles list` prints JSON with the saved `default` ID and
a `profiles` array. Each entry has an `id`, a `name` and an `archived`
flag. The original profile has the ID `original` and its name starts
as `null`. Use the ID even after a rename.

* `olo-browser profiles open ID` opens a window for that profile. An
  agent can put one or more addresses after the ID.
* `olo-browser --profile ID URL` selects the same profile at launch.
  Leave out `--profile ID` to use the saved default. An unknown or
  archived ID fails the launch. If Browser cannot read the list or
  find the selected folder, it stops before opening the address.
* Add `--private` for a private window. Two private windows share a
  temporary session only if they belong to the same profile.

Each profile has its own cookies, site data, permissions, cache,
bookmarks, history, saved windows and recent account choices. Browser
starts a worker when a profile first needs a page. Ladybird keeps its
files under `Profile/` and Chromium under `Chromium/` inside that
profile. A private session has a temporary directory of its own.
An Agent Screen has only its own `original` profile.

The original files stay in `$XDG_DATA_HOME/olo/Browser`, usually
`~/.local/share/olo/Browser`. The first profile edit creates
`Profiles.json` there. Version 1 keeps names and the default in this
file. Each new profile has a directory under `Profiles/` named for
its random ID. The ID in its `Identity` file must match. Renaming a
profile leaves its directory in place.

The [profile store](../apps/browser/src/profiles.rs) can archive a
profile and restore it later. Erasing an archived profile deletes its
directory before removing the ID from the list. Files saved elsewhere,
such as downloads, stay where you saved them. The original profile and
the current default cannot be archived or erased. A window, a transfer
or a writer still using the profile prevents removal. Agents can list
and open profiles. There is no erase command.

Each edit of the profile list holds a lock on `Profiles/`. Create,
Rename, Set Default and Archive try for it for 5 s, and Erase tries
once. If another copy of Browser still holds the lock, the edit fails
with `WouldBlock` and the list stays as it was. Each edit runs on a
thread of its own, so nothing else in Browser waits with it.

On upgrade, Browser reads older saved windows into `original` even
when the default has changed. If Browser cannot read the window
list or has no windows to restore, it opens one ordinary Start Page
in the saved default profile. Private windows do not reopen.

Browser versions from before named profiles open the original folder
and leave `Profiles.json` and `Profiles/` alone. On a live downgrade,
they reopen the saved windows if they all belong to `original`.
If any window belongs to another profile, Browser saves the whole
list with profile IDs in a format the older version skips. The older
version then opens a blank Start Page.
The kit leaves out the launch arguments so no address can reopen
in the wrong profile.

When you move Browser to an Agent Screen, the pages reopen there
with the screen's own cookies and site data. Browser leaves the
source profile on its desktop. Close private windows and windows of
other profiles before moving Browser. If any are open, the move
stops before the first window closes.

## Dark pages

On a dark desktop, Browser asks sites for their dark version. By
default it also darkens light pages. To stop that, open Preferences >
Browser > Appearance and clear **Darken light pages when the desktop
is dark**. Sites with their own dark version still follow the desktop.
The engines check the page background and adapt light pages as
they paint. A site can keep its own dark palette, including light
callouts. A page that requires `color-scheme: only light` keeps its
light colors.

While automatic darkening is on, the compositor limits the brightness
of the page, including photos, canvas, video and embedded frames. The
ceiling is 82% of each color channel, or 64% while Night Light is
active on a dark desktop. The effect follows full-screen video and
Ladybird's separate player. It leaves downloaded media and print output
unchanged. Turning automatic darkening off for a site also removes the
brightness limit there.

To make an exception for the site in front, uncheck **Darken This
Site** in View, More or the page's menu. The shortcut is Shift+Cmd+D
with Mac keys, Ctrl+Shift+D with Windows keys and Alt+Shift+D with BeOS
keys. The change applies to open pages without a reload. It covers
the host in the address bar, including its frames, on every port.
`shop.example` and `www.shop.example` have separate choices.
An external SVG in a dark color can keep its color and lose contrast
on a darkened page, so uncheck **Darken This Site** if a logo is hard
to see. In Preferences, select a site and click **Remove** to darken
it again.
Defaults and Revert leave the list alone.

Each profile has its own `LightSites.json` beside `Library.sqlite`.
An Agent Screen uses the `browser` directory in that screen's state.
Preferences > Browser > Appearance always lists the original desktop
profile's sites, even on an Agent Screen or after a change of default.
To change another profile's list, use its Browser's View menu or the
`darken-site` command. Private windows start with their profile's saved
list. Their changes last until that profile's last private window
closes and never appear in Preferences.

Browser and Preferences watch the file. Version 1 stores a sorted
array of exact hosts in `hosts` and the number 1 in `version`. A missing
or unreadable JSON document supplies an empty list. Both apps leave
malformed JSON in place until you edit the list, then log the
replacement. Each edit reads the current list under a directory lock
and replaces the file by renaming a private copy (0600). Older versions
of Browser ignore the file.

An edit tries for that lock for 250 ms. If another copy of Browser or
Preferences still holds it, or the file can't be written, the edit is
dropped. The list stays as it was in memory and on disk, and an alert
over the window that asked says the change wasn't saved. The original
desktop profile's `Browser` folder can be a link to another disk. Any
other profile's folder, and an Agent Screen's, can't: an edit there
fails the same way.

An agent can read the check mark in View and invoke the window command
`darken-site`. The reply says only that Browser took the command. If
the change isn't saved, the check mark stays as it was and the alert
appears in the control tree as a window named Browser, with its text
and an OK button. The desktop setting is `browser.auto_dark` in
`GetSettings`. To open the control, run

```sh
olo-preferences browser --tab "Appearance" --group "Dark Pages" --show "Darken light pages when the desktop is dark"
```

## Build a test copy

An Olo build needs no Ladybird checkout. These two packages build the
window, the worker and the package tool. From the Olo checkout, use

```sh
jato dev test -p olo-browser -p olo-browser-engine
built=$(tools/dev/dev-build -p olo-browser -p olo-browser-engine)
```

The lead builds Browser and its engine together after both sets of
edits are ready. Keep the window, worker and package tool from the
same revision. [dev-build](HACKING.md#finding-the-dev-programs-for-tsession)
prints the folder where it kept the programs. If Jato is unavailable,
use `cargo test` and the helper will use Cargo for the build too.
Set `TMPDIR` to a private directory on disk before building Ladybird
or running the desktop checks.

[The pins](../tools/browser/revisions) name the Ladybird release, the
preceding revision, vcpkg, the WebRTC crate and the hash of the two
Hub IPC files. The
[engine build](../tools/browser/build-engine) uses separate checkouts
for the two revisions. Reserve them for this command. It applies
[Olo's patches](../tools/browser/patches) and builds the shared adapter
and the services without the Qt window. The script checks the WebRTC
archive against the digest in Ladybird's original Cargo lockfile, then
patches its own copy under `Build`. The Cargo registry stays unchanged.

Check the call paths in the Ladybird checkout.

```sh
jato dev test --locked --offline -p webrtc --lib -- \
    olo_incoming video_packet_timestamps_follow_the_capture_clock
```

The incoming test sends media and retransmissions through local SRTP
sessions. Both must reach the declared receiver even when packets
arrive before the receiver opens the stream. A probe for an unknown
stream must stop reading when a later offer claims it.

The outgoing test checks timestamps on RTP packets. Ladybird sends
the interval between captures to the WebRTC service in RTP ticks.
At 90 kHz the interval can alternate between 1,501 and 1,502 ticks.
Round trips through whole microseconds lost one tick per frame at
30 fps, or 150 ms in seven and a half minutes. A repeated timestamp
or a picture up to five seconds late leaves the clock alone. A
longer gap advances it by at most five seconds.

The sender advances the timestamp **before** stamping the new picture.
Applying that interval to the next picture gives the first frame after
a pause the old camera cadence. Every packet of one picture must carry
the same timestamp, including when the counter wraps.

Start with the [Linux build instructions for the pinned Ladybird release](https://github.com/LadybirdBrowser/ladybird/blob/2026.50.2/Documentation/BuildInstructionsLadybird.md).
The Fedora 44 test build used Clang 22.1.8, CMake 4.3.0, Ninja and
Rust 1.98.0. Staging also needs `patchelf`, `strip` and Python 3.
The commands below use `$TMPDIR/ladybird`. To keep the checkout
elsewhere, export `OLO_LADYBIRD_SRC` as an absolute path.

On a native Fedora 44 builder for x86_64 or aarch64, include
`vulkan-headers`, `vulkan-loader-devel`, `glslang`, `libdrm-devel` and
`libva-devel`. Ladybird’s [Vulkan port](https://github.com/LadybirdBrowser/ladybird/blob/d43b0f6e43e4be440db2fd6a34e4b9d38c64eaf4/Meta/CMake/vcpkg/overlay-ports/vulkan/portfile.cmake)
leaves the loader to the system. The [CMake checks](https://github.com/LadybirdBrowser/ladybird/blob/d43b0f6e43e4be440db2fd6a34e4b9d38c64eaf4/Meta/CMake/check_for_dependencies.cmake#L74-L108)
also look for `glslangValidator` before enabling DMA-BUF.

Fedora ships `vulkan-headers` as a `noarch` package. When downloading
packages for a private build directory, include `noarch` alongside
`x86_64` or `aarch64`. A runtime loader alone lacks the `libvulkan.so`
linker name. Run `tools/browser/build-engine --check-deps` to check the
native packages before fetching Ladybird.

Every Ladybird build needs `HAS_VULKAN=ON` and
`USE_VULKAN_DMABUF_IMAGES=ON`, even for software tests.
`tools/browser/build-engine` checks both flags before compiling.
To check the configured build and see whether it supports VA-API, run

```sh
tools/browser/stage-engine --check-native "${OLO_LADYBIRD_SRC:-$TMPDIR/ladybird}/Build/olo"
```

Staging records both flags, `USE_VAAPI` and the digest of Ladybird's
adapter sources and backports in `share/Browser/build.json`. It checks
that digest in the linked library. If you changed the sources or only
reconfigured CMake, run `tools/browser/build-engine` again before staging.

Build both engines and the extra decoders against the oldest supported
Fedora libraries. The publisher takes the prebuilt files into its
Fedora 44 container without relinking them. On a host with glibc 2.44,
`ladybird-gpu`, `libavutil-ladybird.so.61` and the extra decoders'
`libavutil.so.61` can require the 2.44 versions of `sinh` and `cosh`.
Fedora 44 provides glibc 2.43. A component can pass its inventory
check and still fail to load there.

To reuse the x86_64 Ladybird objects, put the Fedora 44 build image's
`libm.so.6` in a private directory as `libm.so`. Set `DIR` to its absolute
directory path and put `-L"$DIR"` first on the GPU and libavutil link
commands. For the extra decoders, set `LDFLAGS="-L$DIR"` on the
`build-codecs` command below. GCC searched `/usr/lib64` before the
directory in `LIBRARY_PATH`.
Check all three files with `readelf --dyn-syms --wide` before staging.
Both functions should use `GLIBC_2.2.5` on x86_64. Keep the math library
out of the package. The publisher runs `ldd -r` on the staged Browser
programs and libraries in Fedora 44 and 45.

```sh
tools/browser/build-engine
tools/browser/build-fixtures "$TMPDIR/browser-fixtures"
export OLO_BROWSER_ENGINE="$(mktemp -d "$TMPDIR/set.XXXXXX")/Browser"
stage=$(mktemp -d "$TMPDIR/browser-stage.XXXXXX")
ln -s "$built" "$stage/debug"
CARGO_TARGET_DIR="$stage" tools/browser/stage-engine --profile debug --develop "$OLO_BROWSER_ENGINE" > "$TMPDIR/browser-set.log"
export OLO_BROWSER_ENGINE_DEV_KEY="$(sed -n 's/^OLO_BROWSER_ENGINE_DEV_KEY=//p' "$TMPDIR/browser-set.log")"
"$built/olo-browser-package" verify "$OLO_BROWSER_ENGINE"
```

Use a fresh directory for each set. The development signer creates a
key in memory, writes the detached signature and prints the public key.
Keep that public key with the matching test run. A normal release build
ignores the development key. To measure a development set with release
optimizations, add `--profile release --features development` to the
`tools/dev/dev-build` command. Link the folder it prints as
`$stage/release` and stage with `--profile release --develop`. Keep
these builds out of the distribution channel.

### Build both engines and the extra decoders

Use an absolute `TMPDIR` on disk. The Chromium build needs Python
3.12 or later, Git, GNU tar, xz, patch, a C++20 compiler, GNU Make, binutils, pkg-config,
development files for libdrm, GBM, EGL, OpenGL ES 2 and Fontconfig,
and the Linux
runtime libraries listed by `ldd` on the staged `libcef.so`. The
decoder build needs a C compiler, `patchelf` and, on x86_64, NASM.
The scripts check each downloaded archive against its pinned SHA-256.
Use fresh output directories.

After building the Rust programs and Ladybird above, stage a combined
set with the same `$stage/debug` link and a new destination.

```sh
tools/browser/build-chromium "$TMPDIR/chromium"
tools/browser/build-codecs "$TMPDIR/codecs"
export OLO_BROWSER_ENGINE="$TMPDIR/Browser"
CARGO_TARGET_DIR="$stage" tools/browser/stage-engine --profile debug --develop \
    --chromium "$TMPDIR/chromium" --codecs "$TMPDIR/codecs" \
    "$OLO_BROWSER_ENGINE" > "$TMPDIR/both.log"
export OLO_BROWSER_ENGINE_DEV_KEY="$(sed -n 's/^OLO_BROWSER_ENGINE_DEV_KEY=//p' "$TMPDIR/both.log")"
"$built/olo-browser-package" verify "$OLO_BROWSER_ENGINE"
```

For a Chromium-only development set, skip building Ladybird and
`build-codecs`, replace `--codecs "$TMPDIR/codecs"` with
`--chromium-only`, and keep `--chromium`. For a local development
build with uncommitted edits, add `--develop-tree working`. Staging
records the working tree using a temporary index. Release staging
requires clean sources.

[build-chromium](../tools/browser/build-chromium) builds the Linux
runtime, resources, locales and notices. On x86_64 the first run builds
[Olo's CEF SDK](../tools/browser/build-chromium-sdk) from pinned Chromium
and CEF sources. Allow several hours and keep the work on a large local
disk. Chromium's source archive includes the compiler, sysroot, GN and
Ninja. The build applies CEF's patches and then the
[Browser patches](../tools/browser/chromium-patches) for HEVC, passkeys
and file selection. Browser needs user namespaces for Chromium's sandbox.

The default work directory is `target/chromium`. To put it elsewhere,
export `OLO_CHROMIUM_WORK` before the build. Keep this directory
separate from the output of `build-chromium`. On x86_64 you can resume
an interrupted compile by repeating the command if
`source-x64/prepared.json` matches the prepared sources. If setup
stopped before writing that file, use a fresh work directory.

To reuse a finished SDK, keep the entire `cef` directory, including
`cef/Olo.json`. The builder checks every file and the recipe, including
the hash of `build-chromium-sdk` itself. A change to that script, its
pins or patches needs a fresh SDK. An adapter-only change can reuse
the SDK. Run `build-chromium` with a new output path in either case.
Never edit a receipt to make an older build pass.

To prepare an ARM64 build, run
`tools/browser/build-chromium-sdk --target arm64 "$TMPDIR/cef"`
on x86_64. Copy that entire directory, including `Olo.json`, to
`$OLO_CHROMIUM_WORK/cef` on ARM64 before running `build-chromium`
there. The builder checks each SDK file against the inventory.

[build-codecs](../tools/browser/build-codecs)
builds additional FFmpeg libraries for Ladybird from the pinned source
archive. Ladybird can then decode H.264 even on systems where the
distribution's libavcodec omits it.

Release staging takes the prebuilt components from the release work
directory's `ladybird`, `chromium` and `codecs` directories. To use
the builds above, export their absolute paths in the publisher's
shell. On the target architecture, run these offline checks from
the exact Olo revision you plan to publish.

```sh
export OLO_LADYBIRD_SRC="${OLO_LADYBIRD_SRC:-$TMPDIR/ladybird}"
export OLO_BROWSER_CHROMIUM="$TMPDIR/chromium"
export OLO_BROWSER_CODECS="$TMPDIR/codecs"
tools/browser/stage-engine --check-native "$OLO_LADYBIRD_SRC/Build/olo" &&
    tools/browser/build-chromium --verify "$OLO_BROWSER_CHROMIUM" &&
    tools/browser/build-codecs --verify "$OLO_BROWSER_CODECS"
```

`--check-native` reads the CMake flags. Staging also checks the linked
adapter. The two `--verify` commands compare `Chromium.json` and
`Codecs.json` with the sources, builder scripts and output files.

The [backend registry](../crates/browser-engine/src/backend.rs) pairs
each worker with its adapter, revision and protocol. Both adapters
implement [Engine.h](../tools/browser/adapter/Engine.h).

| Engine | Worker | Adapter |
| --- | --- | --- |
| Ladybird | `bin/olo-browser-engine` | `lib/libolo-ladybird.so` |
| Chromium | `lib/chromium/olo-browser-engine` | `lib/chromium/libolo-chromium.so` |

Ladybird's worker links its adapter at startup for thread-local storage.
Chromium's worker runs without that dependency. Both adapters must
support DMA-BUF even when the test desktop uses software rendering.

`OLO_BROWSER_ENGINE` names the directory containing `Browser.json`.
Ladybird-only sets use signed inventory format 1. Any set containing
Chromium uses format 2, which lists the engines in the package.
Browser checks the signed inventory before offering a choice. A missing
worker or adapter invalidates the whole set, even if the other engine
is complete. Before starting a worker, Browser checks every file and
the running window executable. The pins, ABI, profile format and
architecture must match. Test an older release with its own signed
set, Browser executable and package tool.

## Check a private desktop

The drivers use [tsession](../tools/dev/tsession), a temporary home and a
private session bus. They start the copy of `olo-browser` in the staged
set. Build the desktop programs used by the selected checks in the same
profile. Run the Python programs with the system interpreter.

With a combined set, build the desktop programs and run the checks below.
The codec checks read video samples from the pinned Ladybird source
tree, including when testing Chromium.

```sh
desktop=$(tools/dev/dev-build -p app_server -p olo-bus -p olo-fakesound -p olo-preferences)
export TSESSION_TARGET="${desktop%/*}" TSESSION_PROFILE="${desktop##*/}"
/usr/bin/python3 tools/browser/backend-check
for engine in ladybird chromium; do
    tools/browser/about-check "$TMPDIR/about-$engine" --engine "$engine"
    tools/browser/night-check "$TMPDIR/night-$engine" --engine "$engine"
    tools/browser/interaction-check --engine "$engine"
    tools/browser/transfer-check --engine "$engine"
    tools/browser/upload-check --engine "$engine"
done
tools/browser/shortcuts-check
tools/browser/codec-check "$TMPDIR/video-ladybird" --engine ladybird --h264 --hevc --aac
tools/browser/codec-check "$TMPDIR/video-chromium" --engine chromium --h264 --hevc --aac
```

`backend-check` cancels the first launch, chooses Chromium, quits and
reopens Browser on the same desktop and a new one, checks private
storage and changes the saved engine to Ladybird. It checks the
loaded worker and library, page pixels, typed
form input and navigation in each engine. Use `--engine NAME` for
the navigation check alone.

For the profile check, build Notifications with the private desktop
and tell the test where to find both.

```sh
desktop=$(tools/dev/dev-build -p app_server -p olo-bus -p olo-fakesound -p olo-notifications) &&
TSESSION_TARGET="${desktop%/*}" TSESSION_PROFILE="${desktop##*/}" \
    jato dev test --cargo-profile -p olo-browser --lib profiles_on_one_site -- --ignored --nocapture
```

The test checks two profiles at one origin, including private windows, site
data, bookmarks and erasure. It also holds a download open in each
profile and reads the counts Browser tells Deskbar to show on its
badge. They are one download, then two, then one when either
finishes, then none. It then finishes 100 more downloads in one
profile and chooses Show in Tracker on the other profile's notice.
That step runs Olo's own Notifications on the test desktop's bus.
Next it turns on Show Downloads when a transfer starts, starts a
download and waits for Downloads to open in that window. It closes
that profile's last window with the download under way and opens a
blank window for the profile. Downloads there lists nothing, and the
badge shows no count.

To check an upgrade and a return to an older Browser, set
`OLO_BROWSER_OLD_ENGINE` before running the profile check. Give the full
path to the earlier release's `share/olo/Browser/Engine/Versions/DIGEST`
directory. Keep its signed programs and libraries together. Leave
`OLO_BROWSER_OLD_KEY` unset for a release. For an older development
build, set it to that build's public verification key.

The test uses one temporary data directory for both versions. After
changing the default, it asks the older Browser to open
`--profile=original`. Versions from before named profiles ignore the
option and use the original folder. Without an older set the test
reopens the original profile with the current build.

```sh
/usr/bin/python3 -I tools/browser/about-check "$TMPDIR/about"
/usr/bin/python3 -I tools/browser/dark-check
/usr/bin/python3 -I tools/browser/journey-check "$TMPDIR/journeys" \
    --video "$TMPDIR/browser-fixtures"
/usr/bin/python3 -I tools/browser/layout-check "$TMPDIR/layouts" \
    --languages en de es fr hi it ja ko nl pt-BR ru zh-Hans zh-Hant
```

Use a new output directory each time. `--drivers navigation meeting`
runs two groups from [the journey list](../tools/browser/journeys.tsv).
`--only web` runs the 100 shared web cases. Add
`--chrome-data PATH` to compare them with a separate Olo-managed Chrome
installation under `TMPDIR`. Keep personal profiles out of these tests.
The other 100 cases drive Browser and Olo directly.

Read `run.json` for the environment and input hashes, `results.jsonl`
for each outcome and `matrix.tsv` for a row per case. A native
driver that stops before completing a group leaves the group untested.
Keep the failed run with the retry. Count the 40 essential cases
separately. Promotion needs all 40 and at least 196 of 200 overall.
These are local sites with synthetic data. A passing mail or meeting
test makes no claim about an account on a public service.

### Check links to Ladybird's internal pages

```sh
/usr/bin/python3 -I tools/browser/internal-check
/usr/bin/python3 -I tools/browser/tls-check "$TMPDIR/certificates"
```

Browser uses its own Preferences, Start Page and certificate warning.
Following a link to `about:settings` shows the same error as an unknown
`about:` address. The first check follows links from a web page and a
local file, opens a tab from a script and checks Back, Forward, Address,
launch, Bookmarks and History. It also checks that ordinary links and
inline frames still work. The second check tries a profile that used to
offer certificate exceptions. Browser must keep the rejected site's
address on its warning.

### Check pages from this computer

```sh
/usr/bin/python3 tools/browser/open-check "$TMPDIR/open"
```

The check opens local pages from the command line, the address bar and
the Open File panel. Its page needs a stylesheet, a script and a picture
from the same folder. It ends the page's process and presses Reload. It
types paths Browser cannot open, chooses Go > Search and checks that the
address stays put. Then a website tries to reach the file through a link,
a new tab, a script, a new window, a form, a redirect, a timed refresh, a
frame and `fetch()`. The file asks the site for an address whenever it
runs. That request must not come until the check opens the file itself.
The check also restarts Browser with two local pages in a tab’s history.
It checks Back and Forward, clears the local visits and opens the
bookmark again. A private window leaves no record of its visit.

### Check a failed request in a short tile

```sh
/usr/bin/python3 -I tools/browser/error-check
```

The check closes a connection before the server replies. It uses Web
Inspector to measure the heading, reason, Show details and Try again
as it moves the page into a horizontal third and back. A long site
name can push the buttons below the first screen. The heading must
still be visible, and Return must retry the request.

### Check a cookie set as Browser closes

```sh
/usr/bin/python3 -I tools/browser/private-check "$TMPDIR/private"
```

The Hub writes a changed cookie to the profile's database two seconds
after the change, and again as it quits. Among its other steps, this
check opens a page that sets a cookie and then changes its title
400,000 times, which sends the Hub a message each time. The check
stops the Hub until 20,000 of them are waiting, lets it go on and ends
the engine worker, so the Hub quits with messages unread. After Browser
has gone, the cookie must be in `Ladybird.db`, no `Ladybird.db-wal` may
be left beside it, and the next start must read the cookie back.

The check does this twice, because a pass is not proof. A Hub that
doesn't save as it quits passes a round when it happens to have
nothing queued at that moment. None of the 60 rounds measured on
2026-12-17 passed that way.

A Hub that saves and closes the database as it quits can fail a round
in one case. Its watcher ends it ten seconds after the engine worker,
and on a host whose disk stalls the Hub can still be closing the
database then. The cookie is kept and `Ladybird.db-wal` is left. The
check's message gives the time from the engine worker's end to the
Hub's. A time near ten seconds is that case, and a short one is a Hub
that quit without closing the database. On 2026-12-18, at a load near
100, the middle time of 333 forced quits was 0.29 s. Twenty-eight took
over a second and the longest took 7.9 s. The Hub's main thread was
in `fsync` in 27 of 34 samples taken of the slow ones. One whole
check of the 142 run that night reported the database open.

A third round is for the Hub's watcher thread, which ends a Hub that
is still running ten seconds after its engine worker. The Hub quits by
itself when its connection to the engine worker closes. The check
copies the worker's sockets through the worker's PID descriptor
(`pidfd_getfd`), so the connection stays open after the worker is
killed and only the watcher can end the Hub. The check kills the
engine worker and sends the watcher 30 signals, each after the watcher
has gone back to sleep. The Hub must still be running after the last
one. The check then closes its copies. The Hub reads the end of its
connection and quits, and the check looks for the cookie and the
closed database as in the other rounds. A watcher that counted the
time left in whole seconds lost up to a second at each signal and
ended the Hub at the tenth. The round counts signals and never
measures the ten seconds. It needs Linux 6.9 to signal one thread. If
the kernel refuses the copies, the round fails before it kills
anything. When the refusal is "Operation not permitted", look at
`kernel.yama.ptrace_scope`. At 1 a process may copy only its
descendants' open files, at 2 it needs `CAP_SYS_PTRACE`, and at 3 no
process may.

The check signals a process only when two samples of Browser's process
tree both hold it, and it acts on a process only through a PID
descriptor, never through its number.
`tools/tests/test_browser_private_check.py` tests those rules, and
that each socket copy closes once on every way out of the round. It
touches no process:

```sh
/usr/bin/python3 -m unittest tools/tests/test_browser_private_check.py
```

### Sign in with Passwords

Both engines use Olo Passwords for logins, save and update offers,
authenticator codes, cards and passkeys. Chromium fills only the main
document and leaves embedded card fields untouched.

Focus a username or password field. Browser shows matching logins below
it. Choose a row with the pointer or use the arrow keys and Return. You
can keep typing in the field. Escape closes the list.

**Autofill with Passwords** in the field menu fills both parts of a
login form. Browser puts an account named on the page first, then the
last one you used on this site in this profile. Other accounts stay in
Passwords order. The **Passwords** submenu lets you fill one part or
choose a different account.

Use the site's passkey button or choose **Sign In with Passkey** in
the field menu. Sites that support the second option start a WebAuthn
request with `mediation: "conditional"` and mark a login field with
`autocomplete="username webauthn"`. You see the suggestion when you
focus that field. Passwords asks for approval and keeps the private key.

On a site that asks for each part separately, choose the account once.
Use the site's own Next button. Browser can fill an empty password
field and then an authenticator code for the same account within three
minutes of your choice. Browser never presses Next or submits the form.
Changing accounts, typing over a choice or navigating from the address
bar ends this sequence.

For a one-time code, Browser asks Passwords for the current value when
you choose the suggestion. Phone and Mail can offer a texted or emailed
code while the field is waiting. A card security code stays separate.
In Ladybird, choosing a card can fill a checkout split between the
site and a supported payment provider. Browser checks that the original fields are
still there before filling.

After a sign-in, use **Save Login** or **Update Password** below the
address bar. You can read the new page while the offer is open.
On a two-factor setup page, Passwords can read the setup image
and ask whether to add or replace the authenticator. Canceling keeps
the previous setting. Browser skips these Passwords features in a
private window or on an Agent Screen.

Run these checks on a private test desktop with `olo-passwords` built
in the same profile. Each driver creates its own test accounts.

```sh
for engine in ladybird chromium; do
    /usr/bin/python3 -I tools/browser/account-check "$TMPDIR/accounts-$engine" --engine "$engine"
    /usr/bin/python3 -I tools/browser/wallet-check "$TMPDIR/wallet-$engine" --engine "$engine"
    /usr/bin/python3 -I tools/browser/otp-check "$TMPDIR/setup-$engine" --engine "$engine"
done
/usr/bin/python3 -I tools/browser/field-layout-check "$TMPDIR/fields" \
    --languages en fr --scales 1 1.5 2 --themes light dark night
```

`account-check` uses a temporary Passwords vault. The local site checks
the credentials and verifies the signatures after a passkey button
and a field suggestion. It also tests the default button
on Return and a script that intercepts Return. `wallet-check` uses local
test sockets for Passwords and Phone. It checks login order, cancellation
between pages, a removed login, code rotation and card fields in frames. `otp-check` shows
a generated setup image and checks the decisions in Passwords. The tests
check protected windows on their own headless displays. Keep entered
values, QR images and approval data out of logs and review pictures.

`field-layout-check` changes the scale while Browser is open. It checks
that the focused field appears above the tip, that typing
dismisses the tip, and that the page paints under each Passwords bar.
Its pictures include submenus outside the tile. Use `--layouts third short`
to check narrow and shallow tiles. Pass `--bars` without values for a
shorter check of the field and context menu.

### Check Linux helper restrictions

Run both commands on the same debug build in a test account with
Landlock enabled. Each command starts its own disposable desktop.
It loads an article and an image from each of two loopback sites,
then closes Browser and waits for the whole process tree to exit.

```sh
/usr/bin/python3 -I tools/browser/policy-check
/usr/bin/python3 -I tools/browser/policy-check --broker
```

The first run expects no file brokers. The second requires one
`FileBroker` child per renderer, network service and compositor.
Both runs check every sampled thread in those processes, including
the brokers, for `NoNewPrivs`, zero effective capabilities and more
seccomp filters than Hub inherited. A count cannot tell you what
a filter permits. Review the rules in the pinned
[Linux sandbox](https://github.com/LadybirdBrowser/ladybird/tree/2026.50.2/Libraries/LibSandbox)
and test the installed set under each distribution's normal policy.

Only a debug build in the test desktop accepts the check's
`OLO_BROWSER_TEST_FILES=broker` setting. Browser passes
`LADYBIRD_SANDBOX_DEBUG=1` to that worker and discards its diagnostic
output because it can include file paths. Private windows and Agent
Screens ignore the setting. Run this only on the synthetic pages.
[Ladybird documents the differences](https://github.com/LadybirdBrowser/ladybird/blob/2026.50.2/Documentation/ProcessArchitecture.md)
between the broker and Landlock, including signal and socket access.

### Check typing and composition

Run `/usr/bin/python3 -I tools/browser/input-check "$TMPDIR/typing"`.
On its private desktop, holding E opens the accent picker in a city
field and repeats E in a password field. The check then connects a
test input method to that desktop's Wayland socket. It replaces a
letter in the address field after clearing the composition. A private
field ignores a replacement meant for the previous field and accepts
new text. The page checks the order of composition
events through a zoom change. Browser underlines the Japanese text
until the input method commits it. The input method then replaces an
emoji and the letter after it in one edit. The page switches to
right-to-left text for Arabic and back to left-to-right for French.
The check follows the selection through Cut and Paste and checks that
passwords, codes, payment details and private windows send no field text.

Switching between German, Russian, French and US layouts changes the
characters typed in the last field. The page checks each character and
the key's position on both press and release. During a Wayland key
event, `WindowCx::physical_keycode()` returns the evdev key number.
Browser uses it for `KeyboardEvent.code`. For example, pressing Y on
a US keyboard with a German layout types “z” and sends `KeyY`.

A kit view can call `WindowCx::set_ime_surrounding_text` with a UTF-8
slice and the byte offsets of the cursor and selection anchor. Keep
the whole selection within 4,000 bytes and leave out the text being
composed. Pass `None` to clear the previous offer. The kit clears it
when focus moves. A view that offers text handles
`TextInput::replace_surrounding_text` as one edit. Browser counts the
UTF-16 units in the two spans before sending the edit to Ladybird.
Private windows accept composition without offering any field text.
The page clipboard accepts up to 16,000 bytes of UTF-8 text on Paste.
Cut leaves longer selections in place so the user can still copy
a shorter passage. The byte limit applies before JSON encoding. The
input check pastes a full selection with control characters to make
sure escaping them does not lose a record.

### Check files from Tracker

Run `tools/browser/upload-check --engine chromium` and
`tools/browser/drop-check "$TMPDIR/drop-chromium" --engine chromium`.
Repeat with `ladybird` and a new output directory. Use
`olo-tracker` built in the same profile. The test moves Tracker to the
second headless display. It drops a text file, three files at once and
one HTML file on the Start Page. Only the last one opens. A second HTML
file opens over that page, and on a site the same file brings up the
upload panel. The test then drags two files to a site on the first
display.
The site keeps the files it copied during the drop. The transfer's
[FileList](https://html.spec.whatwg.org/multipage/dnd.html#dom-datatransfer-files)
must be empty after that event. The site also builds an attachment list
in JavaScript and checks that its file input follows additions and removals.
Read the site address above Open, check the highlighted files and
press Open to send them. Cancel leaves the page empty. Browser shows
the full origin, including any nonstandard port, inside the panel.
The window tab can be too narrow to show it.

When an embedded frame opens the picker, the engine identifies that
frame's origin. Browser checks the tab and the engine checks the
document again before sending the files. The test replaces and removes
frames while the panel is open. It also opens an HTML form from disk,
chooses a file from a temporary input and disables an input before
the selection returns. A temporary input still gets its selection
in the document that created it. A disabled input gets a cancel event.

For a Chromium folder request, select a folder and check the site and
file count before clicking **Upload Folder**. Return and Escape both
cancel at the confirmation. Browser skips hidden entries and symbolic
links, keeps the selected folder's relative paths and accepts at most
128 files. A file that changes during preparation cancels the selection.

Chromium also supports sites that use `showOpenFilePicker()` and
read-only `showDirectoryPicker()`. The site gets read-only copies for
the requesting document. It cannot save those handles in IndexedDB,
pass them to another document or write changes back to the originals.
Private windows expose ordinary HTML file inputs and keep origin-private
storage separate. They do not expose local file handles. Run
`tools/browser/handles-check` to exercise these cases.

Browser accepts up to 128 files from one folder in a drop. It prepares
a copy on a worker so a later edit or truncation of the original cannot
change what the page reads. Stop cancels preparation. The renderer receives
the names and read-only file handles. The test reads the files after a
local edit, changes the selection for a file input and navigates away
while the panel is open. Embedded frames cannot receive a drop addressed
to the containing site.

### Check Print Preview

Choose File > Print… on an open page. Use Next Page and Previous
Page to check a break. Save as PDF… keeps a copy on disk. Open in
Viewer… asks where to save it, then opens that copy. In a narrow
window, use the shorter Viewer… button.

```sh
/usr/bin/python3 -I tools/browser/print-check "$TMPDIR/reports"
```

The driver uses PyMuPDF and pypdf to read 20 saved reports. It checks
the page counts, text and margins, the link on the first report and
the ends of all 36 table rows in the second. It opens the last report
in Viewer and turns the page. A private IPP socket reports that the
printer ran out of paper. The retry must send the same PDF. A second
request to the site for a report also fails the check.

### Check full screen and captions

When a page takes the screen, Browser keeps its address, Site
Permissions and **Exit Full Screen** above the page. Press Escape
to return to the article. Selecting another tab also ends the
page's full-screen session. If the window already filled the
screen, it keeps its size. Agent Screens decline full screen.

Run `/usr/bin/python3 -I tools/browser/fullscreen-check "$TMPDIR/trail"`.
The test checks that a page needs a click to enter full screen.
It tries Escape, the page's own control, Exit Full Screen,
app_server's Restore shortcut and a tab switch. Each should leave
the window at its original size.

Open the video menu with a secondary click. Choose a track under
**Subtitles** or turn subtitles off. Browser also follows a page's
selection. It draws WebVTT text over the video in the tab or in
Picture in Picture. It leaves room for the playback controls.
Each cue has its own position, line, width, alignment and writing
direction. The overlay draws text and line breaks. WebVTT regions
and author styles remain unsupported.

```sh
/usr/bin/python3 -I tools/browser/captions-check "$TMPDIR/captions" \
    --video "$TMPDIR/browser-fixtures/ridge.webm"
```

The page starts with an English track and plays through a cue change.
The driver seeks in both directions, moves the video to Picture in
Picture and back, switches to French, edits a paused cue and moves
one of two simultaneous captions. It checks
the lines on screen as well as the events the page receives. Only the
English captions should load before selecting French. A second page
changes the default before the parser closes an audio element and
adds tracks to a video from JavaScript. It checks the
[selection order](https://html.spec.whatwg.org/multipage/media.html#honor-user-preferences-for-automatic-text-track-selection)
and which tracks the server had to send.

### Review an address for Chrome

```sh
/usr/bin/python3 -I tools/browser/handoff-check "$TMPDIR/addresses"
```

The driver compares the confirmations for two sites that share a long
prefix. It checks that the whole site fits before you can approve the
request and that you can read a long address with End and Home.

To try the handoff, set `TSESSION_PROFILE=release` and add
`--chrome-data PATH`. Use a disposable copy of the Olo Chrome data
directory under `$TMPDIR`. The test starts Chrome with a fresh profile.
The server checks which address Chrome requested and whether a cookie
or referrer came with it. The page checks its fragment, form and local
storage. The original tab must keep its draft.

### Try closing two drafts

```sh
/usr/bin/python3 -I tools/browser/close-check "$TMPDIR/drafts"
```

The driver types in two local notebooks. Each page asks before
unloading. It accepts the first question and cancels the second,
then edits both drafts again. It also tries a middle click on a
background tab and Close Other Tabs. Browser keeps the whole group
open until the last page agrees to close.

### Test Ladybird's HTTP cache and request service

```sh
tools/browser/engine-check
```

Run this after `tools/browser/build-engine` in the same environment,
before each release. The check verifies the pinned Ladybird source
against the full patch series and runs the Rust library tests for
`libhttp_rust` and `requestserver_service`. A failure in either suite
fails the check.

A client can stop reading while a second request waits for the same
response. RequestServer keeps up to 224 KiB in its queue. If the cache
is storing the response, the client can catch up from the file while
the transfer finishes. The entry can grow to one eighth of the service's
cache limit or 256 MiB, whichever is smaller. With Browser's 256 MiB
budget, the limit is 32 MiB. The cache discards an oversized response.
The client can still read the bytes already on disk. When the queue
fills again, curl waits for the client.

### Check the HTTP disk cache

```sh
/usr/bin/python3 -I tools/browser/cache-check
```

The sites in a profile share a 256 MiB limit for cached HTTP
responses. The driver fetches 112 MiB of maps from each of three
local sites. It closes Browser after the first two so eviction has
to include sites without a running network process. On the next
restart it checks that the newest map opens without a request and
that all three sites can still read their notes in IndexedDB and
local storage. The driver also reads a Cache Storage entry in the
last page after eviction. This Ladybird revision keeps Cache Storage
in memory. A new window after exit cannot recover its entries, even
when the HTTP cache has room.

In Site Permissions, Clear Site Data removes cached HTTP responses and
their validators for the top-level site in the current session. That
includes requests from embedded frames and workers. Another site that
embeds the same frame keeps its own copy. The page stays open and
can fetch or save data again.

### Check a locked HTTP cache

```sh
/usr/bin/python3 -I tools/browser/cache-lock-check
```

Browser can restart while the previous network process still has
the site's HTTP index locked. At startup and on Clear Site Data,
the new process lets SQLite wait up to 500 ms for the lock. If the
index stays locked, the next request that can use the cache tries
again without waiting. Private windows use only memory.

The check holds the lock through startup and releases it before or
after Clear Site Data. It also tests an ordinary request after the
lock lifts. A failed index delete or file removal must reach Browser
as a failure. After a successful clear and restart, Browser must
fetch a fresh response and send no old `If-None-Match` header.

### Compare web platform results

`tools/browser/platform-check "$TMPDIR/platform"` serves selected
web platform tests from the pinned Ladybird checkout on loopback.
The driver sizes the page to 800 by 600 CSS pixels to match Ladybird's
`test-web`. It clicks in the `TextTrack.cues` and loop playback pages
before their first audible video starts. The manifest lists both pages
and the pages skipped for WebDriver or missing results.

Read `results.jsonl` for each test name, outcome and difference from
Ladybird's checked-in expectations. The driver fails if Browser loses
a pass, changes the list of tests or fails to finish a page. Repeat a
page with `--page` and its path from `run.json`. Check the failures that
both builds have in common before relying on a particular feature.

For example, 16 checks in `scrollParent.html` and
`scrollParent-shadow-tree.html` call `element.scrollParent()`. Both
the pin's `interfaces/cssom-view.idl` and the
[CSSOM View draft](https://drafts.csswg.org/cssom-view/#dom-htmlelement-scrollparent)
define a read-only attribute. Keep those failures in the report until
the test sources change.

## Read and drive a page

Choose Browser for a disposable Agent Screen with the screen command.
Here `$screen` names an existing test screen, `$url` is the local form
and `$id` is the Browser window in the result of `windows`.

```sh
olo-screen browser "$screen" --engine browser "$url"
olo-screen windows "$screen"
olo-screen tree "$screen" --window "$id" --json
olo-screen set "$screen" --window "$id" --role TextInput --name Observer Astrid
olo-screen select "$screen" --window "$id" --role ComboBox --name Direction North
olo-screen click "$screen" --window "$id" --role Button --name 'Record reading'
```

[The screen check](../tools/browser/agent-check) contains the form and
the complete example. Browser keeps the choice with that screen. New
screens still start with Chrome. Each screen keeps its own Browser
profile in its state directory.

Page nodes in the kit tree have commands beginning with `web `. Use
the node's current command as an opaque key. A kit client can invoke
the key alone to click, or append a tab and one of `focus`, `scroll`,
`click`, `select` or `set`. Append a second tab and the value for
`set` and `select`. Read the tree again after a document change.
Browser checks the frame chain and the target when the action arrives.
If a control has moved off screen, scroll it into view and read the tree
again. A protected window withdraws its tree and refuses commands
while it asks for a decision.

Password fields and fields marked for one-time codes or card details
omit their values from the tree. On an Agent Screen, Browser also
draws dots in these fields in the page itself. Browser checks the
field's name, ID, autocomplete purpose and accessibility label again
when they change. A site can still print a value elsewhere on its
page. Check what the page shows before sharing a picture.

A refusal means Browser declined the action. If `olo-screen` says that
Browser did not confirm it, the page may already have applied it. Check
the page before retrying. A click that submits a form can send it twice.
Browser gives the page 1.5 seconds to answer, including checks in any
enclosing frames. The kit allows two seconds for the window to reply to
a page command. The command trace records the key and omits the field
value. A successful `set` can still put that value in the next tree.

## What a restored tab contains

Both engines use the profile's `Library.sqlite` for Browser data.
Ladybird keeps its site data in `Profile/` and Chromium in `Chromium/`.
The library worker records windows, tab order, titles, navigation
entries, scroll positions and reading choices. Opening and
closing an unused Start Page leaves no history database. Pin a Start
Page to keep it in the next session. A blank tab also keeps its place
in a window with other tabs.

If Browser can't write the library, the status line shows the reason.
You can still open saved pages. Browser disables bookmark and history
edits, and tab changes last only in the open window. If the library
needs a newer Browser, use that version to reopen it.

The [address filter](../apps/browser/src/session.rs) applies to local
HTML files and websites. It leaves out addresses with queries,
fragments or paths that look like sign-in links. A `#` or `?` in
a filename stays part of its name when encoded as `%23` or `%3F`.
A private window has a separate Hub and a temporary profile. It writes
no library records and doesn't come back after an upgrade.

Hold the Close Tab shortcut and Browser closes one tab. Release the
keys and press them again to close the next tab. To pause an inactive
page, right-click its tab and choose Sleep Tab. Ctrl+Tab and Ctrl+Shift+Tab
still switch pages after you close the menu.

Restoring a window first opens its selected page. The other tabs can
show their last title without fetching a page. A sleeping tab keeps
its document. For a static article, the compositor can release both
page buffers and draw the article again when you select it. A
discarded tab has to load again. The tab list and the task manager
show each tab's state and what keeps it awake. Keep Awake protects
a tab you expect to need. Close the task manager to stop its process
samples.

The kit keeps the window and the address field alive if an engine
process stops. If an interaction stalls, Wait gives the page more time.
Stop Page abandons that page and may lose unsaved work. After a failed
submission check with the site before submitting again.

For a navigation command on an open page, Browser waits for the Hub
to handle the command. The site can take longer to respond. To check
that distinction, run `tools/browser/fault-check "$TMPDIR/pause" navigation`.
The check suspends its own Hub, invokes Reload without a key press,
chooses Wait and resumes the Hub. The server must see one reload.

An engine can stop while two windows of a profile show its pages. To
check that, run `tools/browser/fault-check "$TMPDIR/windows" windows`.
The check opens Open File in the second window, ends its own engine
and waits for both windows to say so. Open File must still be up. The
check cancels it and reloads the second window, which starts the
engine again, and the first window must still show its notice. Then it
reloads the first window and presses a key in its page.

### Check a running session across upgrades

[The session check](../tools/browser/session-check) opens a named
window with 30 tabs. It replaces a copy of the window executable on the
test desktop and sends the same signal as `olo-session`. The process
must keep its ID, run the replacement and restore the window name and
emoji. The private window must stay closed. The test uses the same
engine throughout. Use `update-check` to switch engine versions.

```sh
/usr/bin/python3 -I tools/browser/session-check "$TMPDIR/reopen" \
    --private --upgrades 1
/usr/bin/python3 -I tools/browser/session-check "$TMPDIR/mixed" \
    --private --duration 15 --video "$TMPDIR/browser-fixtures/ridge.webm"
```

The first run replaces the executable before visiting the background
tabs and again after all 30 have titles. The mixed run switches between
a draft, a clip and an article. It checks that the draft survives each
switch and replaces the executable halfway through playback. Both runs
check that reopening the window loads only its selected page. Keep
`processes.jsonl` with the manifest and the final pictures.

## Follow a frame

1. The window sends input and a viewport through
   [the profile](../apps/browser/src/profile.rs). The profile assigns
   messages to a tab and a generation. Retiring the tab invalidates that
   generation.
2. The worker checks the [adapter](../tools/browser/adapter/Engine.h)
   for its engine. Browser sends the XR24 layouts the compositor can
   read and, when available, its DRM device number. On a desktop or a
   hardware Agent Screen the worker must deliver DMA-BUF frames.
   * Ladybird accepts layouts from version 3 of the Wayland linux-dmabuf
     protocol, which supplies no device number. When the compositor
     names a device, a child process has ten seconds to look up its
     UUIDs in Vulkan. Hub passes them to `ladybird-gpu`. The video
     decoder follows the GPU that draws the page.
   * Chromium needs both the device number and the layouts. It finds
     the matching DRM render node, passes it to Ozone Wayland and
     checks EGL's device before sharing a frame.

   A software Agent Screen or test desktop can explicitly request
   shared bitmaps when the compositor offers no linux-dmabuf interface.
   A failed query or a missing format never authorizes that request.
3. [The page view](../apps/browser/src/page.rs) gives Stage a frame for
   the page rectangle. Stage checks the compositor's device even when
   reusing a cached DMA-BUF. If the engine cannot recover GPU painting,
   sends a bitmap on the hardware path or Stage rejects the buffer,
   Browser explains the failure and offers Reload. The kit still draws
   the toolbar, tabs and panels. When a new page surface takes the
   same space, Stage draws a pixel of the parent so Wayland can apply
   the placement even if the toolbar and tabs stayed the same.
4. The compositor may keep reading a submitted buffer. Return the
   credit when it releases the buffer, including after a tab switch or
   window close. A compositor can also copy a picture, release its buffer
   and report when it showed that picture later.
5. A development build with tracing enabled requests
   [Wayland presentation feedback](https://wayland.app/protocols/presentation-time)
   for each page commit. The trace matches submission, release and the
   display's answer by ticket. A buffer gets a new ticket on every use.
   Private windows and Agent Screens ignore the trace setting.

Browser accounts for its process tree in
[memory.rs](../apps/browser/src/memory.rs). It uses the lowest applicable
memory ceiling and tries to put content in a delegated cgroup. Without
delegation it still samples process memory and responds to pressure.
Record a missing cgroup peak as unavailable. PSS, RSS and GPU allocations
can include the same bytes. Keep them in separate columns.

Browser takes the smallest of installed RAM and the session's
`memory.high` and `memory.max` limits, including those on parent groups.
It budgets half that amount for all its windows, up to 32 GiB. Automatic
allows one WebContent process a quarter, up to 8 GiB. These limits
reserve no memory. A tab can run more than one process, for example
when it embeds other sites. The Hub stops a process over its limit.
Reload starts the page again. If the computer allows a higher limit,
Raise Limit… opens Tabs and Memory with the keyboard on Limit per page.
It sends no address to Preferences.

In Preferences ▸ Browser ▸ Tabs and Memory, Limit per page changes what
the Hub enforces the next time Browser starts. Both private and ordinary
windows use the same setting. The largest choice is three quarters of
the Browser budget left after allowing 96 MiB for the UI and 64 MiB
for recovery, up to 16 GiB. Window ▸ Task Manager shows the limits in
use. On machines without a content group it omits the content peak.

Preferences keeps the saved choice visible when this computer must use
a lower limit. If the next launch will change the limit, it shows both
values. Browser holds a lock on a file in the display's runtime folder
with the current limit in MiB. Preferences watches the file and ignores
it after Browser exits, even if it crashed. Several copies of Browser
can run on one display, each with the limit of its own launch. The
file has the limit of one of them. A copy leaves the file alone while
another running copy holds its lock. It watches the file and writes
its own limit there when that copy exits. A copy that cannot watch the
file says so on standard error and never takes the file over.

At 70% of its budget Browser trims caches and puts idle tabs to sleep.
At 85%, or under system pressure from 65%, it frees eligible hidden
tabs one at a time. It prefers tabs with their own renderer and then the
least recently shown. Tabs in use, including drafts, stay open. If
there is nothing left to free, Browser warns and can refuse to load a
new page. The warning clears below 65%. The kernel can still stop the
content group at its hard limit. The Browser window stays outside it.

A `pagehide` handler can add frames after Browser has unloaded the
existing children. The renderer destroys the remaining local documents
and drops their queued work. It processes them in a loop to keep
deeply nested frames from exhausting the call stack.
`tools/browser/child-unload-check` creates four nested frames during
`pagehide` and posts a message to each. It checks that all four lose
their documents, the two original frames each unload once and the
replacement can still receive a message. Use a signed development set.

Run `tools/browser/page-memory-check "$TMPDIR/page-memory"` with a signed
development set and a test desktop built from the same checkout. It
checks the Hub timer when allocation notifications fail and the notice
in Preferences when the limit changes or Browser quits. It starts a
second copy of Browser and checks that Preferences keeps the first
copy's limit until the first copy quits. It restarts with Automatic
and loads the same 832 MiB survey. It also checks that a reload reuses
an identical downloaded font and that a different face of the same
size takes effect. The renderer compares the validated font bytes with
a recent face in its own process. It still fetches the font under the
page's usual rules.

Run `tools/browser/port-check` with the same setup. A frame receives a
message through a transferred port after its first navigation reuses
the window. The parent then removes the frame and uses a function from
that window to transfer another port. Once the document is gone, the
port alone must not keep the old page alive. The check reloads ten
times with a fresh 12 MiB chart on each load and follows the same
renderer to another page on the site.

### Check which GPU paints a page

On a machine with a render node, check one engine at a time. For an
activated test package with both engines, run

```sh
for engine in ladybird chromium; do
    tools/browser/installed-check --gpu "$store/Current" --engine "$engine"
done
```

For a desktop installation replace `"$store/Current"` with
`--prefix "$prefix"`. The check verifies the worker and adapter in
use, reads the page's pixels at five scales, presses N and checks the
new title and colour. At every step the visible Document in the agent
tree must report `DMA-BUF`. About Browser must show **Compositor GPU**.

To check Chromium's recovery, add `--restart-chromium-gpu` to the
`--gpu --engine chromium` run. After the scale changes, the test
interrupts only the GPU process of that private Browser. It verifies
that the same worker starts a replacement. The next keystroke must
change the page and produce another hardware frame without a resize.
`fault-check` tests Ladybird's separate renderer, hub and GPU service.

`--gpu` sets `TSESSION_GPU=1`. Without either setting the driver creates
a private software desktop and expects **Software rendering** in About
Browser. In a development build the frame trace records `dmabuf` or
`bitmap` with each received ticket. Match the ticket to its presentation
feedback to see which frames reached the display.

Use the staged Ladybird set for the compositor restart checks.

```sh
TSESSION_GPU=1 tools/browser/fault-check "$TMPDIR/restart" gpu-start gpu gpu-limit
TSESSION_GPU=1 tools/browser/navigation-check "$TMPDIR/child" --related-gpu-loss
tools/browser/frame-check
```

The first check interrupts Browser’s own compositor during launch and
after a visible paint. The original page must draw at a new scale and
receive both ends of a keystroke without reloading. After three restarts,
the next failure must give the person a GPU warning. Reload must display
a fresh GPU frame. The navigation check stops the compositor while a new
page waits for its tab. The warning must show that page’s address. Reload
must fetch the same address once and display it from a DMA-BUF.

The frame check asks the Ladybird worker for software frames so it
can read them back. It withholds a release until a replacement
compositor has reused the old bitmap number. The released buffer must
stay separate from the visible one and the next paint must arrive.

To test Ladybird startup without opening a page, run

```sh
tools/browser/gpu-check --startup "$OLO_BROWSER_ENGINE"
```

The check sends two XR24 layouts without a device number, as a version
3 compositor would. It starts Hub in a temporary profile, checks that
the adapter did not force CPU painting and waits for a clean exit.
The release upgrade check runs it after About verifies the installed
engine. A private software desktop alone cannot test this launch.

With a signed development set, run
`tools/browser/gpu-check "$OLO_BROWSER_ENGINE"` for the full
[GPU check](../tools/browser/gpu-check). Its Vulkan driver simulates
two GPUs. The check compares the device given to `ladybird-gpu` with
the system probe's report. It also tests a missing driver, an unknown
GPU and a lookup that crashes or hangs. The simulated faults affect
the lookup only. Hub's helpers load their own working driver.

To check Chromium's device selection and buffer ownership, set
`OLO_CHROMIUM_WORK` to the build directory you used and name the
desktop's actual render node. For example, on a desktop using
`/dev/dri/renderD128`, run

```sh
tools/browser/chromium-gpu-check --node /dev/dri/renderD128
```

To check traffic between two GPUs, use a computer with two GPUs and
a release build. Open a long page, run
the report and scroll the page while it counts. Do the same with the
release before the change, on the same page and display.

```sh
/usr/bin/python3 tools/browser/gpu-report --seconds 30
```

The report says "at least" when part of the time isn't known, as when a
program opened or closed the GPU while it counted.
`tools/tests/test_browser_gpu_report.py` tests the arithmetic with a
made-up `/proc`.

With the desktop on Intel's GPU, `ladybird-gpu` should name a GPU and
its Intel engines should be busy during the scroll. Check that the
visible Document keeps reporting `DMA-BUF`. Play a video and check
that `ladybird-video` uses the same GPU. Check which device files open
at startup and during playback. Engine counters alone cannot show
whether a driver opened a second card to list the available devices.

When the desktop names an Intel DRM device, Browser sets
`VK_LOADER_DRIVERS_DISABLE=nvidia_icd.*` for the Ladybird worker before
its first Vulkan lookup. The filter skips NVIDIA's standard manifests.
Older loaders can ignore it. A renamed manifest or another driver
probing DRM render nodes can still open the second card.

Browser skips this filter if it finds a Vulkan loader settings file
or the launch environment specifies a device or driver. Browser treats
`DRI_PRIME=0` and any nonempty `OLO_RENDER_NODE` as device choices.
The switches `__NV_PRIME_RENDER_OFFLOAD` and `OLO_VULKAN_SOFTWARE`
disable the filter only when set to `1`. Setting either to `0` leaves
the filter in place. Browser keeps driver and layer paths out of the
Ladybird worker's environment.

These switches cannot enable bitmap pages on a hardware desktop.
If only the second GPU offers XR24, Browser explains why it cannot
start GPU rendering and offers Reload. It never retries a hardware
launch in software. On a software screen, Ladybird still probes Vulkan.
Browser uses any known desktop device for the filter and leaves it
out of the bitmap request.

## Release a matched set

The Browser maintainer owns both adapters, the patches and compatibility
results. Olo's release lead owns the signing decision and withdrawal.
Name both people in the release record before offering a build.

1. Review the [upstream releases](https://github.com/LadybirdBrowser/ladybird/releases)
   and [security policy](https://github.com/LadybirdBrowser/ladybird/security/policy).
   Record the supported revision, upstream date, fixes, local patches
   and their owners. Check both Ladybird revisions with `build-engine`
   and `build-engine --previous`. A change to the Hub protocol requires
   reviewing both IPC files, updating the Ladybird adapter and matching
   the protocol hash in the Rust worker. For Chromium, check the CEF
   revision and adapter protocol against the backend registry. Only
   stage the pinned versions.
2. Set `OLO_LADYBIRD_SRC` to the absolute path of the pinned
   `build-engine` checkout, including Git metadata, vcpkg, the WebRTC
   archive and the native build. The default is `$OLO_RELEASE_WORK/ladybird`.
   Keep it unchanged during publication. When the publisher uses a VM,
   it copies all three inputs to the guest disk. The Fedora build
   container mounts its inputs read-only. The builder checks
   Ladybird, vcpkg and the patched WebRTC sources. Staging checks the
   engine pins in the UI, workers and package tool.
   Build Chromium and the extra decoders with the commands above. The
   publisher looks for the results in `$OLO_RELEASE_WORK/chromium` and
   `$OLO_RELEASE_WORK/codecs`. Set `OLO_BROWSER_CHROMIUM` and
   `OLO_BROWSER_CODECS` to use other absolute paths. The publisher
   mounts them read-only and checks their records before signing.
   A missing component stops the release. Review the redistribution
   terms and notices for both engines and the decoders.
3. `tools/publish-release.sh` calls `tools/browser/release-engine` for
   the workspace build. It generates an Ed25519 key for this release in
   the container's private tmpfs. Build scripts running as the same user
   can read the private key until signing finishes.
   Jato gets the 32 public bytes in hex
   through `OLO_BROWSER_SIGNING_PUBLIC`. The script stages the release
   binaries in a new directory with `tools/browser/stage-engine`. OpenSSL
   signs the exact bytes of `Browser.json` and writes a detached 64 byte
   `Browser.sig`. The script removes the private key before running
   `olo-browser-package verify` and also cleans up on failure. Replacing
   either engine later requires a new Olo build. The release record in
   `publish.log` says when the build created and destroyed its own key.
4. To use an external signer, provide both `OLO_BROWSER_SIGNING_PUBLIC`
   and `OLO_BROWSER_SIGNATURE`, the path to the detached signature for
   that exact manifest. A missing or mismatched value stops publication.
   Keep the signer's private key off the builder. In either case Browser
   verifies the signature and each file even when Setup has only the
   archive checksum. The engine key binds the set to the executable.
   It cannot authenticate the Olo download itself.
5. `tools/release.sh` compares the stripped UI copies and runs
   `olo-browser-package verify-release PREFIX` against the assembled
   desktop. Check the input hashes, flags and libraries in
   `share/Browser/build.json` inside the set and the notices under
   `share/licenses`. Review codec and font redistribution for each image.
   Record the manifest digest, installed size and compressed size.

### Install and roll back

Setup and older updaters copy regular files. For `PREFIX/bin/olo-browser`
the store is `PREFIX/share/olo/Browser/Engine`. The file
`Releases/VERSION` contains the SHA256 of the manifest followed by a
newline. Browser uses the Olo version compiled into its own executable
to find `Versions/DIGEST`. It verifies its running executable as well as
the signed set. Each open window keeps its original version even when
an update replaces the desktop executable. The archive has no `Current`
link and keeps both workers inside the signed set.

Older updaters running with umask 0002 create directories with mode
0775. After checking the receipt and signature, Browser removes group
write permission from those directories in its own set. It only changes
directories the user owns and the signed file list requires. The normal
permission and file checks still run before Browser starts either worker.

At [step 3a](HACKING.md#preparing-a-release), the publisher's
`--review` option saves `olo-browser-package` from the same Fedora
build. This verifier contains the release name and public key.
The archive omits it. The review receipt records its SHA-256 and
the archive's digest. Step 4b also tests the installed engines with
software rendering after a direct upgrade.

Check the archive's checksum and unpack it under a short private
`TMPDIR` on disk. Set `verifier` to the saved tool and `prefix` to the
absolute path of the unpacked `olo` directory. To test both engines on
a GPU with the archive's window server and bus, run

```sh
(
    set -e
    unset TSESSION_BUSD TSESSION_GPU
    export TSESSION_TARGET="$prefix" TSESSION_PROFILE=bin OLO_DATA="$prefix/share/olo"
    "$verifier" verify-release "$prefix"
    for engine in ladybird chromium; do
        tools/browser/installed-check --prefix "$prefix" --engine "$engine" \
            --gpu --pictures "$TMPDIR/$engine-pictures"
    done
)
```

Check for [visible DMA-BUF pages](#check-which-gpu-paints-a-page) at all
five scales and after closing About. A headless run on one GPU cannot
test transfers between two GPUs or output on a physical display.
Omit `--gpu` to test software rendering. Add `--https` to visit Example Domain.

To roll back, reinstall the previous Olo archive with its matching Browser
executable, receipt and signed set. Keep each worker and adapter with
its release.
[Cleanup after an upgrade](HACKING.md#old-browser-engines) keeps the
previous version and any set still serving an open Browser.

For a standalone set, download and unpack beside the intended store.
Run `olo-browser-package activate DIRECTORY STORE` on the same filesystem.
The tool verifies the set, moves it into `STORE/Versions/DIGEST` and
replaces the `Current` link atomically. Start `Current/bin/olo-browser`.
After an interruption, verify `Current` before trying again. Pass an
already complete version directory to `activate` with the package tool
built for that version.

Close Browser before reverting an incompatible profile format. Restore
the ordinary profile and library together from a compatible backup.
Keep the newer copy. Never edit `OloProfile` to force an older worker
to read newer data.

For a local rehearsal, run `tools/browser/update-check "$TMPDIR/update"`
with a verified development set and the system Python cryptography
package. The check needs a filesystem that supports reflinks. It signs
two temporary copies with different build records and the same test
key. It interrupts one update, stops a navigation during the first
package check and reloads the same address. It switches versions while
the Start Page is open. On Ladybird's second visit, the check commits
a pending transaction as the replacement Hub opens the profile. It
checks which executables ran and follows each engine's local storage
record through upgrade and rollback. To require the same engine on
both sides, pass `--engine ladybird` or `--engine chromium`.
Repeat with the actual release packages on each target distribution.

### Evidence for a decision

Use `tools/browser/report "$TMPDIR/journeys" --platform "$TMPDIR/platform"`
to read the results for one package. The report counts every journey,
including cases that a stopped driver never reached. It checks the
platform totals against the individual reports. A retry has its own
directory. Keep both reports. The `journey_target` field covers only
the 200 local journeys.

Each short run can cover a different group of drivers. For
example, run `--drivers account reader` in one directory and
`--drivers navigation session` in another. To read both, run

```sh
/usr/bin/python3 -I tools/browser/report "$TMPDIR/forms" --group "$TMPDIR/tabs"
```

Repeat `--group DIRECTORY` for the other drivers. The groups must
agree on the Browser package and executable, source revision, system,
seed and hashes of shared inputs. The report rejects a driver planned
twice for the same browser, even if the first run stopped before
starting it. To check a retry, replace the entire group in the command
and keep the first report.

Keep each run's raw results beside its manifest. Record the distribution
image, hardware, driver, kernel, memory limit, display, scale, power
plan and whether a fallback ran. Keep an explicit list of missing
measurements and the owner of each failure.

| Question | Where to start |
| --- | --- |
| Can a user recover from an incomplete engine or interrupted session? | `about-check`, `session-check`, `private-check`, `close-check`, `fault-check` |
| What stays resident, and why? | `launch-check`, `memory-check`, `pressure-check`, `lifecycle-check`, `reclaim-check` |
| Does a quiet window wake the desktop? | `tools/dev/rest-check --browser` and a scheduler trace |
| Can the display keep up? | `scroll-check` and timestamps from the physical display |
| Does a page paint on the desktop's GPU? | `gpu-check`, and `gpu-report` on a computer with two GPUs |
| Do audio, video and sharing survive switches? | `fullscreen-check`, `captions-check`, `player-check`, `playback-check`, `grid-check`, `permission-check`, `display-check`, `tools/dev/share-check` |
| Does a download resume from the last saved byte? | `download-check` |
| Can Browser complete a sign-in, card form and authenticator setup? | `account-check`, `wallet-check`, `otp-check` |
| Can both a screen reader and an agent use the form? | `reader-check` and `agent-check` |

For a call between two private desktops on one computer, select a
signed development set built with the debug profile and run

```sh
/usr/bin/python3 -I tools/browser/call-check "$TMPDIR/briefing"
```

The pages exchange the offer, answer and candidates in memory over
loopback. Each side asks to use the test camera and microphone. The
test waits for the other side's video and a 500 Hz tone. At each
sample it listens for the tone and records incoming bytes, decoded
frames and the player's presentation count in `samples.jsonl`. That count
comes from `getVideoPlaybackQuality()`. The page also counts video frame
callbacks, records their longest gap and compares the last picture's
media time with the playback clock. Neither count measures physical
display output. The driver checks that incoming bytes, decoded pictures,
player presentations and callbacks continue to increase. It compares
successive RTP timestamps with arrival times across counter wrap.
After ten seconds the driver selects Stop Capture on both desktops. Each
page must see both tracks end and stop hearing the tone before either
peer hangs up.

Use `--seconds` to sample for 5 to 90 seconds. Add `--pause-camera` to disable
the caller's camera before Stop. The receiver should show black video
at one frame per second and then the camera pattern when the caller
resumes. Compare the two arrival times with the RTP interval in
`camera.json`. To test an older caller, pass its development set
and public verification key as `--north FOLDER PUBLIC_KEY`. The
receiver uses the set selected in the environment. The driver records
both manifest digests in `run.json`.

The receiver completes a picture when the next one starts. The first
long gap straddles the switch from camera to black. We compared the
two black pictures that followed. On `042ef59af45f3b71` they arrived
999 ms apart but the RTP interval was 35.556 ms. On `fcc6b4c8b1ed9b2c`
the intervals were 1,000 ms and 1,000.067 ms. The receiver showed
the camera pattern again. Both sides went quiet on Stop.

A short call cannot rule out clock drift. At 30 fps, the older sender lost one RTP
tick per frame. At 538 seconds its video clock lagged by 179.5 ms.
The receiver had decoded 16,168 pictures, but the player had stopped
at 13,265. With the corrected sender in the other direction, the
player showed 16,162 of 16,166 decoded pictures.

The receiver compares each stream's RTP timestamps with local arrival
times. A single late packet leaves the next frame on its original
schedule. Once a second the receiver moves the schedule forward by
the smallest delay shared by the frames in that interval, capped at
2 ms. It starts again when a frame would lie in the future or when
the stream falls more than 500 ms behind. Repeats and out-of-order
packets during playback cannot reset the clock.

With the same older caller (`0cf62373ee49ab9e`) we changed only the
receiving set between calls. After 512.56 seconds, `0da2d7b14a48162d`
had decoded 904 pictures since the previous sample. The player's
counter stayed at 14,401. The last video callback was 30,155 ms old.
On `042ef59af45f3b71` the RTP clock fell 225.667 ms behind arrival
time over 680 seconds. The player presented 20,409 of 20,413 decoded
pictures. At p95 the playing position was 41 ms ahead of the latest
picture. The longest gap between callbacks was 50 ms. Both runs ended
with silence at both receivers.

We also used the same set at both ends for an hour on two 1280 × 800
software displays. The table gives player presentations out of decoded
pictures at each receiver. Both calls passed the tone and Stop checks.

| Set | North | South |
| --- | ---: | ---: |
| `0da2d7b14a48162d` | 108,009 of 108,013 | 108,011 of 108,016 |
| `042ef59af45f3b71` | 108,006 of 108,012 | 108,002 of 108,008 |

Check a short call on two separate machines with their own devices
before signing off on calls.

Use release builds for measurements. Run the memory comparison in both
browsers on the same 30 independent local sites. Record cold and warm
launch separately. Keep the one-tab, ten-tab, thirty-tab and lazy
restore results separate too. Measure the 95th percentile across 30
trials. Test ten one-minute scroll runs at 120 Hz and ten paired
20-minute battery runs. A software-only headless run cannot qualify
hardware presentation, decode or battery life.

### Check transfers in Tracker

Run `/usr/bin/python3 -I tools/browser/download-check "$TMPDIR/transfer"`
for the short check. It pauses a download, reads the expected size from
the open transfer in Downloads, checks the resumed bytes and verifies
that the saved file has no progress marker. It also changes the remote
file before a resume and interrupts another transfer.

The check also covers a finished download's notice. It runs Olo's
own Notifications on the test desktop's bus, with a recorder named
`olo-tracker` beside it, so build Notifications first with
`tools/dev/dev-build -p olo-notifications`. Use the same target and
profile as the [private desktop](#check-a-private-desktop).
The check downloads a file, opens a private
window and closes the ordinary one. It then chooses Show in Tracker on
the notice as an agent does and expects Notifications to
ask Tracker for the file. It chooses the action again after Browser
has quit. It also downloads the file in the private window and in an
agent's Browser, and expects Notifications to hold no notice and no
path for either. A last step answers on the bus as a service that
sends the action to Browser, as an older Olo's Notifications does, and
stands in for a running Tracker. It waits for a third download's
notice, which shows that Browser has kept the first two notices'
numbers. It then sends a click and an action of another name for the
first notice, and Show in Tracker for the second. It expects Tracker
to hear of the second file first, and of the first file once its own
Show in Tracker is sent. The helpers are in
`tools/browser/desktop.py`.

A finished download's notice says which file its Show in Tracker
shows: the `reveal` action carries `--reveal` and the file's whole
path in `x-olo-runs`. Notifications shows that file in Tracker itself.
The button therefore works after the download's window has closed,
after it was used once and after Browser has quit. A click on the
notice brings Browser forward.

Notifications keeps that path with the notice. The path is in
History's file and in the Cleared list's, and `List` and
`ListArchived` give it to an agent as the notice's `runs`. Before, a
download's notice held the file's name and size only. A private
window's downloads and an agent's give no notice, so Notifications
holds no path for them.

Browser also answers a notification service that sends the action to
it, as an older Olo's Notifications does. For that it keeps the files
of up to 100 finished downloads' notices, the latest whose closing it
has not heard of. It answers `reveal` alone. A click on the notice or
an action of any other name shows no file.

Browser writes a partial file named `NAME.ID.UUID.download`. Tracker
shows the final name and kind. When the server gives a total and the
filesystem supports extended attributes, the disk worker writes the
decimal byte count to `user.olo.expected_size` on the open file.
Tracker uses that count to show progress. The worker removes it before
finishing the file. A plain `NAME.download` keeps its original name.

For a 10 GiB transfer, use a scratch filesystem with at least
20 GiB free. The server generates the file one block at a time.
The driver pauses and resumes it, checks the range and validator,
then compares the saved bytes against all 40,960 blocks. It removes
the file after the comparison. The test profile goes away when the
desktop closes.

```sh
export TSESSION_PROFILE=release
/usr/bin/python3 -I tools/browser/download-check "$TMPDIR/transfer" --large
```

Read `large-transfer.json` for the manifest digest, the offset where
the download resumed, the block count and process tree samples. The
steady increase is the median PSS between 20% and 80% of the file
minus the baseline median before the transfer. Keep it within 16 MiB.

### Check first visits and deferred tabs

Use a signed release set. The first command opens one article. The
second opens a group from ten different loopback hosts. It selects the
next two tabs in order and checks that the other seven hosts receive no
article requests, even on close.

```sh
export TSESSION_PROFILE=release
/usr/bin/python3 -I tools/browser/article-check "$TMPDIR/one-article" --tabs 1
/usr/bin/python3 -I tools/browser/article-check "$TMPDIR/group" --tabs 10
```

Each trial starts with a fresh profile. Read `request_ms` for the time
from launch or selection to the server receiving the request. The
article waits for its image and two animation frames before reporting
back. `shown_ms` includes that trip. Measure actual presentation with
compositor feedback. Two trials can catch a long wait or an unwanted
background request. They cannot establish a 95th percentile.

### Measure launches and tab switches

Set `TSESSION_PROFILE=release` and select the signed release set in
`OLO_BROWSER_ENGINE`. For warm launches, compare a fresh profile with
reopening Browser on one test desktop.

```sh
tools/browser/launch-check "$TMPDIR/new-profiles" --case start
tools/browser/launch-check "$TMPDIR/same-profile" --case reopen
tools/browser/launch-check "$TMPDIR/restores" --case restore
```

Each launch starts a new process. Trial zero warms the files and
Mesa shader cache. The next 30 trials count. In `launch.jsonl`,
`spawn_ms` includes the work the test desktop does to launch the
process. Both `visible_ms` and `editable_ms` include that time.
The first ends when the compositor reports a painted window. The
second ends when the address field contains the typed text. Wait for other copies of
the package to exit before measuring restore. See [Fresh boots](#fresh-boots-on-fedora-cloud-44) for
the cold result.

To measure a resident tab, use a release set with the `development`
feature for frame tracing. Run each input method in a new directory.

```sh
tools/browser/navigation-check "$TMPDIR/tab-keys" --wake keyboard
tools/browser/navigation-check "$TMPDIR/tab-clicks" --wake click
```

The check opens two articles on the same site. Before each switch it
uses Sleep Tab on the background tab. It waits for the tab to report
Sleeping and the menu to close. It then selects the tab, checks the
title and page color and verifies the server still has one request
per article. The keyboard run alternates Ctrl+Tab and Ctrl+Shift+Tab.
`switches.json` pairs the input with the first new page picture the
compositor presented. Read `within_150_ms` for the 95th percentile
over 100 switches. Missing presentation feedback invalidates the run.

To trace scrolling, select a release build with the `development` feature.
Use a separate results folder for each workload.

```sh
for page in article list header canvas busy
do
    tools/browser/scroll-check "$TMPDIR/scroll-$page" --workload "$page" --trace
done
```

[The scroll check](../tools/browser/scroll-check) records monotonic
nanoseconds in `frames.csv`. A `hardware` row requires both a hardware
clock and hardware completion. A `presented` row on the headless desktop
uses app_server's target time for the software output. A `discarded`
row records when Browser heard that the commit never appeared. Missing
feedback, a different clock or a lost trace event fails the check.

For each isolated input, `handoffs.json` measures the wait from sending
the scroll to the first displayed page frame received after Browser
handled it. The four lists in `input_phases_ms` divide each wait at
three points. Browser handled the scroll, received the picture and
submitted it to Wayland. On a page with animation, the picture may
have been on its way before the input. Compare the scroll position
and output changes as well.

During continuous input, the check counts refresh intervals with
at least one page frame and the longest gap. It also counts changes on
the whole output. Keep both counts. The toolbar can change while the
page stands still.

For the tab comparison, point `$chrome_data` at a disposable Olo Chrome
data directory under `TMPDIR`. Record the time to stage each copy
separately. Check that `olo/chrome/current/chrome` resolves inside
the copy and matches the version and SHA-256 you intend to measure.
The launcher can update that copy when `olo/chrome/.checked` reaches
24 hours old. A file copy can inherit most of that day. Start with a
fresh timestamp on the disposable copy and leave the installed one
alone. Check both binaries again after each pair.

```sh
tools/browser/memory-check "$TMPDIR/articles" --chrome-data "$chrome_data"
tools/browser/memory-report "$TMPDIR/articles"
```

The sampler reads each thread's counters separately. If a thread exits
during the read, the process still counts. Each trial uses a fresh
desktop. The check stops if the sampler, display server, test image,
package or launcher changes between trials or during a run.

The report pairs trials by number and tab count. It lists missing
or incomplete trials and flags changes to the inputs, including the
script. It checks each process tree against its PSS total and requires
a matching settled sample. It compares the 95th percentiles against
the targets only after 30 complete pairs on independent sites. Read the
results for the measured machine alongside its CPU, governor and
graphics settings. Check the driver version and power source separately.

For a separate run, add `--graphics` to `memory-check`. At each
memory sample the collector reads the open DMA buffer descriptors
in the process tree. It counts each mount and inode pair once across
planes and processes, using the kernel's [file identifiers](https://github.com/torvalds/linux/blob/master/fs/proc/fd.c)
and [DMA buffer sizes](https://github.com/torvalds/linux/blob/master/drivers/dma-buf/dma-buf.c).
The report gives the p95 of the sampled peaks in bytes. A missing
sample leaves that figure blank. A zero means the sampler saw no
exported DMA buffers. Driver allocations can still be present.
`compositor_memfd_sizes` lists mapped spans in bytes and their counts
in Ladybird's compositor. Check those spans when a hidden tab keeps a
large backing store after a resize. They can include other data.
Keep both measurements separate from PSS.

First selection and return both measure the page's response after
two animation frames. The script in the article reports whether it has
run before. A discarded page can reload from cache without sending
another request. The report counts these reloads separately from
requests and excludes them from the wake times for sleeping tabs.
The report gives the peak during loading and settling and a separate
reading after switching back through the hidden tabs. The peak budget
uses the larger reading in each trial. The test takes the return sample
after the last switch so reading the process tree does not space out
the switches. A spike between samples can go unobserved.
Linux can still count pages marked `LazyFree` in PSS. The report
leaves those pages in the total. For a separate comparison, run
`memory-check` with `--same-site --tabs 30` in a new directory.
Each origin gets its own port on one address. Keep this comparison
separate from the 30 independent sites.

Build the engine first, then run the media tests from the directory
that holds Ladybird's WebM samples. The tests decode AV1 and VP9,
switch codecs, check HDR metadata and follow a seek across the
decoder process. A clock the tests can advance one frame at a time
drives the presentation tests. The installed set omits the test program.
Check the log for skipped codecs and unavailable hardware. A suite
can finish successfully when the machine lacks a decoder.

```sh
source_dir="${OLO_LADYBIRD_SRC:-$TMPDIR/ladybird}"
cmake --build "$source_dir/Build/olo" --target TestLibMedia
(cd "$source_dir/Tests/LibMedia" && ../../Build/olo/bin/TestLibMedia)
/usr/bin/python3 -I tools/browser/codec-check "$TMPDIR/codec"
```

The live demuxer tests advance a camera and a microphone for ten
minutes in simulated time. One clock runs fast and the other slow.
The tests reverse the drift, cross a timestamp wrap, delay individual
packets and check the playout times of both streams. A separate
sequence repeats and reorders packets, pauses capture and checks
the first two frames after the pause.

The window check plays five clips from the same directory and seeks
back to the start of each one. It checks the reported dimensions and
samples the pixels in Browser's window. Look for neutral bars in the
8-bit and 12-bit AV1 clips, the landscape in 4K VP9 and the color
changes when a seek takes the VP9 clip from 640 × 480 to 320 × 240.
Add `--h264` for H.264 in MP4, `--hevc` for 8-bit and 10-bit HEVC in MP4 and
`--aac` for two seconds of silent AAC-LC. The Chromium check uses fixed-size AV1 and
4K VP9 streams and checks the dimensions Chromium reports after
applying the pixel aspect ratio. For HEVC it also appends a fragment
through MediaSource and checks the displayed video. For offline checks,
put Chromium's `bear-320x240-v-2frames_frag-hevc.mp4` in `TMPDIR`.
The driver checks its hash or downloads the pinned sample if missing.
Repeat with `--gpu` on a hardware desktop. This requires DMA-BUF
presentation and checks the Main 10 image in the window and on a canvas.

Each ordinary software decoder can reserve 40 MiB for reference
pictures and 16 MiB for output pictures. Browser admits at most
two 64 MiB allocations. When memory allows, one video can use the
256 MiB allocation instead, with four times the space for references
and output. The choice takes account of the frame dimensions, bit
depth and chroma layout when the track supplies them. AV1 uses
the bundled dav1d library directly so Browser can count its picture
allocations. FFmpeg's other software decoders must accept a custom
picture allocator. Browser builds the code that installs the allocator
against the headers for each supported libavcodec version. It checks
both the libavcodec and libavutil versions before accessing those
fields. Without the extra codec component, Ladybird looks for H.264
and HEVC decoders in the system libavcodec.

The display queue holds two frames per stream. The output pool
has five slots so a seek can decode the pictures on either side of
the target while three earlier pictures are still in use. A full
pool wakes the decoder when a slot returns. A picture too large
for a slot fails immediately.

A suspended sink can keep its picture. When Browser gives a decoder
slot to another video, the remote sink releases the current picture
and the next one. A seek while the slot is gone takes effect when
the sink gets a slot again. If a single update replaces several due
frames, the player counts only the last one as presented. The others
count as [dropped frames](https://w3c.github.io/media-playback-quality/).
The display can still discard a page picture after that update.

To check sound against video, use a release set and the private
PipeWire speaker. Give the test its own output directory for each run.

```sh
tools/browser/build-fixtures "$TMPDIR/browser-fixtures" --playback
TSESSION_PROFILE=release /usr/bin/python3 -I tools/browser/playback-check \
    "$TMPDIR/movie" --video "$TMPDIR/browser-fixtures/playback.webm" --hz 60
```

Run the same command with `--mute` and a fresh directory to check
what the speaker plays when the page changes the
[`muted` attribute](https://html.spec.whatwg.org/multipage/media.html#attr-media-muted).
For the first two changes, the video follows that attribute. After
the page sets `video.muted`, the attribute can no longer override the
choice. Only the tones at 1.5, 4.5 and 5.5 seconds should be audible.
The driver records the page values, speaker times and largest clock
step in `mute.json`. Compare that step with the first audible tone.

The 30 second WebM has 1,800 VP9 frames. The 1920 × 1080 page fits
inside a 2048 × 1344 display with the Browser controls visible.
The driver reads the frame number from the squares in the picture at
the start and end of playback. After timing stops, it checks the
picture again after seeking to frames 682, 1,365 and 30.

A flash and a 1 kHz Opus tone start halfway through each second.
The driver compares the nearest video callback's presentation time
with the tone at the test speaker's monitor, allowing for the
reported recording latency. A positive difference means the picture
was late. The run fails if a marker has no sample within 50 ms, if
the difference reaches 80 ms or if the player loses 1% of the frames.

The driver also counts changes to the output that app_server reports.
If there are too few for over 99% of the frames to have appeared, the
run fails even if the page reports no drops. Other parts of the window
can change too. Keep the raw times in `samples.json` and repeat at
`--hz 120`. Add `--trace` to check which page commits reached the output.
Several commits can show the same video frame.

Add `--draw-timings` to record the output draws and the time spent
in each part of app_server's render loop in `timing.json`. The driver
starts the counters before Play and reads them before the final
screenshot. It leaves the periodic heartbeat off. A draw can show the
same picture again, and its duration excludes work the renderer still
has queued when app_server returns.

For a bitmap output, pass `--trace --numbered` to a development build
compiled in the release profile. The receiver reads eleven squares
from one row of each 1920 × 1080 bitmap. A `film` row in `frames.csv`
has the picture number in the third column. The fourth column links
it to a submission and its presentation feedback. The trace stores
no pixels. The driver counts each presented picture once, including
the opening picture if it was on screen before Play. It records missing
numbers, repeats, reversals and unreadable submissions in `result.json`.
For each missing number it records how far the picture got. The
receiver may never have read that number, Browser may have replaced
the frame before submission, or the compositor may have discarded
every commit containing it. If a later commit shows the picture, the
number counts once among the displayed pictures.

The `largest_clock_step` entry compares the change in the player's
clock with the elapsed time between successive video callbacks. A
positive `delta_ms` means the player moved ahead. The two frame numbers
come from the video timestamps at 60 fps. A callback can cover several
frames without either clock jumping.

For each tone it compares the nearest numbered picture's compositor
timestamp with the same monitor sample on the monotonic clock. The
headless compositor supplies a scheduled display time. Measure physical
playback separately on a monitor.

Use the same release set for the article and video comparison. First
exercise both browsers in disposable profiles.

```sh
tools/browser/energy-check "$TMPDIR/practice" --chrome-data "$chrome_data" \
    --video "$TMPDIR/browser-fixtures/large.webm" --practice
```

Use `--rehearse` in a new directory for the full schedule without
a battery. Each browser runs for 20 minutes. Twice it scrolls the
article, plays the video for three minutes, pauses it and returns
to the article. The page reports each scroll direction and the first
new video frame after Play and at five more checkpoints. On the
second Play, a moving clock with a frozen picture fails the check.
Browser must put the hidden article to sleep and return to it without
a reload.

On the reference laptop, fix brightness and radio settings, disconnect
power and keep other activity off the machine. Run one pair at a time,
setting `pair` to each number from 1 through 10. Allow enough charge
to finish both runs. Keep one directory per graphics configuration.

```sh
tools/browser/energy-check "$TMPDIR/discharge" --chrome-data "$chrome_data" \
    --video "$TMPDIR/browser-fixtures/large.webm" --battery --pair "$pair"
tools/browser/energy-report "$TMPDIR/discharge"
```

Run the report after the tenth pair. Each browser starts first in
five pairs. The check reads [Linux battery energy](https://docs.kernel.org/power/power_supply_class.html)
in microwatt-hours at 60 checkpoints. The report rejects missing
readings, charging, suspend gaps, changed inputs and incomplete
rounds. It checks that Browser's median stays at or below Chrome's
and no pair uses over 10% more energy in Browser. Record whether
the driver actually used hardware decode. Keep results from the
headless test desktop separate from physical display measurements.

Test the desktop copy of Browser against the signed engine before
offering the pair. Set `OLO_BROWSER_ENGINE` to the unpacked set and
`desktop` to the unpacked Olo release. The last check in File > About
Browser should verify the set after an interrupted installation.

```sh
tools/browser/about-check "$TMPDIR/desktop-check" --desktop-ui "$desktop/bin/olo-browser"
```

### Measure idle windows

Use the release package. Start the check on its own desktop with
`/usr/bin/python3 tools/dev/rest-check --browser`. The driver takes
three 60-second samples of a static article, minimises Browser, waits
for the tab to sleep and takes three more. For the last three, Terminal
updates its title and text on the same desktop. The output must change
while Browser stays still. On the shared memory path the driver also
counts the compositor's page buffers before and after sleep.

Each row covers Browser and its descendants. The driver reads each
thread's [scheduler counters](https://docs.kernel.org/scheduler/sched-stats.html)
at both ends of a sample. It records CPU time in nanoseconds, time
slices, context switches and the kernel's
[wakeup count](https://github.com/torvalds/linux/blob/master/kernel/sched/debug.c).
A kernel that omits `nr_wakeups` gives `wakeups: null`. To check that
count, use an isolated guest with scheduler statistics enabled. Check
that a timer wakes a control thread before measuring Browser. Leave
the host settings alone.

### Check the installed packages offline

Use a separate, disposable Fedora, Ubuntu or Arch guest for each test.
Verify the distribution's signature and SHA-256 for the image first.
Install the distribution's runtime libraries, a Vulkan software driver,
the Wayland client and server libraries, fonts, keyboard layouts and
Python with Pillow. The test desktop loads EGL as it starts. On Ubuntu
26.04 include `libegl1` and `libgles2` with `libegl-mesa0` and
`mesa-vulkan-drivers`. A minimal image with only the Mesa EGL library
failed to start the desktop because it lacked `libEGL.so.1`.

Bring both signed Browser sets and their matching package tools into the
guest on read-only storage. Include the Olo test desktop and drivers.
Leave the guest's usual security policy in force, disconnect its
network adapter and keep loopback up. Run the checks as an ordinary
user with a private home and `TMPDIR`.

```sh
export TSESSION_PROFILE=release
out="$TMPDIR/switch"
tools/browser/update-check "$out" --packages "$old_tool" "$old_set" "$new_tool" "$new_set"
store="$out/rehearsal/Engine"
digest=$(sha256sum "$new_set/Browser.json" | cut -d' ' -f1)
"$new_tool" activate "$store/Versions/$digest" "$store"
export OLO_BROWSER_ENGINE="$store/Versions/$digest"
tools/browser/installed-check "$store/Current"
tools/browser/policy-check
```

With `--packages`, the update check runs [runtime-check](../tools/browser/runtime-check).
The loader must resolve each executable and library in both copies.
Removing either engine's helper or mixing files from two builds must
leave the original version active. The check switches versions with a
window open. An engine new to the second set starts with empty storage.
Rolling back must recover the first engine's record. Read `run.json`
in the output directory for activation times and visits by engine. The
previous set is active at the end. The next command activates the
candidate for the page and process checks.

[The installed page check](../tools/browser/installed-check) opens
a local file in Browser. It checks the pixels from 1× through 2× in
quarter steps and again at 1×. Pressing N once must change the title
and background. The check waits for every process it saw to exit.
Read the startup warnings even on success. A loader check alone
missed a failure in the software graphics driver on Fedora.

### Measure launches on fresh boots

After installation, restart the guest before each pair. Use one case
per boot and a new output file. Keep the same guest size, graphics
driver, signed set, test desktop and scripts for all 60 boots. Leave
`TSESSION_PROFILE` set to `release` and `OLO_BROWSER_ENGINE` set to the
installed version. Pick either Start Page or the article on this boot.

```sh
tools/browser/boot-check start "$results/start-$trial.json"
```

On a separate boot, run

```sh
tools/browser/boot-check article "$results/article-$trial.json"
```

Each check uses [mincore](https://man7.org/linux/man-pages/man2/mincore.2.html)
to count resident pages in Browser's executables and libraries before
starting it. The count must be zero on the first launch and positive on
the second. This measures the guest's page cache. The host may already
have the guest disk in memory. Both launches use fresh profiles and
separate desktops. Within each pair they share a shader cache.

Start Page measures the first frame and the time until the address
field reports the text the driver typed. The article reports its
second animation frame. The driver then captures the page to check
the background. The capture time makes the latter reading an upper
bound on first paint. After at least 30 pairs per case, run

```sh
tools/browser/boot-report "$results"/*.json
```

The report rejects repeated boot IDs and changed inputs. It prints the
median, p95 and maximum for each case and cache state. A complete run
that misses a budget prints the numbers and exits with status 1.

Record the results of web-platform tests against the upstream pin,
an upgrade during a mixed session and the hardware runs.
Leave DRM, extensions, WebGPU, sync and untested identity providers
off the supported list until they have their own evidence.

### Browser reloads, 17 December 2026

On the same AP News article, ten reloads took one renderer from 609 to
1,518 MiB on `b9bb8914565e488e` and from 612 to 872 MiB with both the
child frame and message port fixes on `b6acfb1c3754b165`. These are
anonymous RSS, shared memory and swap. Both development sets ran at
2× in the release profile. After ten reloads and a same-site navigation,
renderer PSS on the local frame page fell from 200 to 58 MiB and on
the port page from 207 to 60 MiB.

The live article varied between loads. A separate diagnostic run on
`272c00dc85b12e57` showed that much of the remaining growth was
collectable. With the article still open after the tenth reload, the
first requested collection took the renderer from 831 to 627 MiB.
No document destroyed before that reload survived. The two destroyed
documents still reachable at the last check came from frames unloaded
during the final visit. Browser leaves collection to the engine.

### Local results, 15 and 16 December 2026

These development sets ran on Fedora 44, kernel
`7.3.4-200.fc44.x86_64`, on a shared AMD EPYC 9354 with 32 cores,
64 logical CPUs, 251 GiB RAM and the performance governor. The
headless outputs used software rendering. Unless a test says otherwise, the output
was 1920 × 1080 at 1×. Host load varied between runs.
Each identifier is the first 16 digits of the SHA-256 digest of
`Browser.json`. Keep results with the set that produced them.

| Set | Check | Observation |
| --- | --- | --- |
| `0aba90a9084ffcdc` | Browser on `f9fc6d032` | All 200 journeys passed in ten groups, including all 40 essential cases. The first forms run left three untested because the reader check expected access to the focused username. The corrected check verified that Browser withdrew the window before typing. All 15 forms cases passed on the rerun. |
| `0aba90a9084ffcdc` | Web platform | Across 275 pages, 7,635 cases passed and 106 failed. The driver skipped 47 pages. Twenty cases improved against the pinned results and none regressed. |
| `0aba90a9084ffcdc` | Input and calls | An accent replaced the letter after composition. A private field ignored an old replacement and accepted new text. During a camera pause the receiver measured 995 ms between frames by arrival and 1,000.289 ms by RTP timestamp. |
| `042ef59af45f3b71` | Receiver clock | All 200 local journeys passed, including all 40 essential checks. The platform results matched the sender build. |
| `0da2d7b14a48162d` | Sender clock | All 200 local journeys passed, including all 40 essential checks. Standards held at 7,635 passes, 106 failures and 47 skipped pages. |
| `0cf62373ee49ab9e` | Standards | On 275 pages, 7,635 checks passed and 106 failed. Twenty improved against the pin and none regressed. The driver skipped 47 pages. The two latest gains cover default cues and assigning files to an input. |
| `8597d462956f8bba` | Local journeys | All 200 passed, including the 40 essential cases. All 100 separate meetings passed all ten checks, including incoming video and replacing the track. |
| `8597d462956f8bba` | Two desktops | The hour-long check stopped after nine minutes. One peer decoded 904 more pictures in a 30 second interval, but its playback counter stayed at 14,464. Audio and incoming video bytes advanced on both prior samples. |
| `ac89dcf2d6052ebb` | Warm Start Page | Over 30 fresh desktops p95 was 158.77 ms to see the window, 173.53 ms to type in the address field and 78,190 KiB PSS. On one desktop the p95 time to type was 124.70 ms across 30 launches. |
| `ac89dcf2d6052ebb` | Restore | At p95, 30 records cost 4,561 KiB more than one in review and 3,177 KiB more after restoring. Only the selected article loaded. |
| `735ff57960109e58` | Start Page | Two launches left no library database. A pinned Start Page appeared in recovery. Closing an article and keeping an unpinned Start Page left one visit in History and no window to recover. All 195 layout reviews passed. |
| `735ff57960109e58` | Standards | On 275 pages, 7,633 checks passed and 108 failed. Eighteen improved against the pin, including 14 for muted audio and video. None regressed. The driver skipped 47 pages. |
| `e157fd7b95d0be94` | Media and tab switches | All six codec checks passed, including H.264. The captions menu switched languages, hid subtitles and restored them. A 30-tab session released all 800 submitted pictures. |
| `9ed110ba7777b8c2` | Warm Start Page | On 30 fresh desktops the window appeared in 164.51 ms at p95 and the address field accepted text in 191.09 ms. PSS at p95 was 79,321 KiB. Across 30 launches on one desktop the address was editable in 142.05 ms at p95. |
| `9ed110ba7777b8c2` | Restore | The p95 cost of 30 records over one was 4,237 KiB during review and 4,501 KiB after restoring. Only the selected article loaded. |
| `690331fe6ecd5e71` | Local journeys | All 200 passed, including all 40 essential cases. On 275 standards pages, 7,619 checks passed and 122 failed. Four improved against the pin and none regressed. The driver skipped 47 pages. |
| `690331fe6ecd5e71` | Print Preview | All 20 reports kept their text and page counts. Thirteen printed on one page, five on two and two on three. Viewer showed page two of the last report. The retry sent the same PDF. |
| `690331fe6ecd5e71` | Sleep Tab | Ctrl+Tab switched pages after Sleep Tab. Browser restored the page without a request at all five scales in each appearance. All 30 reviews of sleeping and restored tabs and all 90 tiled reviews passed. |
| `690331fe6ecd5e71` | Discard | After 20 minutes the completed upload and worker tabs had been discarded. The server received the file intact. The draft stayed editable. The timer stayed quiet while asleep. Selecting its discarded tab ran the script again. |
| `690331fe6ecd5e71` | Session | After 100 kit upgrades, Browser reopened 30 titles and requested only the selected article. A separate session released all 414 submitted pictures. |
| `456bd9a864df9f62` | Local journeys | All 200 passed, including all 40 essential cases. Four standards checks improved against the pin and none regressed. Of 7,741 checks across 275 pages, 122 failed. The driver skipped 47 other pages. |
| `456bd9a864df9f62` | Navigation | After Stop, Reload requested the original page. Cancelling a visit to another site kept the draft, path and fragment. All 45 reviews of the prompt and the two restored views passed. After a stalled Reload, Wait let the Hub handle the command once. |
| `456bd9a864df9f62` | Engine check | An oversized file failed verification before Browser read its contents. |
| `ac6e566cd7848c04` | Early Stop | The server saw no request before Reload. The same local record survived both version switches. The stopped page and the loading status passed 15 reviews each at five scales in three appearances. |
| `ac6e566cd7848c04` | Close Tab | Holding the shortcut for 650 ms closed one tab. A reload between rounds of editing and playback preserved all 30 tabs. When Browser reopened them, it fetched only the selected article. |
| `ad108667ea990fdd` | Warm Start Page and restore | In 30 runs the address took 613.88 ms to edit at p95, over the 250 ms target. PSS at p95 was 80,918 KiB. The cost of 30 records over one was 5,560 KiB during review and 4,931 KiB after restore at p95. |
| `c5c4d884f3b11d43` | Full screen and display feedback | All 200 local journeys passed, including all 40 essential cases. Across 275 standards pages, 7,619 checks passed and 122 failed. Four improved and none regressed against the pin. The video menu still entered full screen after a six second pause. Escape restored both captions and the article. |
| `888b08997869fbce` | Profile handover | The replacement Hub opened the profile while a transaction held the database for 850 ms. The same document record survived the switch and rollback. |
| `f3f40aaeb99a7841` | Agent Screen pictures | Two different six-character values produced identical password dots. Changing the name, ID, autocomplete purpose or accessibility label of a text field changed both its picture and its role. The tree rejected stale commands across 100 documents. |
| `8cb9eac837fd96f5` | Agent Screens | Browser confirmed a 950 ms click inside a frame. A 2.4 second handler ran once and the CLI reported an unconfirmed action. The Browser command log omitted the typed value. Browser rejected 100 stale commands. |
| `ef08b0f452c079e6` | Paused 10 GiB download | The transfer resumed at byte 673,959,245. All 40,960 blocks matched. Median steady PSS rose from 253,088 to 269,270 KiB, 202 KiB under the 16 MiB growth limit. |
| `dabfd1d0a928fe18` | Local journeys after changing the Chrome prompt | All 200 passed, including all 40 essential cases. |
| `32b893ca42de830d` | Open in Chrome | Browser distinguished two long site names with the same prefix. A narrow window offered only Cancel. Chrome opened the exact reviewed path, query and fragment with an empty form, no referrer and no Browser cookie or local storage entry. |
| `4abc4f2d82eaed3d` | Local journeys | Browser passed 40 of 40 essential cases and 200 of 200 overall. These fixtures use synthetic accounts. |
| `4abc4f2d82eaed3d` | Web platform | On 275 pages, 7,619 subtests passed and 122 failed. Four more passed than in the pinned expectations. No passing subtest was lost. The runner skipped 47 files. |
| `4abc4f2d82eaed3d` | Recovery | Ten rounds of 13 cases passed. The driver verified process exit after each. Wait and Stop Page appeared within 4.58 seconds in all ten stalls. |
| `4abc4f2d82eaed3d` | Tiling | All 1,170 reviews passed across six layouts, five scales, three appearances and 13 languages. |
| `4abc4f2d82eaed3d` | Agent Screens | Across 100 documents Browser rejected every command for the previous document. A second screen opened a fresh profile. |
| `680dc04c899cae6a` | Sharing files | In 12 runs, Cancel shared nothing. A moved form and a replacement frame received no file. |
| `e3e142a4add55f63` | Typing | All 12 runs checked composition, replacement, selection, protected fields, clipboard limits and key positions across four layouts. |
| `73d5100d37915f04` | Cached maps | After the third site loaded its maps, the HTTP cache shrank from 352,327,218 to 234,884,812 bytes. The newest map and the IndexedDB and local storage notes survived a restart. |
| `73d5100d37915f04` | Captions | Both English cues followed the video into Picture in Picture. The video menu switched to French and back. A paused cue updated and disappeared when the page edited and removed it. |
| `ef08b0f452c079e6` | Signed rehearsal, release profile | The manifest covers 373,165,733 bytes. A sorted tar archive compressed to 82,868,802 bytes with Zstandard 1.5.7 at `-19 --long=27 -T2`. |
| `6ff8f2b7010db2a8` | Camera grids after changing the video queue | All eight runs passed again. At 28 videos, peak PSS was 471,649 KiB for 1920 × 1080 and 506,093 KiB for 2920 × 2000. At 40 videos the peaks were 524,317 and 544,639 KiB. The selected video resumed when the grid came back. |
| `d63e7aaa5bdba9b2` | Camera grids | At 1, 2, 28 and 40 videos, at most two 1920 × 1080 videos or one 2920 × 2000 video held decoder slots. Both sizes released every slot within two seconds of hiding the grid. The 28-video runs peaked at 471,753 and 506,907 KiB PSS respectively. The highest sample across all eight runs was 539,264 KiB. |
| `ef08b0f452c079e6` | Close | The window and its helpers exited in all 100 trials. |
| `5d7cb457f76bf3ea` | Close Other Tabs | Across 100 cycles, the largest PSS increase 30 seconds after closing the other 29 tabs was 27,524 KiB over the one-tab baseline. The article stayed open without reloading. The process tree held 231 or 232 file descriptors. |
| `04e8e22366214655` | Shared web fixtures | Browser passed 100 of 100. Olo Chrome passed 98. WebGL was unavailable in Chrome for the drawing and scissor checks on this display. |
| `4d813b25ce4c89cd` | Call on two private desktops | Both receivers saw video and heard the test tone at all 120 samples over an hour. Stop Capture ended both tracks and the tone at each receiver. |
| `d63e7aaa5bdba9b2` | Warm Start Page | Across 30 launches p95 was 77,973 KiB PSS and 395.08 ms to edit the address. The time exceeded the 250 ms target. |
| `d63e7aaa5bdba9b2` | Restore | With no other run using the same package, the p95 cost of 30 records over one was 6,015 KiB for review and 5,935 KiB after restore, below the 16 MiB limit. A separate repeat failed when the profile database was locked. |
| `bea5bb33d0755be1` | Start Page, release profile | In 30 warm launches, p95 was 76,718 KiB PSS and 257.69 ms to enter text. This missed the 250 ms goal. |
| `bea5bb33d0755be1` | Restore, release profile | The p95 increase from one to 30 records was 5,811 KiB in review and 4,812 KiB after restoring. Only the selected article loaded. |

Two earlier sessions ran on private 1280 × 800 desktops. Each round
edited a draft, played a video, resumed the draft and returned to the
article. The table includes the highest PSS sample from each run,
including the final visits to all 29 background tabs.

| Set | Continuous session | Rest between rounds | Rounds | Peak PSS (KiB) |
| --- | ---: | ---: | ---: | ---: |
| `8da92befd951b74c` | 18 h 20 min | 88 s | 734 | 381,053 |
| `ac6e566cd7848c04` | 11 h 45 min | 65 s | 633 | 376,820 |

In both runs the window reopened halfway through, then again after
all 30 tabs had titles. Both times the private window stayed closed.
The server saw no background requests on restore.

A separate run on `042ef59af45f3b71` stopped at 92 min 58 s before
the upgrade. All 84 readings after returning to the article showed
ten processes and 43 window file descriptors. Peak PSS during those
readings was 362,993 KiB. This partial run did not exercise restore.

We ran six calls on pairs of 1280 × 800 private desktops. In four
calls North used `0cf62373ee49ab9e`. Its camera lost one tick per
picture at 30 fps, about 227 ms over 680 seconds. The table gives
the player's presentation count and the decoder count at South.

| Run | Receiver at South | Seconds | Presented / decoded | Observed at South |
| --- | --- | ---: | ---: | --- |
| First | `0da2d7b14a48162d` | 680 | 13,265 / 20,416 | The picture froze while decoding continued. |
| First | `042ef59af45f3b71` | 680 | 20,408 / 20,415 | The latest picture trailed the page clock by 29 ms at the median and 41 ms at p95. |
| Repeat | `0da2d7b14a48162d` | 512.56 | 14,401 / 15,386 | The decoder delivered 904 pictures in the last interval. The last video callback was 30,155 ms old. |
| Repeat | `042ef59af45f3b71` | 680 | 20,409 / 20,413 | The longest gap between callbacks was 50 ms, as in the first run. |

In two hour-long calls North and South used the same build. Both
players advanced at every interval across 121 samples per side.
With the sender fix alone (`0da2d7b14a48162d`) North presented
108,009 of 108,013 decoded pictures and South 108,011 of 108,016.
With both fixes (`042ef59af45f3b71`) North presented 108,006 of
108,012 and South 108,002 of 108,008. In all six calls Stop Capture
ended both tracks and silenced both receivers before hangup.

In the ten-minute simulation with opposing clock drift, the largest
capture time error was 687 µs. The final audio and video playout
times differed by 566 µs with the slow camera and 437 µs with the
fast camera. These tests cover scheduling on one host. They leave
physical speaker and display delay unmeasured.

The earlier dev set `690331fe6ecd5e71` could not open the 8-bit AV1 sample.
Set `8a0d410d2ec87d99` passed all five window checks. A separate
run alternated the short 8-bit and 12-bit AV1 clips over 100 visits. All 100
reached the end, sought back and drew a grayscale picture to a canvas.
A fetch can pause after all the bytes arrive and before the connection
reports completion. The reader now stops at the declared length in
that case.

The same dev set could not play the H.264 MP4 sample. With the
buffer callback built against the matching FFmpeg headers,
`cfec6a24208c964c` used the system libavcodec 62 and passed all six
window checks. This host lacked an HEVC decoder.

In the six-second muted playback test, removing the attribute
left the first audible marker silent on `7fe8599c5361f6c6`.
On `b42b832ac0508e86`, the page reported sound enabled in seconds
two, five and six. The test speaker recorded three tones at
1,473, 4,468 and 5,471 ms.

The 1080p60 playback test used a 2048 × 1344 software output at 1×
and a 1920 × 1080 video. On `6ff8f2b7010db2a8`, we counted 1,277
output changes during one 120 Hz run. In each of 98 samples during
pauses, app_server was waiting on disk I/O. We repeated the test
with `RUST_LOG=error,app_server::state=info,app_server::ipc=info`
to keep startup messages and omit frame logs.

| Output | Player drops in 1,800 frames | Largest absolute offset at the test speaker | Output changes |
| --- | ---: | ---: | ---: |
| 60 Hz | 1 | 7.057 ms | 1,713 |
| 120 Hz | 1 | 7.521 ms | 1,689 |

Both runs missed the display target. By comparison, the older
`04337f3cfa183a75` player reported no drops at 60 Hz, but the
largest offset was 419 ms. It counted frames that a later picture
had already replaced.

We repeated both tests with `--trace` on `ad108667ea990fdd` using the
same log settings. The compositor reported the outcome for every page
commit. None had a physical display timestamp. The screenshots showed
frames 0 and 1,799 at the ends of playback, then 682, 1,365 and 30
after seeking.

| Output | Player drops | Largest absolute offset | Page commits | Displayed | Discarded |
| --- | ---: | ---: | ---: | ---: | ---: |
| 60 Hz | 8 | 15.315 ms | 1,788 | 1,723 | 65 |
| 120 Hz | 1 | 11.066 ms | 1,798 | 1,708 | 90 |

Both missed the display target. A commit can update more than the
video. Feedback counts page pictures and cannot identify each video
frame.

We also played the same clip six times per set and refresh rate,
alternating the order of the sets. In `b42b832ac0508e86`, when two
pictures fall on one tick, the player can hold the second for the
next tick. It does this only during continuous playback and only
within the first eighth of the frame interval, up to 2 ms. A seek
still selects the picture at the requested time.

| Set | Output | Median player drops | Median page pictures shown | Largest absolute offset | Runs meeting all targets |
| --- | ---: | ---: | ---: | ---: | ---: |
| `7fe8599c5361f6c6` | 60 Hz | 4 | 1,731 | 21.898 ms | 2 of 6 |
| `b42b832ac0508e86` | 60 Hz | 1.5 | 1,765.5 | 27.121 ms | 2 of 6 |
| `7fe8599c5361f6c6` | 120 Hz | 1 | 1,711.5 | 15.040 ms | 1 of 6 |
| `b42b832ac0508e86` | 120 Hz | 1 | 1,755 | 18.485 ms | 3 of 6 |

In the worst 60 Hz run on `b42b832ac0508e86`, the player reported
two drops. In that run the compositor discarded 313 of the 1,722
page pictures. Neither set met the display target consistently.

On release set `6bfe056966415de5`, the driver matched each numbered
picture to its own display feedback. Both runs shared the host with
other calls. They missed the 99% target. No numbered picture ran
backwards and every displayed bitmap was readable.

| Output | Player drops | Page commits while playing | Page commits discarded | Distinct pictures of 1,800 | Largest offset from audio |
| --- | ---: | ---: | ---: | ---: | ---: |
| 60 Hz | 1 | 1,789 | 106 | 1,684 | 60.069 ms |
| 120 Hz | 3 | 1,777 | 169 | 1,609 | 45.906 ms |

The opening picture was on screen before Play in both runs. Its
commit falls outside the playback interval. At 60 Hz Browser saw
no number for 10 pictures. The compositor discarded all commits
for 106 more. At 120 Hz these counts were 23 and 168. Browser
submitted every number it saw in both runs. At 120 Hz the next
commit followed a discarded one by a median 15.30 ms, nearly two
refresh intervals.

Eight more plays of the same clip showed a 29.3 to 29.9 ms clock
jump after picture 27. The next largest jump in any run was under
6 ms. We kept all 1,800 video pictures and moved the first tone
from 500 ms to 200 or 800 ms. At both refresh rates the jump followed
picture 9 for the early tone and picture 45 for the late one. All
four runs played all 30 tones.

We then kept the original file and raised the volume at the start,
after two seconds or after four seconds. The jump followed picture
27, 147 or 267 to 268. At low volume throughout, the largest forward
step was 0.11 ms. With `--mute`, the first audible tone falls at
1.5 seconds. After picture 87 the player jumped by 29.696 ms at
60 Hz and 29.775 ms at 120 Hz.

The silent stream had queued 30 ms of sound by the time the mixer
opened the audio device. The first device write played those samples
early. In `1a09c1ea0292a980`, the mixer fills the lead time with
silence. An incoming frame also waits for the next video tick if
the player already has data for that tick.

We alternated `6bfe056966415de5` and `1a09c1ea0292a980` in six pairs
per rate on the same software output. For each play we subtracted
the callback time from the media clock in two windows, 100 to 350 ms
and 650 to 900 ms. The clock step below is the change between the
two medians. The first tone should sound 500 ms after the start
predicted by the first window. A negative offset means it sounded
early. Both columns give medians across plays.

| Set | Output | Pairs outside maintenance | Clock step | First tone offset |
| --- | ---: | ---: | ---: | ---: |
| `6bfe056966415de5` | 60 Hz | 4 | 31.426 ms | −26.081 ms |
| `1a09c1ea0292a980` | 60 Hz | 4 | 1.667 ms | +2.363 ms |
| `6bfe056966415de5` | 120 Hz | 3 | 31.256 ms | −27.326 ms |
| `1a09c1ea0292a980` | 120 Hz | 3 | 2.865 ms | +3.526 ms |

Only two of the 24 plays met every playback target. The counts below
separate the five pairs that overlapped host cache maintenance from
the other seven. A picture is missing at the display when the compositor
discarded every submission of that number. Browser submitted every
number it received. Player drops can account for some of the pictures
missing before Browser. Do not add them to the missing counts.

| Set | Output | Maintenance | Player drops | Missing before Browser | Missing at display | Shown out of total | Worst A/V offset |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| `6bfe056966415de5` | 60 Hz | No | 198 | 602 | 1,322 | 5,276 of 7,200 | 134.739 ms |
| `1a09c1ea0292a980` | 60 Hz | No | 247 | 521 | 1,424 | 5,255 of 7,200 | 89.444 ms |
| `6bfe056966415de5` | 120 Hz | No | 3 | 15 | 543 | 4,842 of 5,400 | 64.296 ms |
| `1a09c1ea0292a980` | 120 Hz | No | 0 | 9 | 262 | 5,129 of 5,400 | 44.781 ms |
| `6bfe056966415de5` | 60 Hz | Yes | 3 | 11 | 97 | 3,492 of 3,600 | 37.292 ms |
| `1a09c1ea0292a980` | 60 Hz | Yes | 3 | 90 | 237 | 3,273 of 3,600 | 1,307.608 ms |
| `6bfe056966415de5` | 120 Hz | Yes | 3 | 34 | 566 | 4,800 of 5,400 | 47.456 ms |
| `1a09c1ea0292a980` | 120 Hz | Yes | 12 | 181 | 538 | 4,681 of 5,400 | 67.208 ms |

In the worst play both page buffers were occupied together for
1,265 ms. The page reported 76 pictures in that interval that never
reached Browser. Outside maintenance at 120 Hz the player in
`1a09c1ea0292a980` reported no drops. Of 271 missing numbers, 262
had reached the compositor. Software feedback records the target
time of the draw. It cannot tell us when a monitor showed a picture.

We checked the draw times in two earlier 120 Hz plays of
`6bfe056966415de5` with app_server's headless logging enabled.
Between the first and last numbered submissions after Play, the
server skipped a refresh whenever the previous draw was still in
progress. We counted those skips separately from the calls to
draw the output. The draw times measure how long the server spent
preparing and submitting the work. The renderer can finish later.

| Play | Refreshes skipped | Output draws | Mean draw time | Slowest draw | Pictures shown of 1,800 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 00:36 UTC | 1,945 | 1,655 | 2.575 ms | 15.253 ms | 1,608 |
| 00:38 UTC | 1,703 | 1,894 | 1.559 ms | 8.006 ms | 1,798 |

Both counts of pictures include the one shown before Play. In the
first play even a different choice of picture at each draw could
have shown at most 1,656 pictures. Passing requires at least 1,783.

We then tried nearest sampling for opaque page bitmaps drawn at
their original size on whole pixels. All 23,507,190 page pixels
matched the linear filter across five scales and three themes. The
two-thread software renderer played one 1,800-picture film per row.
The last row kept the linear filter and tried presenting a blocked
picture if a buffer came back in the first half of the same refresh.

| Output | Filter | Player drops | Film pictures shown | Mean output draw | Largest absolute offset |
| --- | --- | ---: | ---: | ---: | ---: |
| 60 Hz | Linear | 0 | 1,799 | 761 µs | 43.356 ms |
| 120 Hz | Linear | 0 | 1,799 | 403 µs | 27.102 ms |
| 120 Hz | Nearest | 0 | 1,800 | 385 µs | 31.124 ms |
| 60 Hz | Nearest | 1 | 1,785 | 875 µs | 45.519 ms |
| 60 Hz | Linear with retry | 1 | 1,796 | 894 µs | 39.866 ms |

All five plays met the target. Neither change improved the 60 Hz
result, so we kept the linear filter and the original buffer return
path. A short pass does not resolve the misses under load above.

On a 1280 × 800 software output, two plain articles shared one
origin. Over 100 switches, the driver put the other tab to sleep,
selected it and checked its color. The server saw one request per
article. The intervals below start before the driver sends the input
and end at the first presentation of a new page picture. Mouse runs
include moving the pointer. On the earlier build the keyboard run
stayed on Lake after choosing Sleep Tab on North.

| Release set | Input | Wake time, p95 | Longest |
| --- | --- | ---: | ---: |
| `ab666ee8bbd380b1` | Click | 106.569 ms | 107.682 ms |
| `9ed110ba7777b8c2` | Click | 107.091 ms | 107.524 ms |
| `9ed110ba7777b8c2` | Ctrl+Tab and Ctrl+Shift+Tab | 55.532 ms | 80.850 ms |

In separate dev runs with both pages awake, the compositor had four
shared buffers of 2,293,760 bytes each. With one page asleep the count
stayed at four in `456bd9a864df9f62` and fell to two in `690331fe6ecd5e71`. Some
buffers had no resident pages, so their size alone does not measure
the change in PSS.

Release set `9ed110ba7777b8c2` ran on the host and in an offline
Fedora Cloud 44 guest with two CPUs and 3,328 MiB of memory. Both used
a 1280 × 800 software output. Each run followed all seven processes
through three 60-second samples per case. The cases were a static page,
a sleeping tab and the same tab with Terminal redrawing. All samples
recorded zero Browser CPU nanoseconds, time slices, context switches,
ticks, page requests and frames. The sleeping page released both shared
buffers.

The host omitted the wakeup count. We enabled scheduler statistics
inside the guest on kernel 6.19.10-300.fc44.x86_64. A control timer
registered one wakeup. Browser and its helpers registered none in
any of the nine samples. Terminal needed `olo-termd` to run its script.
We added the missing program and repeated the last case on the same
guest. Its output changed 1,053, 1,046 and 1,087 times in those samples. The host
output changed 1,053, 1,133 and 1,106 times.

We ran two separate comparisons on 30 sites with distinct loopback
addresses. Each set had 30 pairs at each tab count. The comparison
browser was managed Chrome 159.0.8154.58 (`092687bd554ab598`). Its
executable changed during the first attempt. We excluded incomplete
pairs and results with a different executable. We finished each
series with private copies of the original inputs and checked their
hashes before and after each new pair. Staging the copies, including
the version check marker, took 89.83 ms for the first series and
89.89 ms for the second. These times sit outside the page timings.

The table gives p95 for each browser in its own series. The peak
includes the sample after returning through the tabs. Selection
measures the first visit to each background tab. Return measures
a second visit after six minutes. The timings end at the page's
report after two animation frames.

| Browser set | Program | Tabs | Settled PSS (KiB) | Peak PSS (KiB) | First article (ms) | Selection (ms) | Return (ms) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `ef08b0f452c079e6` | Browser | 1 | 288,897 | 301,483 | 4,990.88 | | |
| `ef08b0f452c079e6` | Chrome | 1 | 484,812 | 521,737 | 5,058.28 | | |
| `ef08b0f452c079e6` | Browser | 10 | 478,598 | 688,110 | 8,932.25 | 951.76 | 38.77 |
| `ef08b0f452c079e6` | Chrome | 10 | 665,059 | 708,637 | 6,922.35 | 36.65 | 41.15 |
| `ef08b0f452c079e6` | Browser | 30 | 884,117 | 1,259,571 | 12,065.76 | 2,134.78 | 33.11 |
| `ef08b0f452c079e6` | Chrome | 30 | 897,237 | 987,082 | 8,803.29 | 44.35 | 36.40 |
| `9ed110ba7777b8c2` | Browser | 1 | 306,008 | 314,750 | 2,335.49 | | |
| `9ed110ba7777b8c2` | Chrome | 1 | 491,260 | 523,601 | 1,294.59 | | |
| `9ed110ba7777b8c2` | Browser | 10 | 492,886 | 701,928 | 6,839.73 | 260.26 | 33.24 |
| `9ed110ba7777b8c2` | Chrome | 10 | 665,093 | 713,957 | 2,050.66 | 31.84 | 34.77 |
| `9ed110ba7777b8c2` | Browser | 30 | 890,405 | 1,287,020 | 1,313.43 | 227.28 | 32.57 |
| `9ed110ba7777b8c2` | Chrome | 30 | 902,722 | 999,592 | 1,663.98 | 33.23 | 36.30 |

Both Browser sets met the settled memory, peak memory and sleeping
tab budgets. Each resumed all 1,140 sleeping tabs without reloading
or asking the server for the article again. First visits cost more.
Browser deferred those loads until selection. Both sets exceeded
1.5 seconds at p95 on the first article with one tab. At 30 tabs
Browser used more memory than Chrome at peak in both comparisons.

Eight pairs in each series overlapped reported maintenance. Excluding
those pairs left 27 and 26 pairs at 30 tabs. In that subset the p95
return took 33.15 ms in `ef08b0f452c079e6` and 36.68 ms in Chrome.
In `9ed110ba7777b8c2` it took 32.33 ms and 36.09 ms respectively.
Host load varied between the series. Use each set's own Chrome runs.

Two shorter release trials compared `467cea97716b59ac` with
`a8ad0a0710d9cfb9`. The latter starts engine verification alongside
profile setup and sends the current page size when a deferred tab
opens. Both builds verified the signed set before starting the engine.
They opened ten local articles and selected the first three. The order
reversed for the second pair. Times in milliseconds include loading
the image and reporting back after two animation frames.

| Build | First article | First switch | Second switch |
| --- | --- | --- | --- |
| `467cea97716b59ac` | 1,523 and 961 | 117 and 667 | 136 and 115 |
| `a8ad0a0710d9cfb9` | 774 and 1,188 | 150 and 116 | 117 and 117 |

The other seven hosts saw no requests. A separate `article-check`
on `a8ad0a0710d9cfb9` recorded 2,807 and 1,097 ms opening a single
article. With ten tabs the first article took 570 and 928 ms. The
first switch took 2,335 and 232 ms. In the slower switch the server
waited 2,266 ms for the request. The one-minute host load averaged
between 115 and 126 at launch. The 1.5 second p95 target is still open.

With 30 articles on different ports at the same loopback address,
`9ed110ba7777b8c2` kept 30 renderers and two network processes.
After six minutes, 29 tabs slept and one was active. PSS was
781,158 KiB. The sampled peak including returns was 1,153,632 KiB.
On the same pages, managed Chrome used 860,196 KiB after six
minutes and peaked at 955,786 KiB. Each browser fetched each article
once. This was a single pair. The 30-site test uses a different
address for each site.

Measure restore alone. When another copy of `d63e7aaa5bdba9b2` played
video during some runs, p95 after restore rose to 64,536 KiB over one
tab. The start time was 356.29 ms at p95. Starting and stopping another
copy changes how Linux divides shared library pages between processes.
That can change the PSS difference between two launches even at the
same RSS.

In a shorter comparison, six pairs alternated the order of
`bea5bb33d0755be1` and `5da17e97de5ef516`. Both opened all 30 articles
once. After 16 seconds on the last article, the driver revisited
each earlier tab. Median sampled peak PSS including those returns
fell from 1,377,207 to 970,270 KiB. Use the six-minute runs for
the sleeping-tab budget.

For release set `ef1ebc36f8ab1d5b`, each workload ran ten times
for 60 seconds. Each run requested 7,200 changes on a headless
120 Hz output. Count one change at most per interval. All five
workloads fell short of 99% coverage. The latency column comes from
50 separate inputs on the same page. It ends at a software output
change. The traces recorded a release for each of 368,600 buffer
commits across the five workloads.

| Workload | Intervals with a change out of 72,000 | Longest gap in intervals | Input to change, p95 |
| --- | ---: | ---: | ---: |
| Article | 68,858 | 35 | 18.958 ms |
| Long list | 67,892 | 160 | 19.963 ms |
| Fixed header | 67,531 | 163 | 18.900 ms |
| Animated canvas | 71,242 | 137 | 19.922 ms |
| Busy script | 66,390 | 233 | 18.426 ms |

Release set `ad108667ea990fdd` requested Wayland presentation feedback
for each page frame. The software display reported 348,398 presentations
and discarded 3,338 commits. All 351,736 buffers came back. Browser held
at most two at once. The table counts intervals with a page presentation
across ten new one-minute runs per workload. Only the fixed header
met 99% in every run. Every workload missed the 25 ms latency target.

| Workload | Page intervals out of 72,000 | Runs at 99% | Input to presentation, p95 |
| --- | ---: | ---: | ---: |
| Article | 67,986 | 0 | 33.534 ms |
| Long list | 68,793 | 3 | 26.877 ms |
| Fixed header | 71,957 | 10 | 25.179 ms |
| Animated canvas | 69,831 | 3 | 25.349 ms |
| Busy script | 69,018 | 1 | 25.161 ms |

For the article's 50 isolated inputs, p95 was 11.526 ms from input to
scroll handling, 7.546 ms from handling to receipt of the picture,
0.318 ms to submit it and 15.629 ms from submission to the target time
on the software display. These percentiles can come from different
inputs. None of these runs measured a physical display.

### Offline installation results

Each test used its own x86-64 KVM guest with two virtual CPUs,
3,328 MiB of RAM and loopback only. The guest ran Olo as an
ordinary user on a private Wayland display. We checked each image
against its distributor's signature and SHA-256 before booting.

| Image | SHA-256 before boot |
| --- | --- |
| [Fedora Cloud 44, build 1.7](https://dl.fedoraproject.org/pub/fedora/linux/releases/44/Cloud/x86_64/images/) | `28680fe5b371a5a82ebf43a31926e086a168e59949d03969c5093e7071f90b7f` |
| [Ubuntu Server 26.04.1 LTS](https://cloud-images.ubuntu.com/releases/26.04/release/) | `3deac6366b7ab3a2f0c60e96292362ec707ea245c8a5d3cbdff02f5afaa6f1c0` |
| [Arch Linux cloud image, 15 December](https://geo.mirror.pkgbuild.com/images/latest/) | `3de1de012f79d1a1f7b06be245563f37074f02502361016419e3dcb35e64cb29` |

The candidate `ef08b0f452c079e6` used the release profile with a
temporary public key compiled in. The rollback set
`5d7cb457f76bf3ea` used the release profile with the development
feature and its own test key. Both package tools checked the signature
and all file hashes. A public release needs the release lead's signature.

On all three systems the loader resolved all symbols in 25 executables
and libraries in each set. The installer rejected a missing Hub and a
substituted window executable. The same local storage counter advanced
from one to three across upgrade and rollback. The installed candidate
opened a file, drew the article at all five scales, returned to 1×
and changed the page on a single keypress. The process check covered
the renderer, network and GPU helpers and saw all nine processes exit.

* Fedora Cloud 44 ran with SELinux enforcing. With the original Mesa
  26.0.3 and LLVM 22.1.1, LLVM stopped on `X86ISD::MGATHER` before the
  window opened. The same package passed with Fedora's Mesa 26.2.8
  and LLVM 22.1.8 updates.
* Ubuntu Server 26.04.1 ran kernel `7.0.0-48-generic` with AppArmor
  enabled, Mesa 26.2.4 and LLVM 22.1.2.
* Arch Linux ran kernel `7.3.8-arch1-1` with glibc 2.44, Mesa 26.3.1
  and LLVM 23.1.7. The guest checked its clock against host UTC before
  ending the wait for network time. Fontconfig warned about unfamiliar
  constants and attributes in the distribution's font configuration.
  The page test does not check which fonts it chose.

The two minimal images lacked the accessibility bus. The screen reader
checks ran separately. Ladybird also logged messages to closed
compositor connections as windows closed. The exit checks found no
remaining processes.

### Fresh boots on Fedora Cloud 44

The guest ran kernel `6.19.10-300.fc44.x86_64`, with SELinux enforcing,
two virtual CPUs, 3,328 MiB RAM, Mesa 26.2.8 and LLVM 22.1.8. QEMU
ran at low priority on the shared host. The software display used
1920 × 1080 at 1×. Each row covers 30 distinct boots of the signed
set `ef08b0f452c079e6`. The first launch saw zero resident pages of
Browser's executables and libraries. The warm launch used a new
process and profile on the same boot.

| Elapsed time from launch | Cold median | Cold p95 | Warm median | Warm p95 |
| --- | ---: | ---: | ---: | ---: |
| Enter text on Start Page | 1,720 ms | 4,780 ms | 178 ms | 306 ms |
| See the local article in a capture | 9,436 ms | 17,039 ms | 2,170 ms | 16,133 ms |

These results miss the launch budgets. Start Page PSS reached
121,583 KiB cold and 105,592 KiB warm, both over 96 MiB. In a
separate trace the first launch read 414 MiB before the worker
started. The package check read the 61,169,208-byte window executable
twice. Browser now counts the copy in the signed inventory once and
checks another executable separately when launched from outside the set.
In three host launches apiece, the window process reported 414 MiB
read before worker startup with `04337f3cfa183a75` and 356 MiB with
`d63e7aaa5bdba9b2`. These are bytes read through system calls, including
cached data. The fresh-boot numbers above predate that change.

We simulated two power cuts with Browser open on the same guest.
We stopped the virtual machine immediately after switching
the active version back to `5d7cb457f76bf3ea`, then again after switching
to `ef08b0f452c079e6`. After each boot, the selected version verified
and reopened the original profile. Both notes survived. Restoring the
two tabs requested only the selected article until we chose the other.

The Browser maintainer still needs results on consenting sites,
the reference laptop and the low-memory machine.
We still need hardware measurements of presentation, GPU memory,
decode, mixed graphics, scheduler wakeups and battery use. Repeat the guest
checks and signed update drill with the proposed release, including
any changes since the rehearsal. The volunteer trial must finish
before the lead can consider changing a default.

### Keep an optional build serviceable

Check upstream daily and qualify updates weekly. Allow 24 hours to
ship a critical fix and seven days for a routine one. If the team
cannot meet the deadline, stop recommending the affected version.
Withdraw an unsafe build and offer a supported set or an explicit
return to Chrome. Tell volunteers how to reach the release lead and
how to recover their previous choice before enrollment.

Ask volunteers before collecting reliability data. Count launches
through normal exit and classify unexpected Browser or helper deaths
as failures. Exclude deliberate fault injection. Record the sample
size, crash-free share and confidence interval. Do not include URLs,
page contents, form values or personal file paths. Voluntary crash
reports alone do not give the number of sessions.

The report accepts an optional `--cohort FILE` with totals that the
coordinator has counted locally. Use one JSON object per package.
Set `set` to the manifest digest and `days` to the number of full days
observed. Count all launches in `launches`, including deliberate fault
tests in `injected`. Of the remaining sessions, count a clean exit in
`normal` and a session with one or more unexpected deaths in
`unexpected`, even if the window recovered. Count each launch once.
The report subtracts injected cases, rejects extra fields and leaves
the rate and 95% Wilson interval out if any outcomes are missing.
Browser collects none of these counts on its own.

Keep Browser optional until there are at least 30 days and 10,000
opted-in sessions with at least 99.9% crash-free, all other checks pass
and the lead approves a separate change. For unclaimed links allow at
least seven days each at 5%, 25% and full availability. Keep explicit
choices intact. A critical regression stops the rollout. Agent Screens
need their own decision.
