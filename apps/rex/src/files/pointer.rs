//! A browser draws a terminal grid. It takes pointer events through
//! block.event. Only the terminal creator takes VT bytes through write.
use super::*;
use olo_kit::Modifiers;
use olo_rex_client::BlockEvent;

pub(crate) enum BrowserInput {
    Click,
    Wheel { lines_up: i32 },
}

impl Pane {
    fn browser_events(&self) -> bool {
        self.info.creator_name == "com.superlogical.fs" && self.info.flavor == "com.superlogical.fs.browser" && attaches(&self.info, Some(&self.ctrl)) && self.ctrl.supports("block.event")
    }

    pub(crate) fn browser_tracks_mouse(&self) -> bool {
        if !self.browser_events() {
            return false;
        }
        let b = self.block.lock().unwrap_or_else(|e| e.into_inner());
        b.copy_mode.is_none() && b.terminal.mouse_tracking()
    }

    pub(crate) async fn browser_input(&self, at: (u16, u16), held: Modifiers, input: BrowserInput) -> Result<(), String> {
        if !self.browser_events() {
            return Err(CHANGED.into());
        }
        let mut mods = String::new();
        for (active, name) in [(held.shift, "shift"), (held.control, "ctrl"), (held.alt, "alt"), (held.platform, "super")] {
            if active {
                if !mods.is_empty() {
                    mods.push('+');
                }
                mods.push_str(name);
            }
        }
        if let BrowserInput::Wheel { lines_up } = input {
            // One eased frame can cover many rows. Bound work from an
            // extreme delta and recheck the pane between batches.
            let mut left = lines_up.saturating_neg().clamp(-256, 256);
            let limit = MOST_UNANSWERED.min(i8::MAX as usize) as i32;
            while left != 0 {
                self.check()?;
                let lines = left.clamp(-limit, limit);
                self.ctrl.browser_wheel(&self.key.session_id, &self.key.block_id, at, &mods, lines as i8).await.map_err(message)?;
                left -= lines;
            }
            return Ok(());
        }
        let (x, y) = at;
        for event in [
            BlockEvent::Mouse(json!({"action":"press", "button":"left", "buttons":{"left":true}, "x":x, "y":y, "mods":mods})),
            BlockEvent::Mouse(json!({"action":"release", "button":"left", "buttons":null, "x":x, "y":y, "mods":mods})),
        ] {
            self.check()?;
            self.ctrl.block_event(&self.key.session_id, &self.key.block_id, event).await.map_err(message)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::files::tests::{browser, install};

    #[test]
    fn browser_clicks_and_wheel_lines_use_the_requested_grid_and_creator() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (pane, mut calls) = browser(&hub, "files").await;
            assert!(pane.browser_events());
            assert!(!pane.browser_tracks_mouse());
            pane.block.lock().unwrap().terminal.vt_write(b"\x1b[?1002h\x1b[?1006h");
            assert!(pane.browser_tracks_mouse());
            let input = async {
                let ctrl_alt = Modifiers { control: true, alt: true, ..Modifiers::default() };
                pane.browser_input((8, 2), ctrl_alt, BrowserInput::Click).await.unwrap();
                pane.browser_input((9, 5), Modifiers::default(), BrowserInput::Wheel { lines_up: -3 }).await.unwrap();
            };
            let read = async {
                let step = json!({"type":"wheel","payload":{"x":9,"y":5,"mods":"","delta_x":0,"delta_y":1,"delta_z":0,"delta_mode":"line"}});
                for event in [
                    json!({"type":"mouse","payload":{"action":"press","button":"left","buttons":{"left":true},"x":8,"y":2,"mods":"ctrl+alt"}}),
                    json!({"type":"mouse","payload":{"action":"release","button":"left","buttons":null,"x":8,"y":2,"mods":"ctrl+alt"}}),
                    step.clone(),
                    step.clone(),
                    step,
                ] {
                    let (request, reply) = calls.recv().await.unwrap();
                    assert_eq!(request["method"], "block.event");
                    assert_eq!(request["payload"], json!({"session_id":"S","block_id":"B","event":event}));
                    reply.send(json!({})).unwrap();
                }
            };
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(input, read) }).await.unwrap();
            assert!(calls.try_recv().is_err());

