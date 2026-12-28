# Build or change a game

To open a game or use **New App…** at the bottom of Deskbar’s O menu,
the user must turn on **Enable OTalk** in **Preferences ▸ Experimental**.
Source checks and previews with the client work with the switch off.

If you received a New App request, edit the starter in its `source`
directory. Keep its manifest ID, name, publisher and version. Run the
`preview-app` and `submit-app` commands in the request. The person
reviews the playable preview and decides whether to create the app.

To change a running game, right-click its title tab or its app in
Deskbar. Choose **Change Game → Ask for a Change…**. Olo shows
**Change Game** when the current view has a visible `Playfield`.
If the title screen has none, use **Change App → Ask for a Change…**.
An agent answering that request should read the installed game and
return a checked draft. See “Reply to a player” below.

## Start with one interaction

This game moves a boat one space per press. Collect the ring and sail
back. The ring stays gone until you reset. The game needs no timer or file
access. For a standalone example, set `otalk` to the installed
executable, `work` to a private working directory and `profile` to a
fresh absolute profile path. Create a starter in a new directory.

```sh
"$otalk" create Tidepool local "$work/Tidepool"
```

Replace `app.otalk` with the following source.

```otalk
app Tidepool {
    title "Tidepool"
    state lane = 0
    state collected = false

    action sail(by: Int) for line boat.ring {
        lane = max(0, min(4, lane + by))
        if lane == 3 { collected = true }
    }

    on key(k) for line boat.ring {
        if k.again || k.ctrl || k.alt || k.super { return }
        if k.name == "Left" { sail(-1) }
        if k.name == "Right" { sail(1) }
    }

    view for line boat.ring {
        Panel {
            Toolbar {
                Text("Fetch the ring", id: "goal", style: .heading)
                Text(if collected { "1/1" } else { "0/1" }, name: "Score", id: "score")
            }
            Playfield(world_width: 320, world_height: 180, id: "bay", name: "Bay") {
                if !collected {
                    Sprite(image: "ring", x: 195, y: 104, w: 26, h: 26,
                        id: "prize", name: "Ring")
                }
                Sprite(image: "boat", x: 24 + lane * 56, y: 104, w: 32, h: 24,
                    pixels: ["...0....", "...01...", "...011..", "...0....",
                             "02222220", ".000000."],
                    palette: [#18314f, #ffef99, #fb563b],
                    id: "boat", name: "Boat", value: "{lane}")
            }
            ActionBar {
                Button("Reset", id: "reset", press: () => {
                    lane = 0
                    collected = false
                })
                Space()
                Button("Left", id: "left", press: () => sail(-1))
                Button("Right", id: "right", press: () => sail(1))
            }
        }
    }
}
```

Replace `spec.md` and `checks.otalk` too. The same rule ID connects
the explanation, the action and the check.

```markdown
# Tidepool
Sail five spaces across the bay.

## How it plays
- Move with Left or Right. Collect the ring once per trip. Reset returns the boat and ring to the start. {boat.ring}
```

```otalk
check boat.ring "Collect the ring once, then reset" {
    click("Left")
    expect screen.text("boat") == "0"
    press("Right", times: 3)
    expect screen.text("Score") == "1/1"
    expect !screen.has("prize")
    click("Left")
    click("Right")
    expect !screen.has("prize")
    resize(330, 207)
    click("Reset")
    expect screen.has("prize")
    expect screen.text("Score") == "0/1"
}
```

Replace the old captions in `catalogs/en.json`. Use the same keys in
translations. Keep the labels on moving objects independent of position.

```json
{"goal.content":"Fetch the ring","score.name":"Score","bay.name":"Bay","prize.name":"Ring","boat.name":"Boat","reset.label":"Reset","left.label":"Left","right.label":"Right"}
```

Check the package. In a disposable profile, install it and use the ID in
`manifest.json` for `$app`. For a New App request, stay in its staging
profile and use the request’s commands instead.

```sh
"$otalk" --profile "$profile" check-source "$work/Tidepool"
"$otalk" --profile "$profile" install "$work/Tidepool"
"$otalk" --profile "$profile" open "$app"
```

## Draw sprites in world coordinates

