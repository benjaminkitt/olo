//! Work on a saved request as Claude Code does, through the one command it
//! may run without asking, and stop or replace it as the window does.

use std::{fs, os::unix::fs::PermissionsExt};

use anyhow::{Result, ensure};
use otalk_package::{Package, Registry};
use otalk_tools::{
    Client, Response, activate,
    requests::{self, ReviewToken},
    work::{self, Kind},
};
use serde_json::{Value, json};

const OLD: &str = r#"name: "total""#;
const ASK: &str = "Name the number.";

/// A profile with an installed counter and its revision.
struct Counter {
    _folder: tempfile::TempDir,
    client: Client,
    registry: Registry,
    base: String,
}

impl Counter {
    fn new() -> Result<Self> {
        let folder = tempfile::tempdir()?;
        let registry = Registry::new(folder.path());
        let base = activate(&registry, &registry.propose(Package::create("counter", "Counter", "local")?)?, "install")?.revision;
        Ok(Self { client: Client::new(folder.path()), registry, base, _folder: folder })
    }

    fn ask(&self, id: &str) -> Result<Option<String>> {
        requests::ask(&self.registry, "counter", id, &self.base, None, ASK)
    }

    fn agent(&self, question: &str) -> Client {
        self.client.clone().for_question("counter", question)
    }

    fn standing(&self, question: &str) -> Result<requests::Standing> {
        requests::standing(&self.registry, "counter", question, &self.base)
    }

    fn send(&self, client: &Client, id: &str, mut message: Value) -> Result<Value> {
        for (name, value) in [("version", json!(1)), ("id", json!(id)), ("app", json!("counter")), ("base", json!(self.base))] {
            if message.get(name).is_none() {
                message[name] = value;
            }
        }
        Ok(serde_json::from_str(&client.json(&message.to_string()))?)
    }

    /// A checked draft that gives the number a name of its own.
    fn draft(&self, client: &Client, id: &str) -> Result<String> {
        let made = self.send(client, id, json!({"op":"batch","edits":[{"edit":"replace","path":"app.otalk","old":OLD,"new":format!("{OLD}, id: \"number\"")}]}))?;
        ensure!(made["result"]["valid"] == true, "{made:#}");
        Ok(made["result"]["draft"].as_str().unwrap().to_owned())
    }

    fn reply(&self, client: &Client, id: &str, question: &str, draft: &str) -> Result<Value> {
        self.send(client, id, json!({"op":"reply","request":question,"draft":draft,"summary":"The number has a name."}))
    }

    /// Open the draft as its window does before the person can accept it.
    fn review(&self, question: &str) -> Result<ReviewToken> {
        let reply = requests::ask_with_summary(&self.registry, "counter", question, &self.base, None, ASK)?.unwrap();
        Ok(self.client.review_proposal("counter", question, &reply, &self.base, &Default::default(), Default::default())?.token)
    }

    fn accept(&self, id: &str, draft: &str, seen: &ReviewToken) -> Result<Response> {
        let request = serde_json::from_value(json!({"version":1,"id":id,"op":"apply","app":"counter","base":self.base,"draft":draft}))?;
        Ok(self.client.apply_reviewed(request, seen, Default::default()))
    }
}

fn refused(answer: &Value, word: &str) -> bool {
    answer["ok"] == false && answer["error"]["message"].as_str().is_some_and(|said| said.contains(word))
}

