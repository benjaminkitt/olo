//! What `oa activity TREE show SEQ…` prints, by the program itself with its own time zone,
//! of items a stand-in host answers with.

use std::io::{BufRead as _, Write as _};
use std::os::unix::net::UnixListener;
use std::process::Command;

use olo_armada_proto::activity::{ActivityShowing, ActivityShown};
use olo_armada_proto::{Request, ResponseData, RpcEnvelope, RpcReply};

#[path = "../src/test_dir.rs"]
mod test_dir;

/// Each item's time is said as this computer's clock stood on that day, summer or winter,
/// whichever it is now; and one whose state isn't followed is said to be as it stood when it
/// happened. (Faults: every item was said by today's offset, so half the year's were an hour
/// off; and a port changed today was said to be "written by an older build".)
#[test]
fn an_item_is_said_by_the_clock_of_its_own_day() {
    use std::os::unix::fs::DirBuilderExt as _;
    let dir = test_dir::TestDir::new("activity-show");
    for d in ["home", "state", "rt"] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join(d)).unwrap();
    }
    let sock = dir.join("d.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    // (Noon in Seattle on 15 January and on 15 July 2026.)
    let shown = |seq: u64, at_ms: i64| -> ActivityShown {
        let item = serde_json::json!({
            "seq": seq, "seqs": [seq], "at_ms": at_ms, "since_ms": at_ms, "kind": "agent", "by": "b-1", "line": "b-1’s port changed", "target": { "to": "unknown" },
            "state": "as_it_stood", "count": 1, "seen": true, "archived": false
        });
        ActivityShown { item: serde_json::from_value(item).unwrap(), detail: None, files_in: None }
    };
    let showing = ActivityShowing { items: vec![shown(1, 1_768_507_200_000), shown(2, 1_784_142_000_000)], missing: Vec::new() };
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut out = stream.try_clone().unwrap();
            for line in std::io::BufReader::new(stream).lines().map_while(Result::ok) {
                let env: RpcEnvelope = serde_json::from_str(&line).unwrap();
                let data = if matches!(env.request, Request::ActivityShow { .. }) { ResponseData::ActivityShown(showing.clone()) } else { ResponseData::Ok };
                let _ = out.write_all(format!("{}\n", serde_json::to_string(&RpcReply::ok(env.id, data)).unwrap()).as_bytes());
            }
        }
    });
    let mut oa = Command::new(env!("CARGO_BIN_EXE_oa"));
    oa.args(["activity", "t", "show", "1", "2"])
        // (Seattle's rule in full, so it needs no time zone files.)
        .env("TZ", "PST8PDT,M3.2.0,M11.1.0")
        .env("HOME", dir.join("home"))
        .env("OLO_ARMADA_STATE_DIR", dir.join("state"))
        .env("OLO_ARMADA_SOCK", &sock)
        .env("XDG_RUNTIME_DIR", dir.join("rt"));
    for k in ["OLO_ARMADA_AGENT", "OLO_ARMADA_TREE", "OLO_ARMADA_SESSION", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"] {
        oa.env_remove(k);
    }
    let out = oa.output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{said}{}", String::from_utf8_lossy(&out.stderr));
    let when: Vec<&str> = said.lines().filter_map(|l| l.strip_prefix("when: ")).filter_map(|l| l.split_once(" (")).map(|(at, _)| at).collect();
    assert_eq!(when, ["2026-01-15 12:00", "2026-07-15 12:00"], "{said}");
    let now: Vec<&str> = said.lines().filter(|l| l.starts_with("now: ")).collect();
    assert_eq!(now, ["now: as it stood when it happened"; 2], "{said}");
}
