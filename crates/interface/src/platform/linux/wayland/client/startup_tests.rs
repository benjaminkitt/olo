//! The outgoing app_server answers the registry request, then goes
//! away while the kit reads its outputs. The app must start on the
//! replacement connection with the new display already available.

use std::{
    io::{Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    time::{Duration, Instant},
};

fn string(text: &str) -> Vec<u32> {
    let len = text.len() + 1;
    let mut bytes = text.as_bytes().to_vec();
    bytes.resize(len.next_multiple_of(4), 0);
    std::iter::once(len as u32).chain(bytes.as_chunks::<4>().0.iter().copied().map(u32::from_ne_bytes)).collect()
}

fn send(socket: &mut UnixStream, id: u32, op: u32, args: &[u32]) {
    let size = (args.len() as u32 + 2) * 4;
    let header = [id, (size << 16) | op];
    let words: Vec<_> = header.iter().chain(args).copied().flat_map(u32::to_ne_bytes).collect();
    socket.write_all(&words).unwrap();
}

fn start(socket: &mut UnixStream, replaced: bool) {
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut registry = 0;
    let mut output = None;
    loop {
        let mut word = || {
            let mut bytes = [0; 4];
            socket.read_exact(&mut bytes).unwrap();
            u32::from_ne_bytes(bytes)
        };
        let (id, header) = (word(), word());
        let size = header >> 16;
        let args: Vec<_> = (2..size / 4).map(|_| word()).collect();
        match (id, header & 0xffff) {
            (1, 1) => {
                registry = args[0];
                for (name, interface, version) in [(1, "wl_seat", 7), (2, "wl_compositor", 5), (3, "wl_shm", 1), (4, "xdg_wm_base", 3), (5, "wl_output", 4)] {
                    let mut global = vec![name];
                    global.extend(string(interface));
                    global.push(version);
                    send(socket, registry, 0, &global);
                }
            }
            (_, 0) if id == registry && args[0] == 5 => output = args.last().copied(),
            (1, 0) => {
                // The first sync reads globals. The second reads the output.
                if let Some(id) = output {
                    if replaced {
                        return;
                    }
                    let mut geometry = vec![0, 0, 320, 200, 0];
                    geometry.extend(string("Olo"));
                    geometry.extend(string("Headless"));
                    geometry.push(0);
                    send(socket, id, 0, &geometry);
                    send(socket, id, 1, &[1, 1280, 800, 60000]);
                    send(socket, id, 4, &string("HEADLESS-1"));
                    send(socket, id, 2, &[]);
                }
                send(socket, args[0], 0, &[1]);
                send(socket, 1, 1, &[args[0]]);
                if output.is_some() {
                    return;
                }
            }
            _ => {}
        }
    }
}

#[test]
fn a_restart_while_reading_the_displays_connects_before_the_app_restores_its_windows() {
    let thread = std::thread::current();
    let test = thread.name().unwrap();
    let invocation = super::test_invocation::Invocation { marker: "OLO_TEST_DISPLAY_START", test, args: &["--exact", test] };
    if !invocation.is_child() {
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut child = invocation
            .prepare(std::process::Command::new(std::env::current_exe().unwrap()).env_clear())
            .env("HOME", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("TMPDIR", dir.path())
            .env("OLO_SESSION", "1")
            .env("WAYLAND_DISPLAY", "wayland-test")
            .env("OLO_VULKAN_SOFTWARE", "1")
            .env("OLO_REALTIME", "0")
            .spawn()
            .unwrap();
        assert!(super::test_child::wait(&mut child, Instant::now() + Duration::from_secs(15)).success());
        return;
    }

    // Only the kit connects to the direct socket. Mesa can probe the
    // public Wayland socket while selecting a device.
    let socket = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("olo-wayland-test-direct");
    let listener = UnixListener::bind(socket).unwrap();
    let server = std::thread::spawn(move || {
        start(&mut listener.accept().unwrap().0, true);
        let mut connection = listener.accept().unwrap().0;
        start(&mut connection, false);
        connection
    });
    let mut displays = Vec::new();
    crate::run("olo.test-reconnect", |app| {
        displays = crate::display_names();
        app.quit();
    });
    assert_eq!(displays, [Some("HEADLESS-1".to_owned())]);
    drop(server.join().unwrap());
}