#[test]
fn the_command_that_needs_no_question_can_only_answer_its_own_request() -> Result<()> {
    let it = Counter::new()?;
    activate(&it.registry, &it.registry.propose(Package::create("tally", "Tally", "local")?)?, "install")?;
    it.ask("mine")?;
    it.ask("other")?;
    let agent = it.agent("mine");
    let draft = it.draft(&agent, "make")?;
    let installed = it.registry.list()?;
    for (at, message) in [
        json!({"op":"apply","draft":draft}),
        json!({"op":"discard","draft":draft}),
        json!({"op":"undo"}),
        json!({"op":"redo"}),
        json!({"op":"create","name":"Another","publisher":"local","app":""}),
        json!({"op":"discover","app":""}),
        json!({"op":"read","app":"tally","path":"app.otalk"}),
        json!({"op":"reply","request":"other","draft":draft,"summary":"Wrong one."}),
    ]
    .into_iter()
    .enumerate()
    {
        let answer = it.send(&agent, &format!("refuse-{at}"), message)?;
        assert_eq!(answer["error"]["code"], "refused", "{answer:#}");
    }
    assert_eq!(it.registry.list()?, installed);
    // The command line has named the app already.
    let listed = it.send(&agent, "pending", json!({"op":"requests","app":""}))?;
    assert_eq!(listed["result"]["requests"].as_array().unwrap().iter().map(|r| &r["id"]).collect::<Vec<_>>(), ["mine"]);
    assert_eq!(it.reply(&agent, "answer", "mine", &draft)?["ok"], true);
    assert_eq!(it.ask("mine")?, Some(draft));
    assert_eq!(it.ask("other")?, None);
    Ok(())
}

#[test]
fn claude_code_reads_a_failing_check_in_full_and_can_ask_for_the_rest() -> Result<()> {
    let it = Counter::new()?;
    it.ask("mine")?;
    let agent = it.agent("mine");
    let batch = json!({"op":"batch","edits":[{"edit":"replace","path":"app.otalk","old":"count += 1","new":"count += 2"}]});
    let full = it.send(&it.client, "full", batch.clone())?;
    let short = it.send(&agent, "short", batch)?;
    let passed = |name: &str| json!({"rule":"countUp","name":name,"status":"passed"});
    let zero = "Opening the app leaves the count at zero";
    assert_eq!(full["result"]["report"]["evidence"][0]["status"], "failed", "{full:#}");
    assert_eq!(short["result"]["report"]["evidence"], json!([full["result"]["report"]["evidence"][0], passed(zero)]), "{short:#}");
    assert_eq!(short["result"]["before"]["evidence"], json!([passed("Add one"), passed(zero)]));
    assert!(short["result"]["left_out"].as_str().is_some_and(|words| words.contains("send check")), "{short:#}");
    let rest = it.send(&agent, "rest", json!({"op":"check","rules":["countUp"],"draft":short["result"]["draft"]}))?;
    assert_eq!(rest["result"]["report"]["evidence"], full["result"]["report"]["evidence"], "{rest:#}");
    Ok(())
}

#[test]
fn a_window_that_opens_later_reads_what_claude_code_did_and_whether_it_passed() -> Result<()> {
    let it = Counter::new()?;
    it.ask("mine")?;
    let agent = it.agent("mine");
    assert_eq!(it.standing("mine")?, requests::Standing { current: true, ..Default::default() });
    let broken = it.send(&agent, "make", json!({"op":"batch","edits":[{"edit":"replace","path":"app.otalk","old":OLD,"new":format!("{OLD}, nonsense: 1")}]}))?;
    assert_eq!(broken["result"]["valid"], false, "{broken:#}");
    let draft = broken["result"]["draft"].as_str().unwrap();
    let fixed = it.send(&agent, "fix", json!({"op":"repair","draft":draft,"edits":[{"edit":"replace","path":"app.otalk","old":"nonsense: 1","new":"id: \"number\""}]}))?;
    assert_eq!(fixed["result"]["valid"], true, "{fixed:#}");
    let draft = fixed["result"]["draft"].as_str().unwrap();
    assert_eq!(it.send(&agent, "see", json!({"op":"preview","draft":draft}))?["ok"], true);
    let steps = it.standing("mine")?.steps;
    assert_eq!(steps.iter().map(|s| (s.kind, s.passed)).collect::<Vec<_>>(), [(Kind::Check, false), (Kind::Check, true), (Kind::Preview, true)]);
    assert!(steps.iter().all(|s| s.ended().is_some_and(|end| end >= s.began())));
    // An agent that tries the same thing for hours must not fill the disk.
    for n in 0..80 {
        it.send(&agent, &format!("again-{n}"), json!({"op":"preview","draft":"missing"}))?;
    }
    let steps = it.standing("mine")?.steps;
    assert_eq!(steps.len(), 64);
    assert!(steps.iter().all(|s| s.kind == Kind::Preview && !s.passed));
    assert_eq!(it.reply(&agent, "answer", "mine", draft)?["ok"], true);
    assert_eq!(it.standing("mine")?, requests::Standing { drafted: true, current: true, ..Default::default() });
    Ok(())
}

