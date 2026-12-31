## Add a DeskCalc command

In `calculator` versions 2 and 3, a personal layer can add a command
to the popup menu. Send `definition` for `resultCommands` and check that
`result.definition.id` is `result-commands`. Keep the shipped files
intact so DeskCalc keeps its window settings and keyboard shortcuts.

    {"version":1,"id":"square-find","op":"definition","app":"calculator","definition":"resultCommands"}

The layer supplies a label, a distinct ID and an arithmetic suffix.
DeskCalc wraps the displayed answer in parentheses, appends the suffix
and evaluates once. The layer receives no expression or history.
Commands stay disabled until a calculation succeeds. There is room
for 25 extra commands across all layers.

```otalk-layer
// @layer {"id":"square","name":"Square Result","app":"calculator","origin":"local","version":1,"host":[1,1],"base":[2,3]}
// @extend result-commands
fn resultCommands() -> List<ResultCommand> for lines calculator.keys, calculator.square {
    base().with(ResultCommand(id: "square", label: "Square Result", suffix: "^2"))
}
// @spec
- Square the displayed answer from the context menu. {calculator.square}
// @checks
check calculator.square "Square a negative answer" {
    fill("Expression", with: "3-8")
    press("Enter")
    expect screen.has("Square Result")
    click("Square Result")
    expect screen.text("Expression") == "25"
    expect screen.text("Display") == "(-5)^2 ="
    press("Up")
    expect screen.text("Expression") == "(-5)^2"
}
```

If `outline` names a `current_layer` for `result-commands`, keep its
commands with `base()`. When your addition depends on an existing
layer such as Half, add `"requires":["half"]` to your header using
that layer's actual ID. Check a calculation with both commands.
See `otalk guide layers` to test the new command switched off.

Use the active `revision` for `$base` and the JSON-escaped layer text
for `$layer`. Check `result.valid` and use `result.draft` for `$draft`.

    {"version":1,"id":"square-edit","op":"batch","app":"calculator","base":"$base","edits":[{"edit":"write","path":"layers/square.otalk","text":"$layer"}],"expect":[{"rule":"calculator.square","name":"Square a negative answer","assertion":"screen.has(\"Square Result\")"}]}
    {"version":1,"id":"square-look","op":"preview","app":"calculator","base":"$base","draft":"$draft","steps":[{"op":"fill","key":"entry","text":"3-8"},{"op":"press","key":"Enter"},{"op":"expect","key":"entry","text":"-5"}],"draft_steps":[{"op":"click","key":"result-square"},{"op":"expect","key":"entry","text":"25"}]}

If the draft gives the wrong answer, find the failed assertion in
`result.report.evidence`. Read `layers/square.otalk` with the draft ID
and send `repair` with the corrected suffix.

For an in-app request, send the enabled draft with `reply` and
leave activation to the person. To explain how to switch it off
later, give these steps. Right-click the keypad or press Shift+F10, choose
**Change App ▸ Manage Layers…**, select **Square Result** and choose
**Disable**. Check that the other features stay on. Choose **Check**,
then **Apply**. Use the actual layer name in your answer.