`Playfield` fits the visible part of the world into its available
space, preserving its proportions. The origin is at the top left.
Positive `x` goes right and positive `y` goes down. `camera` is the
world coordinate at the left edge. Leave it at zero for a fixed board.
With `world_width: 640` and `camera: 200`, the field shows x from 200
to 840. Give each sprite its world position. The renderer subtracts
the camera once. Keep collisions in world coordinates too.

Give each world dimension a value from 1 to 65,536. Keep the camera
and sprite coordinates between −1,000,000 and 1,000,000. Each sprite
dimension can range from 1/1024 to 65,536 world units.

Put `Sprite` directly inside `Playfield`, in paint order. Later sprites
cover earlier ones. `x` and `y` locate the top left of the sprite.
`w` and `h` are its positive width and height in world units. A sprite
is drawn as an image. Give it a stable `id`, a spoken `name` and,
when useful, a `value` such as the player’s position. Use `hidden: true`
for scenery that should be drawn but omitted from checks and the
accessibility tree. `away: true` also removes it from the picture.
For a long course, create only the sprites near the visible interval.
Even a sprite outside the camera or marked `away` uses the view’s
sprite budget. The renderer paints a landscape first. For a different
background, draw it as the first sprite. This one stays in place as
`start` moves the camera.

```otalk-fragment
Playfield(world_width: 320, world_height: 180, camera: start, name: "Harbor") {
    Sprite(image: "water", x: start, y: 0, w: 320, h: 180,
        pixels: ["0", "1", "2"], palette: [#93d9ef, #3583a7, #245479],
        hidden: true)
}
```

* The built-in images are `sam`, `toaster`, `ring`, `toast`, `spark`,
  `flag`, `dune` and `shelf`. A ring turns through frames 0 to 3.
  The toaster and flag alternate between 0 and 1. Sam uses 0 at rest,
  1 and 2 while running, 3 in the air, 4 on landing and 5 at the finish.
* To draw your own image, give it a descriptive `image` name, `pixels`
  and `palette`. Each row is a string of equal length. A dot is
  transparent. Each hexadecimal digit selects a palette entry starting
  at 0, so `a` means entry 10 and `f` means entry 15. The boat uses
  eight columns and six rows, enlarged to 32 by 24 world units.
* Give each grid **1 to 64 columns and 1 to 64 rows** and its palette
  **1 to 16 colors**. Every index must exist in that palette.
  A view can draw at most **512 sprites** and **32,768 pixel cells**.
  Count transparent cells too. Eight full
  64 by 64 grids use all 32,768 cells. Changing `w` or `h` does not
  change the grid cost.
* `flipped: true` mirrors the image horizontally. To animate custom
  art, choose a different list of `pixels` for each pose. `frame`
  selects poses in built-in art. For instance, a turning ring can use
  `frame: floor(tick / 9) % 4`.

Set `landscape: false` when the game supplies its own sky. Use
`framed: false` with it to draw a small, unframed image on a panel.
In Sam, the three hearts in `lives` share a tiny playfield. The half
heart fills one side of a heart sprite. Its group still reports the
number of hearts to checks and agents.

## Sound and About

Use `tone("triangle", 330, 520, 90ms, 0.26)` in an action or task.
It slides from 330 to 520 Hz. Choose `sine`, `triangle`, `square`,
`noise` or `reed`. Frequencies range from 35 to 8,000 Hz. Volume
ranges from 0 to 1. A tone lasts 1 to 1,200 ms. Use `delay: 90ms`
to start a second note after the first one. Delay can range from
0 to 1,200 ms. Up to 16 voices can start in one turn.

Use `quiet()` to stop the window’s sounds and cancel delayed notes.
Keep the player’s mute choice outside the sound definitions so a
replacement tune respects it. The active window plays only after
a successful action and render. Losing focus stops playback.
Use `sounds.count()` in a silent check to test the requested voices.
Previews, failed changes and saved checks never open a sound device.

File > About runs `on about` when the app defines it. Sam pauses, shows
`dedication()` and returns to the same run on Back or Escape. Test
the command with `about_app()`. The portrait uses
`Preview(token: "assets/sir-samwise.png", name: "Portrait of Sir Samwise")`.
List the PNG in the manifest’s `assets` array. The path names a file in
the current package or its active layers. A preview cannot use this
path to read the computer’s files. Keep each dimension within 4,096
pixels and decoded pixels within 16 MiB per image and 32 MiB per window.

