//! The RDP worker owns the decoder. It sends the window one picture for a burst of updates.
//! While nobody can see the window, the worker keeps the decoded screen current and sends no
//! picture. It also asks the server to stop drawing.

use std::time::Duration;

use ironrdp_connector::{
    ConnectionResult, DesktopSize, Sequence as _,
    connection_activation::{ConnectionActivationSequence, ConnectionActivationState},
};
use ironrdp_core::{ReadCursor, WriteBuf, decode_cursor};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::{
    Action,
    fast_path::{FastPathHeader, FastPathUpdatePdu, Fragmentation},
    input::{
        InputEventPdu,
        fast_path::{FastPathInput, FastPathInputEvent},
    },
    rdp::{
        capability_sets::InputFlags,
        headers::ShareDataPdu,
        multitransport::MultitransportResponsePdu,
        server_error_info::{ErrorInfo, ProtocolIndependentCode},
    },
};
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput as Output, GracefulDisconnectReason, SessionResult, image::DecodedImage};
use ironrdp_tokio::{FramedWrite as _, TokioFramed, single_sequence_step};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt as _},
    sync::{mpsc, watch},
    time::{Instant, sleep, timeout},
};

use crate::{Event, Frame, Input, input};

const FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Time out of sight before the server is asked to stop drawing. It draws the whole desktop again
/// on the return, which costs more than the updates of a short absence.
const REST_AFTER: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_EDGE: u16 = 8192;
const MAX_BYTES: usize = 64 * 1024 * 1024;
const REDIRECT: &str = "The RDP server asked to connect to another computer. Connect to that computer directly.";

/// The connection under the session, such as TLS over TCP.
pub(crate) trait Wire: AsyncRead + AsyncWrite + Send + Sync + Unpin {}

impl<S: AsyncRead + AsyncWrite + Send + Sync + Unpin> Wire for S {}

struct Desktop {
    image: DecodedImage,
    input_flags: InputFlags,
    refresh_rect: bool,
    suppress_output: bool,
    fragment_bytes: usize,
    /// Pixels from the top left that the server is known to have drawn.
    drawn: usize,
}

impl Desktop {
    fn new(size: DesktopSize, input_flags: InputFlags, refresh_rect: bool, suppress_output: bool) -> Result<Self, String> {
        let DesktopSize { width, height } = size;
        if !(1..=MAX_EDGE).contains(&width) || !(1..=MAX_EDGE).contains(&height) || usize::from(width) * usize::from(height) > MAX_BYTES / 4 {
            return Err(format!("The remote desktop size of {width} × {height} pixels is unsupported."));
        }
        // IronRDP blends its software pointer into the desktop in RGBA order.
        Ok(Self { image: DecodedImage::new(PixelFormat::RgbA32, width, height), input_flags, refresh_rect, suppress_output, fragment_bytes: 0, drawn: 0 })
    }

    fn connected(&self) -> Event {
        Event::Connected { width: self.image.width(), height: self.image.height() }
    }

    fn picture(&self) -> Event {
        // An untouched pixel has zero alpha. Keep those pixels black while the first tiles arrive.
        let pixels = self.image.data().as_chunks::<4>().0.iter().map(|&[r, g, b, _]| [b, g, r, 255]).collect::<Vec<_>>();
        Event::Frame(Frame { width: self.image.width(), height: self.image.height(), bgra: pixels.into_flattened() })
    }

    /// Whether the server has drawn every pixel. Each call starts where the last one stopped, so
    /// a desktop costs one pass.
    fn complete(&mut self) -> bool {
        let pixels = &self.image.data().as_chunks::<4>().0[self.drawn..];
        let drawn = pixels.iter().take_while(|&&[.., alpha]| alpha != 0).count();
        let complete = drawn == pixels.len();
        self.drawn += drawn;
        complete
    }

    // IronRDP keeps fragments across packets. With bulk compression off, the payload lengths
    // give the size of the buffer it assembles. Leave malformed updates to its recovery path.
    fn check_fragments(&mut self, packet: &[u8]) -> Result<(), String> {
        let mut cursor = ReadCursor::new(packet);
        decode_cursor::<FastPathHeader>(&mut cursor).map_err(|e| e.to_string())?;
        while !cursor.is_empty() {
            let Ok(update) = decode_cursor::<FastPathUpdatePdu<'_>>(&mut cursor) else { break };
            match update.fragmentation {
                Fragmentation::Single => self.fragment_bytes = 0,
                Fragmentation::First => self.fragment_bytes = update.data.len(),
                Fragmentation::Next | Fragmentation::Last => {
                    self.fragment_bytes += update.data.len();
                    if self.fragment_bytes > MAX_BYTES {
                        return Err("The RDP server sent a display update larger than 64 MiB.".into());
                    }
                    if update.fragmentation == Fragmentation::Last {
                        self.fragment_bytes = 0;
                    }
                }
            }
        }
        Ok(())
    }