            let (old, mut old_calls) = hub.test_requests().await;
            let shell = hub.file_pane(&install(&hub, old)).unwrap();
            assert!(!shell.browser_events());
            assert!(shell.browser_input((1, 1), Modifiers::default(), BrowserInput::Click).await.is_err());
            assert!(old_calls.try_recv().is_err());
        });
    }

    #[test]
    fn a_slow_browser_wheel_reply_holds_the_next_batch_and_reverse_turn() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (pane, mut calls) = browser(&hub, "files").await;
            let turn = |lines_up| pane.browser_input((1, 2), Modifiers::default(), BrowserInput::Wheel { lines_up });
            let input = async {
                turn(MOST_UNANSWERED as i32 + 1).await.unwrap();
                turn(-1).await.unwrap();
            };
            let read = async {
                let mut replies = Vec::new();
                for _ in 0..MOST_UNANSWERED {
                    let (request, reply) = calls.recv().await.unwrap();
                    assert_eq!(request["payload"]["event"]["payload"]["delta_y"], -1);
                    replies.push(reply);
                }
                let first = replies.remove(0);
                for reply in replies.into_iter().rev() {
                    reply.send(json!({})).unwrap();
                }
                // A separate request can pass the slow first reply. The
                // browser's next batch must still be waiting for it.
                let barrier = pane.ctrl.send_raw("session.list", None).unwrap();
                let (call, answer) = calls.recv().await.unwrap();
                assert_eq!(call["method"], "session.list");
                answer.send(json!({})).unwrap();
                barrier.await.unwrap();
                first.send(json!({})).unwrap();
                for delta in [-1, 1] {
                    let (request, reply) = calls.recv().await.unwrap();
                    assert_eq!(request["payload"]["event"]["payload"]["delta_y"], delta);
                    reply.send(json!({})).unwrap();
                }
            };
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(input, read) }).await.unwrap();
            assert!(calls.try_recv().is_err());
        });
    }

    #[test]
    fn cancelling_or_replacing_a_browser_stops_unsent_wheel_steps() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let run = async {
                for cancel in [true, false] {
                    let (pane, mut calls) = browser(&hub, "files").await;
                    let mut pending = Box::pin(pane.browser_input((8, 1), Modifiers::default(), BrowserInput::Wheel { lines_up: i32::MIN }));
                    let mut replies = Vec::new();
                    tokio::select! {
                        _ = &mut pending => panic!("the wheel finished without any replies"),
                        _ = async {
                            for _ in 0..MOST_UNANSWERED {
                                let (call, reply) = calls.recv().await.unwrap();
                                assert_eq!(call["payload"]["event"]["payload"]["delta_y"], 1);
                                replies.push(reply);
                            }
                        } => {}
                    }
                    let (new, mut later) = hub.test_requests_at(Some(75)).await;
                    if cancel {
                        drop(pending);
                    } else {
                        hub.state.lock().unwrap().hosts.get_mut("files").unwrap().control = Some(new);
                        for reply in replies {
                            reply.send(json!({})).unwrap();
                        }
                        assert_eq!(pending.await.unwrap_err(), CHANGED);
                    }
                    let barrier = pane.ctrl.send_raw("session.list", None).unwrap();
                    let (call, answer) = calls.recv().await.unwrap();
                    assert_eq!(call["method"], "session.list");
                    answer.send(json!({})).unwrap();
                    barrier.await.unwrap();
                    assert!(calls.try_recv().is_err() && later.try_recv().is_err());
                }
            };
            tokio::time::timeout(Duration::from_secs(3), run).await.unwrap();
        });
    }

    #[test]
    fn a_browser_release_cannot_follow_a_press_to_a_replacement_connection() {
        let hub = RexHub::test_offline(|_| {});
        hub.rt.block_on(async {
            let (pane, mut calls) = browser(&hub, "files").await;
            let (next, mut later) = hub.test_requests().await;
            let click = pane.browser_input((3, 4), Modifiers::default(), BrowserInput::Click);
            let change = async {
                let (request, reply) = calls.recv().await.unwrap();
                assert_eq!(request["payload"]["event"]["payload"]["action"], "press");
                hub.state.lock().unwrap().hosts.get_mut("files").unwrap().control = Some(next);
                reply.send(json!({})).unwrap();
            };
            let (result, _) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(click, change) }).await.unwrap();
            assert_eq!(result.unwrap_err(), CHANGED);
            assert!(calls.try_recv().is_err() && later.try_recv().is_err());
        });
    }
}
