use super::*;
use crate::pty::{open_folder, record_launch, tests::ended};

fn failed() -> PtyError {
    PtyError::Io(std::io::Error::from_raw_os_error(libc::EIO))
}

#[test]
fn the_same_error_on_opposite_sides_of_fork_has_different_evidence() {
    let before: Checked<()> = record_launch(|_| Err(failed()));
    let negative: Checked<()> = record_launch(|stage| {
        stage.before_syscall();
        let error = io::Error::from_raw_os_error(libc::EIO);
        Err(stage.negative_pid(error))
    });
    let after: Checked<()> = record_launch(|stage| {
        stage.before_syscall();
        Err(failed())
    });
    for result in [before, negative] {
        assert!(matches!(result, Err(LaunchFailure::NoFork(PtyError::Io(e))) if e.raw_os_error() == Some(libc::EIO)));
    }
    assert!(matches!(&after, Err(LaunchFailure::Unknown(_))));
    assert!(matches!(after.map_err(LaunchFailure::into_error), Err(PtyError::Io(e)) if e.raw_os_error() == Some(libc::EIO)));

    // The parent got a terminal. The child's later exec failure is an
    // exit, even if the launcher already knows that exit by registration.
    let exited = checked_launch(
        None,
        || {
            record_launch(|stage| {
                stage.before_syscall();
                Ok((127_u8, ()))
            })
        },
        Ok,
    );
    assert!(matches!(exited, Ok(127)));
}

#[test]
fn a_missing_answer_cannot_be_treated_like_an_unsent_request() {
    let (asks, reader) = mpsc::channel::<mpsc::Sender<Checked<()>>>();
    drop(reader);
    let unsent = checked_ask(|answer| asks.send(answer));
    assert!(matches!(unsent, Err(LaunchFailure::NoFork(_))));
    let lost: Checked<()> = checked_ask(|answer| {
        drop(answer);
        Ok::<_, ()>(())
    });
    assert!(matches!(lost, Err(LaunchFailure::Unknown(_))));
    for rejected in [true, false] {
        let result: Checked<()> = checked_ask(|answer| {
            let failure = if rejected { LaunchFailure::NoFork(failed()) } else { LaunchFailure::Unknown(failed()) };
            answer.send(Err(failure))
        });
        match (rejected, result) {
            (true, Err(LaunchFailure::NoFork(PtyError::Io(_)))) | (false, Err(LaunchFailure::Unknown(PtyError::Io(_)))) => {}
            _ => panic!("the reply must preserve the fork disposition"),
        }
    }
}

#[test]
fn a_late_collision_cannot_rule_out_a_child() {
    let early: Checked<()> = checked_launch(Some(42), || -> Checked<((), ())> { panic!("the slot was already taken") }, Ok);
    assert!(matches!(&early, Err(LaunchFailure::NoFork(PtyError::Running(42)))));
    assert!(matches!(early.map_err(LaunchFailure::into_error), Err(PtyError::Running(42))));

    let manager = PtyManager::new();
    let pending = || *manager.untabled.0.lock().unwrap();
    enum Install {
        Registered,
        SetupFailed,
        Collision,
    }
    for case in [Install::Registered, Install::SetupFailed, Install::Collision] {
        let result = checked_launch(
            None,
            || {
                checked_ask(|answer| {
                    manager.answer_checked(answer, Ok(()));
                    assert_eq!(pending(), 1);
                    Ok::<_, ()>(())
                })
            },
            |()| {
                assert_eq!(pending(), 1);
                match &case {
                    Install::Registered => Ok(()),
                    Install::SetupFailed => Err(failed()),
                    Install::Collision => Err(PtyError::Running(42)),
                }
            },
        );
        assert_eq!(pending(), 0);
        match case {
            Install::Registered => assert!(result.is_ok()),
            Install::SetupFailed => assert!(matches!(result, Err(LaunchFailure::Unknown(PtyError::Io(e))) if e.raw_os_error() == Some(libc::EIO))),
            Install::Collision => {
                assert!(matches!(&result, Err(LaunchFailure::Unknown(PtyError::Running(42)))));
                assert!(matches!(result.map_err(LaunchFailure::into_error), Err(PtyError::Running(42))));
            }
        }
    }
}

#[test]
fn abandoning_a_reply_releases_only_its_own_terminal() {
    let manager = PtyManager::new();
    let pending = || *manager.untabled.0.lock().unwrap();
    let (first, waiting) = mpsc::channel();
    manager.answer_checked(first, Ok(()));
    let held = waiting.try_recv().unwrap().ok().unwrap();
    assert_eq!(pending(), 1);
    let (gone, dropped) = mpsc::channel();
    drop(dropped);
    manager.answer_checked(gone, Ok(()));
    assert_eq!(pending(), 1);
    let (sent, unread) = mpsc::channel();
    manager.answer_checked(sent, Ok(()));
    assert_eq!(pending(), 2);
    drop(unread);
    assert_eq!(pending(), 1);
    let (refused, reply) = mpsc::channel();
    manager.answer_checked(refused, Err::<(), _>(LaunchFailure::NoFork(failed())));
    assert!(matches!(reply.try_recv(), Ok(Err(LaunchFailure::NoFork(_)))));
    assert_eq!(pending(), 1);
    drop(held);
    assert_eq!(pending(), 0);
}