    fn input(&mut self, stage: &mut ActiveStage, events: &[FastPathInputEvent]) -> SessionResult<Vec<Output>> {
        if self.input_flags.intersects(InputFlags::FASTPATH_INPUT | InputFlags::FASTPATH_INPUT_2) {
            return stage.process_fastpath_input(&mut self.image, events);
        }

        // Servers without fast-path input expect events on the main RDP channel.
        let mut out = Vec::new();
        for chunk in events.chunks(FastPathInput::MAX_EVENTS) {
            let batch: Vec<_> = chunk.iter().copied().filter_map(input::slow).collect();
            if !batch.is_empty() {
                let mut buf = WriteBuf::new();
                stage.encode_static(&mut buf, ShareDataPdu::Input(InputEventPdu(batch)))?;
                out.push(Output::ResponseFrame(buf.into_inner()));
            }
        }
        out.extend(stage.process_input_pointer(&mut self.image, events)?);
        Ok(out)
    }
}

async fn reactivate(stream: &mut TokioFramed<impl Wire>, stage: &mut ActiveStage, mut sequence: ConnectionActivationSequence) -> Result<Desktop, String> {
    let mut buf = WriteBuf::new();
    while !sequence.state().is_terminal() {
        single_sequence_step(stream, &mut sequence, &mut buf).await.map_err(|e| e.to_string())?;
    }
    let ConnectionActivationState::Finalized {
        desktop_size,
        share_id,
        input_flags,
        static_channel_chunk_size,
        enable_server_pointer,
        pointer_software_rendering,
        refresh_rect_support,
        suppress_output_support,
        ..
    } = sequence.connection_activation_state()
    else {
        return Err(REDIRECT.into());
    };
    if !stage.reactivate(sequence.io_channel_id(), sequence.user_channel_id(), share_id, enable_server_pointer, pointer_software_rendering, static_channel_chunk_size) {
        return Err("The RDP server supplied an invalid channel size.".into());
    }
    Desktop::new(desktop_size, input_flags, refresh_rect_support, suppress_output_support)
}