## Move while a key is held

Use `on key(k)` and `on key_up(k)` to set and clear direction flags.
Use the same action for a button and its keyboard shortcut. A sprite
has no individual click handler in the renderer. Test pickups, impacts
and landings in the movement action, then draw the resulting state.

Sam uses a task that takes one step after `wait(16ms)`. Start one task
when play begins. A generation counter distinguishes the current run
from a task still waiting when the player paused or restarted. This example
shows the timer and the key state it clears.

```otalk-fragment
task run(turn: Int) for line sam.pause {
    while generation == turn && mode == .running {
        wait(16ms)
        if generation != turn || mode != .running { return }
        step(courses[level])
    }
}

action stopMoving() {
    generation += 1
    left = false
    right = false
    jump = 0
}
```

`play()` increments `generation`, sets `mode = .running` and calls
`start run(generation)`. On blur, pause and clear held keys. Handle a fresh arrow when the
player returns. Super+Tab back to the game and test both the press and
the release before clicking. On
`updated`, pause and check that the current level still exists before
looking it up. If you reorder collectibles, migrate or reset the list
of collected indexes. A restart should clear temporary effects too.

For a platform, remember the previous height. Sam lands when his paws
cross the top on the way down and his x position is over the ledge.
Checking only the final height can let a fast fall skip a platform.
For a moving hazard, use the same position function for drawing and
collision. In Sam, `patrol(bird, tick)` supplies both. The `contact`
action uses the previous height to distinguish a bounce from a side hit.
In versions 7 through 11, a hit that uses a 1UP ends the step. Sam checks for
toasters and pickups at his checkpoint on the next step. From version 8 on,
he stops paddling as soon as he returns to the checkpoint. The spray
finishes at the bowl.

Use `press("Space")` for a single jump, `hold("Right", 320ms)` for
motion through 20 steps, `wait(160ms)` to let go and coast, and
`leave()` to check the pause on loss of focus. Assert a visible
outcome such as hearts remaining or a missing pickup. After a physics
change, play the route from the start as well as testing individual
collisions.

## Add a course to Sam

Export the examples to a directory that does not exist. Use another
fresh absolute profile path for `$demo`.

```sh
"$otalk" samples "$work/examples"
"$otalk" --profile "$demo" demo sam --no-open
"$otalk" --profile "$demo" check sam
"$otalk" --profile "$demo" preview sam "$work/examples/layers/sam-trails.otalk"
```

Read `apps/sam/levels.otalk`, `apps/sam/motion.otalk`,
`apps/sam/checks.otalk` and `layers/sam-trails.otalk` in the export. The layer
adds Kite Hollow. Its kites are painted at the `scenery` anchor. Its
`leap` extension gives a jump extra lift only near those kites.
A picture of a kite alone would leave the jump unchanged.

Sam’s `Stage` has a title, a finish x coordinate and a `land` list.
Use `dune(x, top, width)` for ground, `shelf(x, top, width)` for
platforms, `at(x, y)` for rings or toast and `flyer(x, y, reach)` for
a toaster patrol. Start the first dune under x 62. End on a solid
dune under the flag. Sam’s position is the center of his paws.
Use `prowler` and `scout` for the cat and squirrel positions, ground
height and reach. List safe bowl sites in `water`. Sam picks one of
the first two and another later site on each run. A course with no
sites gets a search for room on the dunes. Put `pizza` on an optional
route. The finish needs room for Sam to slide and trot past the pole.
In versions 3 through 11, `checkpoint` keeps Sam on the approach to the
flag even if he landed moving left. Versions 4 through 11 start Sam on
the dune under x 62 even if `land` lists a shelf first. When you edit the
height of a dune, Sam stays on top if he was standing there. A
checkpoint on that dune moves with it.

In versions 5 through 11, move the flag along the same dune during
the finish and Sam moves with it. If he has already landed, resuming the
run won’t replay the tune. Wait for the landing and his tail wag
before checking the result.

Send `definition` for `Stage` to see its fields in `result.effective`.
Sam 9 identifies a course by its title. Sam 10 and 11 use the course’s
`id` as its key, or its title if `id` is empty. Give each course a
different key. An ID can also clash with a title used as a key.
A layer that sets `id` needs Sam 10 or later.