#[test]
fn a_newer_draft_replaces_the_one_under_review_and_ends_that_review() -> Result<()> {
    let it = Counter::new()?;
    it.ask("mine")?;
    let agent = it.agent("mine");
    let first = it.draft(&agent, "make")?;
    assert_eq!(it.reply(&agent, "answer", "mine", &first)?["ok"], true);
    // The person goes on talking to Claude Code. It explains the same draft
    // again while the first explanation is on the screen.
    let seen = it.review("mine")?;
    let words = json!({"op":"reply","request":"mine","draft":first,"summary":"A screen reader can say what the number is."});
    assert_eq!(it.send(&agent, "explain", words)?["ok"], true);
    let late = it.accept("late", &first, &seen)?;
    assert!(late.error.is_some_and(|error| error.message.contains("The draft changed.")));
    assert_eq!(it.registry.status("counter")?.revision, it.base);

    let next = it.send(&agent, "fix", json!({"op":"repair","draft":first,"edits":[{"edit":"replace","path":"app.otalk","old":"id: \"number\"","new":"id: \"sum\""}]}))?;
    let second = next["result"]["draft"].as_str().unwrap();
    assert_eq!(it.reply(&agent, "again", "mine", second)?["ok"], true);
    assert_eq!(it.ask("mine")?.as_deref(), Some(second));
    assert!(second == first || it.registry.load("counter", &first).is_err(), "The replaced draft stayed in the profile.");
    let accepted = it.accept("accept", second, &it.review("mine")?)?;
    assert!(accepted.ok, "{accepted:?}");
    Ok(())
}

#[test]
fn a_draft_still_fits_an_app_that_was_turned_off_and_on() -> Result<()> {
    let it = Counter::new()?;
    it.ask("mine")?;
    let agent = it.agent("mine");
    let draft = it.draft(&agent, "make")?;
    let off_and_on = || [false, true].into_iter().try_for_each(|on| it.registry.enable("counter", on).map(drop));
    off_and_on()?;
    let sent = it.reply(&agent, "answer", "mine", &draft)?;
    assert_eq!(sent["ok"], true, "{sent:#}");
    off_and_on()?;
    let accepted = it.accept("accept", &draft, &it.review("mine")?)?;
    assert!(accepted.ok, "{accepted:?}");
    Ok(())
}

#[test]
fn a_draft_that_comes_after_stop_or_decline_is_refused() -> Result<()> {
    let it = Counter::new()?;
    it.ask("stopped")?;
    let agent = it.agent("stopped");
    let draft = it.draft(&agent, "make")?;
    it.client.retire("counter", "stopped", &it.base)?;
    assert!(it.standing("stopped")?.retired);
    assert!(refused(&it.reply(&agent, "late", "stopped", &draft)?, "stopped this request"));
    assert!(refused(&it.send(&agent, "more", json!({"op":"outline"}))?, "stopped this request"));
    assert_eq!(it.reply(&it.client, "late too", "stopped", &draft)?["ok"], false);
    // A launcher that was slow repeats the question. It stays stopped.
    assert!(it.ask("stopped").is_err());

    it.ask("declined")?;
    let agent = it.agent("declined");
    let plain = it.draft(&agent, "one")?;
    assert_eq!(it.reply(&agent, "answer", "declined", &plain)?["ok"], true);
    it.client.retire("counter", "declined", &it.base)?;
    assert!(it.registry.load("counter", &plain).is_err(), "A declined draft stayed in the profile.");

    // The person opened the draft in Source and saved it there.
    it.ask("edited")?;
    let agent = it.agent("edited");
    let edited = it.draft(&agent, "two")?;
    assert_eq!(it.reply(&agent, "second", "edited", &edited)?["ok"], true);
    let mut theirs = it.registry.load("counter", &edited)?;
    theirs.base.files.insert("notes.otalk".into(), b"// Mine\n".to_vec());
    it.registry.save(&theirs, "editor")?;
    it.client.retire("counter", "edited", &it.base)?;
    assert!(it.registry.load("counter", &edited)?.base.files.contains_key("notes.otalk"));
    assert_eq!(it.registry.status("counter")?.revision, it.base);
    Ok(())
}