fn request() -> PtySpawnConfig {
    PtySpawnConfig {
        argv: vec![],
        cwd: "studio".into(),
        cols: 80,
        rows: 24,
        env: Default::default(),
        env_strip: vec![],
        allow_token_pool: false,
        init: None,
        supervise: None,
        run: 73,
        personal: false,
        inherit: Default::default(),
        job: None,
        gate: None,
    }
}

#[test]
fn the_reader_and_the_waiter_get_the_same_terminal_on_either_route() {
    let manager = PtyManager::new();
    for queued in [false, true] {
        for end in [TerminalEnd::Exited { code: 0, signal: None }, TerminalEnd::ReaderLost, TerminalEnd::Replaced] {
            let recorded = std::cell::OnceCell::new();
            let (tell, events) = mpsc::channel();
            let result = manager.launch(
                ("garden".into(), "sam".into()),
                &request(),
                || {
                    if !queued {
                        return Ok(((), None));
                    }
                    let (pty, guard) = checked_ask(|answer| {
                        manager.answer_checked(answer, Ok(()));
                        Ok::<_, ()>(())
                    })?;
                    Ok((pty, Some(guard)))
                },
                |identity| {
                    assert_eq!((identity.tree_id(), identity.handle(), identity.run()), ("garden", "sam", 73));
                    assert_eq!(identity.cwd(), std::path::Path::new("studio"));
                    recorded.set(identity.pty_id().to_owned()).unwrap();
                    move |event| tell.send(event).unwrap()
                },
                |_, (), id, observer| {
                    assert_eq!(*manager.untabled.0.lock().unwrap(), usize::from(queued));
                    assert!(!id.is_empty());
                    assert_eq!(recorded.get(), Some(&id), "the reader can end before the caller knows its terminal");
                    let reader = observer.clone();
                    if end == TerminalEnd::Replaced {
                        observer.finish(TerminalEnd::Replaced);
                    }
                    reader.reader_done((end != TerminalEnd::ReaderLost).then_some((0, None)));
                    observer.finish(TerminalEnd::Replaced);
                    Ok(id)
                },
            );
            assert_eq!(result.unwrap(), recorded.into_inner().unwrap());
            assert_eq!(events.try_iter().collect::<Vec<_>>(), [end]);
            assert_eq!(*manager.untabled.0.lock().unwrap(), 0);
        }
    }
}

#[test]
fn only_an_acquired_terminal_can_leave_an_identity_on_failure() {
    let manager = PtyManager::new();
    for (run, lost, collision) in [(0, false, false), (73, true, false), (73, false, true)] {
        let mut cfg = request();
        cfg.run = run;
        let mut acquired = false;
        let mut recorded = None;
        let result: Checked<()> = manager.launch(
            ("garden".into(), "sam".into()),
            &cfg,
            || {
                acquired = true;
                checked_ask(|answer| {
                    if !lost {
                        manager.answer_checked(answer, Ok(()));
                    }
                    Ok::<_, ()>(())
                })
            },
            |identity| {
                recorded = Some(identity.pty_id().to_owned());
                |_| {}
            },
            |_, (), _, _| Err(PtyError::Running(42)),
        );
        assert_eq!(acquired, run != 0, "a recorded launch needs an endpoint run before submission");
        assert_eq!(recorded.is_some(), collision);
        match (run, lost, result) {
            (0, _, Err(LaunchFailure::NoFork(_))) | (73, true, Err(LaunchFailure::Unknown(PtyError::Io(_)))) | (73, false, Err(LaunchFailure::Unknown(PtyError::Running(42)))) => {}
            _ => panic!("the failure must preserve what the manager knows about the fork"),
        }
        assert_eq!(*manager.untabled.0.lock().unwrap(), 0);
    }
}

#[test]
fn only_removing_the_recorded_terminal_can_preempt_its_exit() {
    let home = tempfile::tempdir().unwrap();
    for remove in [true, false] {
        let manager = Arc::new(PtyManager::new());
        let mut cfg = request();
        cfg.cwd = home.path().into();
        cfg.argv = vec!["/bin/sh".into(), "-c".into(), "read answer".into()];
        let (events, output) = mpsc::channel();
        let (tell, ends) = mpsc::channel();
        let lookup = Arc::downgrade(&manager);
        let mut recorded = String::new();
        let session = manager
            .spawn_recorded("garden".into(), "sam".into(), &cfg, open_folder(&cfg.cwd).unwrap(), Some(events), |id| {
                recorded = id.pty_id().to_owned();
                move |end| {
                    let removed = end == TerminalEnd::Replaced && lookup.upgrade().unwrap().get("garden", "sam").is_none();
                    tell.send((end, removed)).unwrap();
                }
            })
            .unwrap();
        assert_eq!(session.pty_id, recorded);
        assert!(manager.remove_this("garden", "sam", "earlier").is_none());
        assert!(ends.try_recv().is_err());
        if remove {
            assert!(Arc::ptr_eq(&session, &manager.remove_this("garden", "sam", &recorded).unwrap()));
        }
        session.write_input(b"done\n".to_vec()).unwrap();
        let guard = Instant::now() + Duration::from_secs(75);
        loop {
            if let PtyEvent::Exited { pty_id, code, .. } = output.recv_timeout(guard.saturating_duration_since(Instant::now())).unwrap() {
                assert_eq!(pty_id, recorded);
                assert_eq!(code, 0);
                break;
            }
        }
        if !remove {
            assert!(manager.remove_this("garden", "sam", &recorded).is_some());
        }
        let expected = if remove { TerminalEnd::Replaced } else { TerminalEnd::Exited { code: 0, signal: None } };
        assert_eq!(ends.try_iter().collect::<Vec<_>>(), [(expected, remove)]);
    }
}