If two courses share the active course’s key, Sam 11 can’t tell
which one to resume. He starts at the first dune of the course now
in the saved slot. He keeps the score from earlier levels. After a
loss or a final win, or if the slot is gone, he starts a new run on
the first course.

When updating from Sam 9 or 10, reopen the game with both courses
present before disabling either layer. Otherwise an old finish can
transfer to the remaining course. Select it again to start fresh.

If you remove a finished course with a unique key while **Next Level**
is showing, Sam keeps its rings and starts its replacement at the
first dune.

Sam versions 9 through 11 remember rings and toast by position. You can
insert a ring or reorder the list without awarding him the same ring
twice. Moving a ring creates a new pickup. If a layer hides a ring
Sam collected, undoing the edit restores its place in his score.
Choosing the course again starts a fresh run.

Here is a separate layer for Sam versions 1 through 11. Save it as
`$work/sandbar.otalk`. It appends a short course and changes the jump
only there. Smaller vertical velocities lift Sam higher because the
y axis points down.

```otalk-layer
// @layer {"id":"sandbar","name":"Sandbar","app":"sam","origin":"local","version":1,"host":[1,1],"base":[1,11]}
// @extend levels
fn levels() -> List<Stage> for lines sam.levels, sam.sandbar {
    base().with(Stage(title: "Sandbar", finish: 820,
        land: [dune(-20, 298, 960)], rings: [at(380, 273)]))
}
// @extend leap
fn leap(course: Stage, pup: Dog) -> Num for lines sam.jump, sam.sandbar {
    let initial = base(course, pup)
    if course.title == "Sandbar" { initial - 2.5 } else { initial }
}
// @spec
- Jump higher on Sandbar, fetch its ring and finish at the flag. {sam.sandbar}
// @checks
check sam.sandbar "Cross Sandbar" {
    press("4")
    expect screen.has("Sandbar")
    click("Start")
    press("Space")
    hold("Right", 256ms)
    expect screen.text("Sam") == "118, 142"
    hold("Right", 3200ms)
    wait(1500ms)
    expect screen.text("Rings") == "1"
    expect screen.has("You won!")
}
```

`base()` preserves the earlier courses. `base(course, pup)` calls the
previous jump rule. Use the declaration IDs in `// @id` markers.
For other changes, `stride` controls acceleration, `gravity` changes
falling speed, `reach` tests pickup distance and `player` draws Sam.
An extension can use its explicit parameters. Keep private window
state in the owning game. Use `// @after scenery` with the `course`
parameter when adding decorations.

To rename Sandbar on Sam 10 or 11 and keep the current run, set
`"base":[10,11]` in this layer and use `id: "Sandbar", title: "Tide Path"`
in `Stage`. In `leap`, test `course.id == "Sandbar"`. A comparison with
the old title would lose the extra lift. Change `screen.has("Sandbar")`
to `screen.has("Tide Path")` in the check and the request’s `expect` list.

If Kite Hollow is already fourth, select Sandbar with 5 in the check
and preview. In the `sam.kites` check, replace `screen.has("You won!")`
with `screen.has("Next Level")`. Include that assertion in the request’s
`expect` list too.

```sh
"$otalk" --profile "$demo" preview sam "$work/sandbar.otalk"
```

Inspect `report` for every check and `preview.view` for the initial
screen. Preview leaves the active revision alone. To play the new
level in this disposable profile, install the layer there and open Sam.

```sh
"$otalk" --profile "$demo" layer sam add "$work/sandbar.otalk"
"$otalk" --profile "$demo" open sam
```

Choose **Sandbar** from the level menu. The shortcut is **4** if it’s
the fourth course or **5** if Kite Hollow is fourth. Choose **Start**,
jump with **Space** and hold **Right**. The level
menu starts a fresh run with three hearts and no collected rings.
Use **Next Level** after a finish to carry your score forward.
In versions 6 through 11, pressing **Space** or **Up** at **Next Level** or
**Play Again** starts Sam with a jump. Press **Enter** to start on
the ground.

## Change the controls, art and sound together

On Sam versions 2 through 11, this layer gives X the same action as B,
adds an echo to the bark and changes the collar. The player’s mute setting
still applies. Save the following as `$work/trail-call.otalk`.

