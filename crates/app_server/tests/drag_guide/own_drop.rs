use super::{BTN_LEFT, HANG_GUARD, Reply, Request, SyntheticEvent, TestServer, wait_until};
use olo_interface::{Cx, DragAction, DropAccept, DropOffer, Dropped, Element, InteractiveElement as _, IntoElement as _, MouseButton, OutgoingDrag, Pixels, Point, Styled as _, View, WindowSpec, div};
use std::{process::Command, sync::mpsc};

struct Source {
    accepted: mpsc::Sender<()>,
    received: mpsc::Sender<Dropped>,
    ended: mpsc::Sender<Option<DragAction>>,
}

impl View for Source {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        div()
            .size_full()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, _, cx| {
                    let drag = OutgoingDrag { types: vec![("text/plain".into(), b"sample".as_slice().into())], copy: true, move_: false, ask: false, icon: None };
                    let done = cx.start_drag(drag);
                    let ended = view.ended.clone();
                    cx.spawn(move |_| async move { ended.send(done.await.unwrap()).unwrap() }).detach();
                }),
            )
            .into_element()
    }

    fn takes_drops(&self) -> bool {
        true
    }

    fn drop_over(&mut self, offer: Option<&DropOffer>, _: Point<Pixels>, cx: &mut Cx<Self>) -> Option<DropAccept> {
        let offer = offer?;
        assert!(offer.from_us && offer.copy);
        cx.send(());
        Some(DropAccept { target: "page".into(), mime: "text/plain".into(), action: DragAction::Copy, allow_copy: false })
    }

    fn message(&mut self, (): (), cx: &mut Cx<Self>) {
        // This round trip follows the offer's acceptance on the same
        // Wayland connection. Releasing the button sooner can cancel it.
        let accepted = self.accepted.clone();
        cx.activation_token(move |_| {
            let _ = accepted.send(());
        });
    }

    fn dropped(&mut self, drop: Dropped, _: &mut Cx<Self>) {
        self.received.send(drop).unwrap();
    }
}

fn client(socket: &std::path::Path) {
    let (accepted, ready) = mpsc::channel();
    let (received, data) = mpsc::channel();
    let (ended, result) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.test.drop", |app| {
            app.open_window(WindowSpec::new("Drop", 260.0, 160.0), move |_| Source { accepted, received, ended });
        });
    });
    ready.recv_timeout(HANG_GUARD).expect("window accepts its drag");
    let events = vec![SyntheticEvent::Button { button: BTN_LEFT, pressed: false }];
    assert!(matches!(TestServer::ipc_request(socket, &Request::Synthetic { events }), Ok(Reply::Ok)));
    let drop = data.recv_timeout(HANG_GUARD).expect("target receives the drop");
    assert_eq!(drop.data, b"sample");
    assert_eq!(drop.action, DragAction::Copy);
    assert_eq!(result.recv_timeout(HANG_GUARD).expect("source hears how the drag ended"), Some(DragAction::Copy));
}

#[test]
#[ignore = "live: drag and drop within one Wayland client"]
fn own_drop_reports_the_accepted_action() {
    if let Some(socket) = std::env::var_os("OLO_TEST_DROP_CLIENT") {
        return client(socket.as_ref());
    }
    let server = TestServer::start("2560x1600");
    // Give the client its own environment without changing any other test's display.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "own_drop::own_drop_reports_the_accepted_action", "--nocapture"])
        .env_clear()
        .env("OLO_TEST_DROP_CLIENT", &server.ipc_socket)
        .env("HOME", server.guard.dir.join("h"))
        .env("XDG_RUNTIME_DIR", server.guard.dir.join("r"))
        .env("WAYLAND_DISPLAY", server.wayland_socket.file_name().unwrap())
        .env("OLO_POOL_PORT", "0")
        .env("OLO_POOL_PROXY_PORT", "0")
        .env("LIBGL_ALWAYS_SOFTWARE", "1")
        .env("MESA_SHADER_CACHE_DISABLE", "true")
        .env("VK_LOADER_DRIVERS_SELECT", "lvp*")
        .env("LP_NUM_THREADS", "2")
        .spawn()
        .unwrap();
    let rect = wait_until(&server, &mut [], "drop window", |s| {
        assert!(child.try_wait().unwrap().is_none(), "client exited before its window opened");
        s.list_windows().into_iter().find(|w| !w.settling)?.content
    });
    server.synth(vec![SyntheticEvent::Move { x: (rect.x + 40) as f64, y: (rect.y + 40) as f64 }, SyntheticEvent::Button { button: BTN_LEFT, pressed: true }]);
    let status = wait_until(&server, &mut [], "local drop result", |_| child.try_wait().unwrap());
    assert!(status.success(), "drop client failed: {status}");
}