#[test]
fn a_revision_replaces_the_request_and_survives_an_interruption() -> Result<()> {
    let it = Counter::new()?;
    it.ask("first")?;
    let agent = it.agent("first");
    let draft = it.draft(&agent, "make")?;
    assert_eq!(it.reply(&agent, "answer", "first", &draft)?["ok"], true);
    let revise = |id: &str, base: &str, text: &str| it.client.revise("counter", "first", id, base, None, text);
    assert!(revise("second", "another revision", "Name it “sum”.").is_err());
    assert_eq!(it.ask("first")?, Some(draft.clone()));
    revise("second", &it.base, "Name it “sum”.")?;

    // Put back what the disk holds if the computer stops before the end.
    let path = requests::path(&it.registry, "counter", "first")?;
    fs::rename(path.with_extension("cancelled"), &path)?;
    assert!(revise("second", &it.base, "Other words.").is_err());
    revise("second", &it.base, "Name it “sum”.")?;

    assert!(it.ask("first").is_err());
    assert!(refused(&it.send(&agent, "more", json!({"op":"outline"}))?, "stopped this request"));
    let first = requests::Earlier { id: "first".into(), base: it.base.clone(), text: ASK.into(), draft: Some(draft.clone()) };
    assert_eq!(requests::earlier(&it.registry, "counter", "second")?, [first]);
    // Claude Code can start from the draft the person has seen.
    let agent = it.agent("second");
    let next = it.send(&agent, "fix", json!({"op":"repair","draft":draft,"edits":[{"edit":"replace","path":"app.otalk","old":"id: \"number\"","new":"id: \"sum\""}]}))?;
    assert_eq!(next["result"]["valid"], true, "{next:#}");
    assert_eq!(it.reply(&agent, "again", "second", next["result"]["draft"].as_str().unwrap())?["ok"], true);
    assert!(it.standing("second")?.drafted);
    Ok(())
}

#[test]
fn a_request_from_before_an_edit_can_be_asked_again_on_the_new_revision() -> Result<()> {
    let it = Counter::new()?;
    it.ask("first")?;
    let agent = it.agent("first");
    let mut edit = it.registry.edit("counter")?;
    edit.base.files.entry("app.otalk".into()).and_modify(|text| text.extend_from_slice(b"\n// Mine\n"));
    let now = activate(&it.registry, &edit, "editor")?.revision;
    assert!(!it.standing("first")?.current);
    assert!(refused(&it.send(&agent, "make", json!({"op":"outline","base":now}))?, "changed after the person asked"));
    it.client.revise("counter", "first", "second", &now, None, ASK)?;
    let open = requests::standing(&it.registry, "counter", "second", &now)?;
    assert_eq!(open, requests::Standing { current: true, ..Default::default() });
    Ok(())
}

#[test]
fn a_sandboxed_command_says_what_stops_it_to_the_agent_and_to_the_window() -> Result<()> {
    let it = Counter::new()?;
    it.ask("mine")?;
    let agent = it.agent("mine");
    let questions = requests::path(&it.registry, "counter", "mine")?.parent().unwrap().to_owned();
    fs::set_permissions(&questions, fs::Permissions::from_mode(0o500))?;
    if fs::write(questions.join("probe"), "").is_ok() {
        // Nothing is read-only for root.
        return Ok(());
    }
    // Here the command can write nowhere, so it can't tell the window.
    let answer = it.send(&agent, "one", json!({"op":"outline"}))?;
    assert!(refused(&answer, "cannot save a draft") && !refused(&answer, "/sandbox"), "{answer:#}");
    assert!(!it.standing("mine")?.blocked);

    fs::create_dir(questions.ancestors().nth(2).unwrap().join(work::FOLDER))?;
    assert!(refused(&it.send(&agent, "two", json!({"op":"outline"}))?, "/sandbox"));
    assert!(it.standing("mine")?.blocked);
    fs::set_permissions(&questions, fs::Permissions::from_mode(0o700))?;
    it.draft(&agent, "make")?;
    assert!(!it.standing("mine")?.blocked);
    Ok(())
}