```otalk-layer
// @layer {"id":"trail-call","name":"Sam’s trail call","app":"sam","origin":"local","version":1,"host":[1,1],"base":[2,11]}
// @extend binding
fn binding(key: Text) -> Text for lines sam.keys, sam.call {
    if key == "x" { "b" } else { base(key) }
}
// @extend bark-sound
action woof() for lines sam.sound, sam.bark, sam.call {
    base()
    tone("reed", 280, 140, 90ms, 0.28, delay: 245ms)
}
// @extend lab-colors
fn labColors() -> List<Color> for lines sam.move, sam.call {
    base().map(c => if c == #354358 { #146b70 } else { c })
}
// @spec
- Sam wears a teal collar. X also barks and adds a low echo. {sam.call}
// @checks
check sam.call "Call across the dunes" {
    press("x")
    wait(16ms)
    expect screen.has("Bark")
    expect sounds.count() == 5
}
```

Run `"$otalk" --profile "$demo" preview sam "$work/trail-call.otalk"`.
Check the rendered collar as well as the key and sound assertions.
The named functions in `lab.otalk` and `lab-poses.otalk` draw Sam.
See `beach.otalk` for the sky, windmill and dunes, `encounters.otalk`
for motion and collisions, `animals.otalk` for their art and
`finish.otalk` for the pole. In `treats.otalk` the bowl, spray,
hearts and pizza use the same state as the collision rules.

A layer can use explicit arguments and its own state. If the change
needs the game’s private state, send a checked `replace` edit for
the owning module in the draft. For a new mechanic, add a helper that
receives the particular values it needs. Keep the other layers active
during the checks and leave approval to the player.

## Reply to a player

Use the profile and app ID in the request. Run
`"$otalk" --profile "$profile" client` on that computer. Send one
JSON object per line. Here the installed game is `sam`.

```jsonl
{"version":1,"id":"game","op":"discover","app":"sam"}
{"version":1,"id":"question","op":"requests","app":"sam"}
{"version":1,"id":"course-type","op":"definition","app":"sam","definition":"Stage"}
{"version":1,"id":"courses","op":"definition","app":"sam","definition":"levels"}
{"version":1,"id":"jump","op":"definition","app":"sam","definition":"leap"}
```

Match the request by ID and confirm its `base` is the active
`revision`. Read the effective source and any active layers before
changing it. For a request to add Sandbar to unmodified Sam, substitute
that revision for `$base` and the full layer text, JSON-escaped, for
`$layer`. Use fresh write IDs. The first assertion must fail on the
old game and pass on the draft.

```jsonl
{"version":1,"id":"sandbar-edit","op":"batch","app":"sam","base":"$base","edits":[{"edit":"write","path":"layers/sandbar.otalk","text":"$layer"}],"expect":[{"rule":"sam.sandbar","name":"Cross Sandbar","assertion":"screen.has(\"Sandbar\")"}]}
```

Check `ok` and `result.valid`. If validation fails, keep the draft
and read `result.diagnostics`. A failed check can leave that list empty.
Find its assertion in `result.report.evidence`. The expected failure on
the old game appears in `result.before.evidence`. Use `repair` and keep
the latest valid `result.draft` for `$draft`. Preview the same inputs
on both versions.
The preview step `press` releases the key immediately. For continuous
motion, use `{"op":"hold","key":"Right","millis":320}`. The preview
advances the game clock by 320 ms before releasing Right, as
`hold("Right", 320ms)` does in a check. Give `millis` a whole number
of milliseconds, zero or greater.

```jsonl
{"version":1,"id":"sandbar-look","op":"preview","app":"sam","base":"$base","draft":"$draft","steps":[{"op":"press","key":"4"},{"op":"click","key":"play"},{"op":"press","key":"Space"},{"op":"advance","millis":160}]}
```

Compare `result.before.view` and `result.after.view`. Find the
`level` and `sam` nodes by key. On Sam versions 2 through 11, the original
game stays on Biscuit Bay and reports `62, 211` for Sam’s position after
160 ms. The draft starts Sandbar and reports `62, 186`. His paws
are 25 world units higher. Compare the proposed effects too.

Send the checked draft back with the original request’s ID in
`$request`. Leave **Accept** or **Defer** to the player. The reply
does not apply the layer.

```jsonl
{"version":1,"id":"sandbar-answer","op":"reply","app":"sam","base":"$base","draft":"$draft","request":"$request"}
```
