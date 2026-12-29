use std::cell::RefCell;
use std::rc::Rc;

use crate::util::ResultExt;
use calloop::{EventLoop, LoopHandle};

use crate::platform::linux::LinuxClient;
use crate::platform::{LinuxCommon, PlatformWindow};
use crate::{CursorStyle, DisplayId, PlatformDisplay, WindowId, WindowParams};

pub struct HeadlessClientState {
    pub(crate) _loop_handle: LoopHandle<'static, HeadlessClient>,
    pub(crate) event_loop: Option<calloop::EventLoop<'static, HeadlessClient>>,
    command_source: Option<calloop::RegistrationToken>,
    pub(crate) common: LinuxCommon,
}

#[derive(Clone)]
pub(crate) struct HeadlessClient(Rc<RefCell<HeadlessClientState>>);

impl HeadlessClient {
    pub(crate) fn new() -> Self {
        let event_loop = EventLoop::try_new().unwrap();

        let (common, main_receiver) = LinuxCommon::new(event_loop.get_signal());

        let handle = event_loop.handle();

        handle
            .insert_source(main_receiver, |event, _, _: &mut HeadlessClient| {
                if let calloop::channel::Event::Msg(runnable) = event {
                    runnable.run();
                }
            })
            .ok();

        HeadlessClient(Rc::new(RefCell::new(HeadlessClientState { event_loop: Some(event_loop), command_source: None, _loop_handle: handle, common })))
    }
}

impl HeadlessClient {
    /// What other threads ask of the display thread is run as it comes
    /// (`crate::display`).
    pub(crate) fn take_commands<T: 'static>(&self, commands: calloop::channel::Channel<T>, mut run: impl FnMut(T) + 'static) {
        let handle = self.0.borrow()._loop_handle.clone();
        self.0.borrow_mut().command_source = handle
            .insert_source(commands, move |event, _, _: &mut HeadlessClient| {
                if let calloop::channel::Event::Msg(command) = event {
                    run(command);
                }
            })
            .ok();
    }
}

impl LinuxClient for HeadlessClient {
    fn with_common<R>(&self, f: impl FnOnce(&mut LinuxCommon) -> R) -> R {
        f(&mut self.0.borrow_mut().common)
    }

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        vec![]
    }

    fn display(&self, _id: DisplayId) -> Option<Rc<dyn PlatformDisplay>> {
        None
    }

    #[cfg(feature = "screen-capture")]
    fn is_screen_capture_supported(&self) -> bool {
        false
    }

    #[cfg(feature = "screen-capture")]
    fn screen_capture_sources(&self) -> futures::channel::oneshot::Receiver<anyhow::Result<Vec<Rc<dyn crate::ScreenCaptureSource>>>> {
        let (mut tx, rx) = futures::channel::oneshot::channel();
        tx.send(Err(anyhow::anyhow!("Headless mode does not support screen capture."))).ok();
        rx
    }

    /// A window with no display (`HeadlessWindow`): laid out and drawn
    /// to nothing, for the layout lint's tests.
    fn open_window(&self, _handle: WindowId, params: WindowParams) -> anyhow::Result<Box<dyn PlatformWindow>> {
        Ok(Box::new(super::HeadlessWindow::new(params)))
    }

    fn set_cursor_style(&self, _style: CursorStyle) {}

    fn write_to_clipboard(&self, _copy: crate::clipboard::Written, then: Box<dyn FnOnce(bool)>) {
        then(false);
    }

    fn run(&self) {
        let mut event_loop = self.0.borrow_mut().event_loop.take().expect("App is already running");

        event_loop.run(None, &mut self.clone(), |_| {}).log_err();
        let commands = self.0.borrow_mut().command_source.take();
        if let Some(token) = commands {
            event_loop.handle().remove(token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn exiting_the_display_releases_an_unanswered_command() {
        let (done, finished) = mpsc::channel();
        let display = std::thread::spawn(move || {
            let client = HeadlessClient::new();
            let (post, commands) = calloop::channel::channel::<mpsc::Sender<()>>();
            client.take_commands(commands, |reply| {
                let _ = reply.send(());
            });
            let (ping, pong) = mpsc::channel();
            post.send(ping).unwrap();
            // The command arrives in the last turn, after the loop has
            // dispatched this source. A window still holds a loop handle.
            let handle = client.0.borrow()._loop_handle.clone();
            let (reply, answer) = mpsc::channel();
            let last = post.clone();
            handle.insert_idle(move |client| {
                last.send(reply).unwrap();
                client.with_common(|common| common.signal.stop());
            });
            client.run();
            assert_eq!(pong.try_recv(), Ok(()));
            assert_eq!(answer.try_recv(), Err(mpsc::TryRecvError::Disconnected));
            assert!(post.send(mpsc::channel().0).is_err());
            let _ = done.send(());
        });
        let result = finished.recv_timeout(Duration::from_secs(5));
        assert_ne!(result, Err(mpsc::RecvTimeoutError::Timeout), "the display did not exit");
        display.join().unwrap();
    }
}