async fn write(stream: &mut TokioFramed<impl Wire>, bytes: &[u8]) -> Result<(), String> {
    if !bytes.is_empty() {
        timeout(IO_TIMEOUT, stream.write_all(bytes)).await.map_err(|_| "The RDP server stopped accepting data.")?.map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn disconnected(stage: &mut ActiveStage, reason: GracefulDisconnectReason) -> Result<(), String> {
    use ProtocolIndependentCode as Code;
    match stage.take_server_error_info() {
        Some(ErrorInfo::ProtocolIndependentCode(Code::LogoffByUser | Code::RpcInitiatedDisconnectByuser)) => Ok(()),
        Some(ErrorInfo::ProtocolIndependentCode(code)) => Err(code.description().into()),
        _ => match reason {
            GracefulDisconnectReason::Other(message) => Err(message),
            GracefulDisconnectReason::UserInitiated | GracefulDisconnectReason::ServerInitiated => Ok(()),
        },
    }
}

/// Run until either side ends the connection. `shown` says whether anyone can see the desktop.
pub(crate) async fn run(
    mut stream: TokioFramed<impl Wire>,
    result: ConnectionResult,
    mut input: mpsc::Receiver<Input>,
    mut shown: watch::Receiver<bool>,
    emit: &mut dyn FnMut(Event),
) -> Result<(), String> {
    let mut desktop = Desktop::new(result.desktop_size, result.input_flags, result.refresh_rect_support, result.suppress_output_support)?;
    let mut stage = ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id: result.user_channel_id,
        io_channel_id: result.io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: result.compression_type,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build();
    emit(desktop.connected());
    let mut held = input::Held::default();
    let mut cursor_hidden = false;
    let mut dirty = false;
    let publish = sleep(Duration::ZERO);
    tokio::pin!(publish);
    let mut visible = *shown.borrow_and_update();
    let mut paused = false;
    let rest = sleep(REST_AFTER);
    tokio::pin!(rest);

    let result = loop {
        // A server paused in the middle of its first picture, or of a new desktop size, might
        // never draw the rest. Let it finish a whole screen for the window to return to.
        let needed = visible || !desktop.complete();
        if needed && std::mem::take(&mut paused) && desktop.suppress_output {
            let resume = stage.encode_suppress_output(Some((desktop.image.width(), desktop.image.height()))).map_err(|e| e.to_string())?;
            write(&mut stream, &resume).await?;
        }
        let outputs = tokio::select! {
            () = &mut publish, if dirty && visible => {
                emit(desktop.picture());
                dirty = false;
                continue;
            }
            () = &mut rest, if !needed && !paused && desktop.suppress_output => {
                let pause = stage.encode_suppress_output(None).map_err(|e| e.to_string())?;
                write(&mut stream, &pause).await?;
                paused = true;
                continue;
            }
            // This fails once the client is dropped. The closed input then ends the loop.
            Ok(()) = shown.changed() => {
                visible = *shown.borrow_and_update();
                if !visible {
                    rest.as_mut().reset(Instant::now() + REST_AFTER);
                } else if dirty {
                    // Show what the client has before it asks the server for more. The answer can
                    // be slow or never come.
                    emit(desktop.picture());
                    dirty = false;
                }
                continue;
            }
            event = input.recv() => {
                let Some(event) = event else { break Ok(()) };
                let events = input::encode(event);
                if events.is_empty() {
                    continue;
                }
                if !held.record(event, desktop.image.width(), desktop.image.height()) {
                    break Err("The remote computer stopped accepting input.".to_owned());
                }
                desktop.input(&mut stage, &events)
            }
            incoming = stream.read_pdu() => {
                let (action, packet) = match incoming {
                    Ok(frame) => frame,
                    Err(error) => {
                        if dirty && visible {
                            emit(desktop.picture());
                        }
                        if error.kind() == std::io::ErrorKind::UnexpectedEof {
                            return Err("The remote computer closed the RDP connection.".into());
                        }
                        return Err(error.to_string());
                    }
                };
                if action == Action::FastPath {
                    desktop.check_fragments(&packet)?;
                }
                stage.process(&mut desktop.image, action, &packet, stream.last_read_at())
            }
        }
        .map_err(|e| e.to_string())?;

        for output in outputs {
            match output {
                Output::ResponseFrame(bytes) => write(&mut stream, &bytes).await?,
                Output::GraphicsUpdate(_) if !dirty => {
                    // Start a single timer on the first change. More tiles cannot postpone the picture.
                    publish.as_mut().reset(Instant::now() + FRAME_INTERVAL);
                    dirty = true;
                }
                Output::PointerDefault | Output::PointerHidden => {
                    let hidden = matches!(output, Output::PointerHidden);
                    if hidden != cursor_hidden {
                        cursor_hidden = hidden;
                        emit(Event::CursorHidden(hidden));
                    }
                }
                Output::DeactivateAll => {
                    desktop =
                        timeout(IO_TIMEOUT, reactivate(&mut stream, &mut stage, result.activation_factory.create())).await.map_err(|_| "The RDP server did not finish changing the display.")??;
                    dirty = false;
                    if cursor_hidden {
                        cursor_hidden = false;
                        emit(Event::CursorHidden(false));
                    }
                    emit(desktop.connected());
                }
                Output::MultitransportRequest(request) => {
                    let response = stage.encode_multitransport_response(&MultitransportResponsePdu::abort(request.request_id)).map_err(|e| e.to_string())?;
                    write(&mut stream, &response).await?;
                }
                Output::ServerRedirection(_) => return Err(REDIRECT.into()),
                Output::Terminate(reason) => {
                    if dirty && visible {
                        emit(desktop.picture());
                    }
                    return disconnected(&mut stage, reason);
                }
                _ => {}
            }
        }
        // A paused server draws the whole desktop again when it resumes.
        if stage.take_bitmap_recovery_request() && !paused {
            let requests = stage.request_full_redraw(desktop.image.width(), desktop.image.height(), desktop.refresh_rect, desktop.suppress_output).map_err(|e| e.to_string())?;
            for request in requests {
                write(&mut stream, &request).await?;
            }
        }
    };

    // Release input before the shutdown request. Use the current desktop's
    // capabilities, even if it resized while a key was down.
    let releases = held.releases(desktop.image.width(), desktop.image.height());
    let mut closing = desktop.input(&mut stage, &releases).map_err(|e| e.to_string())?;
    closing.extend(stage.graceful_shutdown().map_err(|e| e.to_string())?);
    for output in closing {
        if let Output::ResponseFrame(bytes) = output {
            write(&mut stream, &bytes).await?;
        }
    }
    let _ = stream.get_inner_mut().0.shutdown().await;
    result
}

#[cfg(test)]
mod tests;
