//! Only a private Tracker opener receives these URIs.
use super::*;

fn private_file_link() -> Option<(Arc<RexHub>, std::sync::mpsc::Receiver<String>)> {
    let mut scratch = None;
    if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        let dir = scratch.insert(crate::test_dir::with_limit("rex-file-", 74)).path();
        child.env_clear().env("OLO_HEADLESS", "1").env("OLO_REX_DEMO", "1").current_dir(dir);
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            child.env("LD_LIBRARY_PATH", path);
        }
        for name in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
            child.env(name, dir);
        }
    })
    .is_some()
    {
        return None;
    }
    assert!(crate::server::demo_mode());
    let (send, opened) = std::sync::mpsc::channel();
    assert!(
        bridge::TEST_OPEN
            .set(Box::new(move |target| {
                let olo_xdg::open::Target::Url(uri) = target else { panic!("the file reached the desktop as a local filename") };
                send.send(uri.clone()).unwrap();
                Ok(())
            }))
            .is_ok()
    );
    let hub = RexHub::test_offline(|_| {});
    let mut source = host_over_ssh("Studio", "Other.example", 1, 1);
    let (control, _peer) = hub.rt.block_on(mock_control_client());
    source.control = Some(control);
    source.verified_ssh = Some(olo_rex_client::ssh::Verified { hostname: "build.example".into(), port: 22, user: "you".into(), key: "fixture one".into() });
    let mut other = host_over_ssh("Second", "Lab", 2, 2);
    let (control, _peer) = hub.rt.block_on(mock_control_client());
    other.control = Some(control);
    other.verified_ssh = Some(olo_rex_client::ssh::Verified { hostname: "other.example".into(), port: 22, user: "you".into(), key: "fixture two".into() });
    {
        let mut state = hub.state.lock().unwrap();
        state.settings.host_policies.entry("Studio".into()).or_default().allow_open_url = true;
        state.hosts.insert("Studio".into(), source);
        state.hosts.insert("Second".into(), other);
    }
    Some((hub, opened))
}

fn request(hub: &RexHub, uri: &str) -> Value {
    let sender = hub.state.lock().unwrap().hosts["Studio"].control.clone();
    hub.rt.block_on(hub.inner.handle_client_perform("Studio", sender.as_ref(), "olo.open".to_owned(), Some(json!({"target":uri})), None, None, None, None)).unwrap()
}

#[test]
fn a_remote_file_link_accepts_its_verified_hostname_but_not_another_hosts() {
    let Some((hub, opened)) = private_file_link() else { return };
    let result = request(&hub, "file://build.example/projects/a.txt");
    assert_eq!(result["ok"], true, "{result}");
    let uri = olo_kit_base::tracker::RexPath::parse(&opened.try_recv().unwrap()).unwrap();
    assert_eq!(uri.path, "/projects/a.txt");
    assert_eq!(crate::files_sock::find_host_key_for_test(&hub.state.lock().unwrap(), &uri.host).as_deref(), Some("Studio"));
    let result = request(&hub, "file://other.example/projects/a.txt");
    assert_eq!(result["ok"], false, "{result}");
    assert!(opened.try_recv().is_err());
    hub.state.lock().unwrap().hosts.get_mut("Studio").unwrap().control = None;
    let result = request(&hub, "file://build.example/projects/a.txt");
    assert_eq!(result["ok"], false, "{result}");
    assert!(opened.try_recv().is_err());
}

#[test]
fn a_remote_file_link_cannot_follow_an_edit_to_the_host_before_tracker_lists_it() {
    let Some((hub, opened)) = private_file_link() else { return };
    let result = request(&hub, "file:///projects/a.txt");
    assert_eq!(result["ok"], true, "{result}");
    let uri = olo_kit_base::tracker::RexPath::parse(&opened.try_recv().unwrap()).unwrap();
    let listed_as = crate::files_sock::answers_name_for_test(&hub.state, &uri.host).unwrap();
    // An older Tracker lists exactly what stat returned.
    assert_eq!(listed_as, uri.host);
    assert_eq!(olo_kit_base::tracker::reveal_name(&uri.host), Some("id:Studio"));
    assert!(!result["stdout"].as_str().unwrap().contains("id:reveal:"));
    let elsewhere = olo_kit_base::tracker::reveal_host(0, 1, 1, "Studio");
    assert!(crate::files_sock::answers_name_for_test(&hub.state, &elsewhere).is_err());
    assert_eq!(crate::files_sock::answers_name_for_test(&hub.state, "id:Studio").as_deref(), Ok("id:Studio"));
    let mut replacement = host_over_ssh("Studio", "New", 3, 3);
    replacement.endpoint = Some(RexEndpoint::parse("ssh://you@replacement.example", Arc::new(SshSessionPool::default()), None).unwrap());
    let (control, _peer) = hub.rt.block_on(mock_control_client());
    replacement.control = Some(control);
    // (Its name leads to another computer now, which only its key tells.)
    replacement.verified_ssh = Some(olo_rex_client::ssh::Verified { hostname: "build.example".into(), port: 22, user: "you".into(), key: "fixture three".into() });
    hub.state.lock().unwrap().hosts.insert("Studio".into(), replacement);
    // A bookmark the person opens after the edit should still work.
    assert!(crate::files_sock::answers_name_for_test(&hub.state, "id:Studio").is_ok());
    for host in [uri.host, listed_as] {
        let result = crate::files_sock::answers_name_for_test(&hub.state, &host);
        assert!(result.is_err(), "the original file reveal opened the replacement host under {host:?}: {result:?}");
    }
}