/// A run whose folder can't be entered is refused, and no process made for it. Where the right
/// to enter goes once the folder is open, its process ends before its program runs. (Its
/// program ran in the daemon's own folder, and wrote there.) Whichever thread forks it, a run
/// is in the folder that was opened for it, though another has its path by then: the path
/// isn't opened again. One that may be entered and not read will do.
#[test]
fn a_program_never_runs_outside_the_folder_it_was_given() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let dir = tempfile::tempdir().unwrap();
    let ran = dir.path().join("ran");
    let run_in = |folder: &str| {
        let mut cfg = request();
        cfg.cwd = dir.path().join(folder);
        // (It says where it is: `.` by its device and inode, in a file named from `/`.)
        cfg.argv = vec!["/bin/sh".into(), "-c".into(), "stat --printf='%d %i' . > \"$RAN\"".into()];
        cfg.env.insert("RAN".into(), ran.clone().into());
        cfg
    };
    std::fs::write(dir.path().join("file"), "").unwrap();
    let folder = |name: &str, mode: u32| {
        std::fs::create_dir(dir.path().join(name)).unwrap();
        std::fs::set_permissions(dir.path().join(name), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    folder("shut", 0o600);
    folder("unreadable", 0o311);
    folder("shut later", 0o700);
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    let mut refused = vec![("missing", libc::ENOENT), ("file", libc::ENOTDIR)];
    // (Root may enter any folder.)
    if !root {
        refused.push(("shut", libc::EACCES));
    }

    let here = PtyManager::new();
    let elsewhere = Arc::new(PtyManager::new());
    let (ready, is_ready) = mpsc::channel();
    let forker = {
        let manager = elsewhere.clone();
        std::thread::spawn(move || {
            manager.fork_on_this_thread();
            ready.send(()).unwrap();
            manager.serve_spawns();
        })
    };
    is_ready.recv().unwrap();
    let mut wrong = Vec::new();
    for (name, errno) in refused {
        let cfg = run_in(name);
        match SpawnedPty::spawn(&cfg) {
            Err(PtyError::Folder { folder, error }) if folder == cfg.cwd && error.raw_os_error() == Some(errno) => {}
            Err(other) => wrong.push(format!("{name}: {other:?}")),
            Ok(pty) => wrong.push(format!("{name}: started, and ended {:?}", ended(&pty))),
        }
        if std::fs::remove_file(&ran).is_ok() {
            wrong.push(format!("{name}: its program ran"));
        }
    }
    let aside = dir.path().join("aside");
    for (route, manager) in [("the asking thread", &here), ("the forking thread", &*elsewhere)] {
        let cfg = run_in("unreadable");
        let open = open_folder(&cfg.cwd).unwrap();
        let is = std::fs::metadata(&cfg.cwd).unwrap();
        std::fs::rename(&cfg.cwd, &aside).unwrap();
        std::fs::create_dir(&cfg.cwd).unwrap();
        let (pty, _) = manager.start_checked(&cfg, open).unwrap();
        assert_eq!(ended(&pty), Some((0, None)));
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), format!("{} {}", is.dev(), is.ino()), "by {route}");
        std::fs::remove_file(&ran).unwrap();
        std::fs::remove_dir(&cfg.cwd).unwrap();
        std::fs::rename(&aside, &cfg.cwd).unwrap();
    }
    elsewhere.wake_forker();
    forker.join().unwrap();
    if !root {
        let cfg = run_in("shut later");
        let open = open_folder(&cfg.cwd).unwrap();
        std::fs::set_permissions(&cfg.cwd, std::fs::Permissions::from_mode(0o600)).unwrap();
        let end = ended(&SpawnedPty::spawn_in(&cfg, open).unwrap());
        if end != Some((126, None)) || ran.exists() {
            wrong.push(format!("shut once open: ended {end:?}, its program ran: {}", ran.exists()));
        }
    }
    // (Readable again, for its folder to be removed.)
    std::fs::set_permissions(dir.path().join("unreadable"), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(wrong.is_empty(), "{wrong:#?}");
}
