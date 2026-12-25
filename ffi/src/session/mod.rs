pub mod image;

/// Encodes windowing orders as a complete slow-path Orders update ([MS-RDPBCGR] 2.2.9.1.1.3.1
/// Slow-Path Graphics Update carrying an [MS-RDPEGDI] 2.2.2.1 Orders Update), the byte form this
/// API exposed before orders were decoded.
///
/// Orders the session decoded always encode; see
/// [`encode_slow_path_windowing_orders_update`](ironrdp::pdu::window::encode_slow_path_windowing_orders_update).
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
fn encode_slow_path_orders_update(
    orders: &[ironrdp::pdu::window::WindowingOrder],
) -> ironrdp::core::EncodeResult<Vec<u8>> {
    let mut update = vec![0; ironrdp::pdu::window::slow_path_windowing_orders_update_size(orders)];
    ironrdp::pdu::window::encode_slow_path_windowing_orders_update(
        orders,
        &mut ironrdp::core::WriteCursor::new(&mut update),
    )?;
    Ok(update)
}

/// A snapshot of the graphics pipeline's per-codec counts; zeros while its channel is not open.
fn graphics_codec_stats(stage: &ironrdp::session::ActiveStage) -> ffi::GraphicsCodecStats {
    let channel = stage.get_dvc::<ironrdp_egfx::client::GraphicsPipelineClient>();
    let available = channel.is_some();
    let stats = channel.map(|gfx| gfx.processor().codec_stats()).unwrap_or_default();

    ffi::GraphicsCodecStats {
        available,
        h264_offered: stats.h264_offered,
        uncompressed_pictures: stats.uncompressed.pictures,
        uncompressed_pixels: stats.uncompressed.pixels,
        uncompressed_nanos: stats.uncompressed.nanos,
        remote_fx_pictures: stats.remote_fx.pictures,
        remote_fx_pixels: stats.remote_fx.pixels,
        remote_fx_nanos: stats.remote_fx.nanos,
        clear_codec_pictures: stats.clear_codec.pictures,
        clear_codec_pixels: stats.clear_codec.pixels,
        clear_codec_nanos: stats.clear_codec.nanos,
        planar_pictures: stats.planar.pictures,
        planar_pixels: stats.planar.pixels,
        planar_nanos: stats.planar.nanos,
        avc420_pictures: stats.avc420.pictures,
        avc420_pixels: stats.avc420.pixels,
        avc420_nanos: stats.avc420.nanos,
        alpha_pictures: stats.alpha.pictures,
        alpha_pixels: stats.alpha.pixels,
        alpha_nanos: stats.alpha.nanos,
        avc444_pictures: stats.avc444.pictures,
        avc444_pixels: stats.avc444.pixels,
        avc444_nanos: stats.avc444.nanos,
        avc444v2_pictures: stats.avc444v2.pictures,
        avc444v2_pixels: stats.avc444v2.pixels,
        avc444v2_nanos: stats.avc444v2.nanos,
        progressive_pictures: stats.progressive.pictures,
        progressive_pixels: stats.progressive.pixels,
        progressive_nanos: stats.progressive.nanos,
        solid_fill_commands: stats.solid_fill.pictures,
        solid_fill_pixels: stats.solid_fill.pixels,
        solid_fill_nanos: stats.solid_fill.nanos,
        surface_to_surface_commands: stats.surface_to_surface.pictures,
        surface_to_surface_pixels: stats.surface_to_surface.pixels,
        surface_to_surface_nanos: stats.surface_to_surface.nanos,
        cache_to_surface_commands: stats.cache_to_surface.pictures,
        cache_to_surface_pixels: stats.cache_to_surface.pixels,
        cache_to_surface_nanos: stats.cache_to_surface.nanos,
        h264_convert_nanos: stats.h264_convert_nanos,
    }
}

#[diplomat::bridge]
pub mod ffi {
    use std::collections::VecDeque;

    use super::image::ffi::DecodedImage;
    use crate::clipboard::message::ffi::{
        ClipboardFormatId, ClipboardFormatIterator, ClipboardMessage, FormatDataResponse,
    };
    use crate::connector::activation::ffi::ConnectionActivationSequence;
    use crate::connector::result::ffi::ConnectionResult;
    use crate::dvc::dvc_pipe_proxy_message_queue::ffi::DvcPipeProxyMessage;
    use crate::error::ffi::IronRdpError;
    use crate::error::{IncorrectEnumTypeError, ValueConsumedError};
    use crate::graphics::ffi::DecodedPointer;
    use crate::input::ffi::{PenFrameBuilder, TouchFrameBuilder};
    use crate::pdu::ffi::{Action, FastPathInputEventIterator, InclusiveRectangle};
    use crate::utils::ffi::{Position, VecU8};

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct ActiveStage(
        pub ironrdp::session::ActiveStage,
        pub ironrdp::connector::connection_activation::ConnectionActivationFactory,
    );

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque]
    pub struct ActiveStageOutput(pub ironrdp::session::ActiveStageOutput);

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct ActiveStageOutputIterator(pub VecDeque<ironrdp::session::ActiveStageOutput>);

    #[diplomat::opaque_mut]
    pub struct MonitorLayoutIterator(pub VecDeque<ironrdp::pdu::gcc::Monitor>);

    #[diplomat::opaque]
    pub struct MonitorLayoutEntry(pub ironrdp::pdu::gcc::Monitor);

    /// What the MS-RDPEI channel accepts.
    pub struct RdpeiInputState {
        /// The channel negotiated touch input.
        pub touch: bool,
        /// The channel negotiated pen input.
        pub pen: bool,
        /// Up to four pens may be injected at once.
        pub multipen: bool,
        /// The server paused input transmission; pending frames are held until it resumes.
        pub suspended: bool,
    }

    /// What the server has drawn through the graphics pipeline ([MS-RDPEGFX]) since the connection
    /// started, counted by codec. Each `_pictures` field counts drawing commands and each `_pixels`
    /// field the pixels they cover. Each `_nanos` field is the time spent handling them: decoding and
    /// compositing, measured on the session's read loop.
    ///
    /// The counts only grow, so a client gets rates by subtracting an earlier snapshot. They are all
    /// zero, and `available` is false, until the server has opened the graphics channel.
    /// A picture counts when it arrives, whether or not it then decodes. Progressive counts the tiles
    /// that decoded. `SolidFill`, `SurfaceToSurface` and `CacheToSurface` commands are counted as well;
    /// they carry no codec, and `CacheToSurface` repeats pixels the server sent earlier.
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/
    pub struct GraphicsCodecStats {
        /// The graphics channel is open. False when it was never attached or the server did not open it.
        pub available: bool,
        /// The AVC capability sets were offered to the server, because an H.264 decoder started.
        /// The server still decides whether to use them: check the `avc420` and `avc444` counts.
        pub h264_offered: bool,
        pub uncompressed_pictures: u64,
        pub uncompressed_pixels: u64,
        pub uncompressed_nanos: u64,
        pub remote_fx_pictures: u64,
        pub remote_fx_pixels: u64,
        pub remote_fx_nanos: u64,
        pub clear_codec_pictures: u64,
        pub clear_codec_pixels: u64,
        pub clear_codec_nanos: u64,
        pub planar_pictures: u64,
        pub planar_pixels: u64,
        pub planar_nanos: u64,
        /// H.264 AVC420.
        pub avc420_pictures: u64,
        pub avc420_pixels: u64,
        pub avc420_nanos: u64,
        pub alpha_pictures: u64,
        pub alpha_pixels: u64,
        pub alpha_nanos: u64,
        /// H.264 AVC444.
        pub avc444_pictures: u64,
        pub avc444_pixels: u64,
        pub avc444_nanos: u64,
        /// H.264 AVC444v2.
        pub avc444v2_pictures: u64,
        pub avc444v2_pixels: u64,
        pub avc444v2_nanos: u64,
        /// RemoteFX Progressive.
        pub progressive_pictures: u64,
        pub progressive_pixels: u64,
        pub progressive_nanos: u64,
        pub solid_fill_commands: u64,
        pub solid_fill_pixels: u64,
        pub solid_fill_nanos: u64,
        pub surface_to_surface_commands: u64,
        pub surface_to_surface_pixels: u64,
        pub surface_to_surface_nanos: u64,
        pub cache_to_surface_commands: u64,
        pub cache_to_surface_pixels: u64,
        pub cache_to_surface_nanos: u64,
        /// Nanoseconds of the `avc420` and `avc444` figures spent converting decoded YUV to RGBA; part of those
        /// figures, not extra.
        pub h264_convert_nanos: u64,
    }

    impl ActiveStageOutputIterator {
        pub fn len(&self) -> usize {
            self.0.len()
        }

        pub fn is_empty(&self) -> bool {
            self.0.is_empty()
        }

        pub fn next(&mut self) -> Option<Box<ActiveStageOutput>> {
            self.0.pop_front().map(ActiveStageOutput).map(Box::new)
        }
    }

    impl MonitorLayoutIterator {
        pub fn len(&self) -> usize {
            self.0.len()
        }

        pub fn is_empty(&self) -> bool {
            self.0.is_empty()
        }

        pub fn next(&mut self) -> Option<Box<MonitorLayoutEntry>> {
            self.0.pop_front().map(MonitorLayoutEntry).map(Box::new)
        }
    }

    impl MonitorLayoutEntry {
        #[diplomat::attr(auto, getter = "left")]
        pub fn get_left(&self) -> i32 {
            self.0.left
        }

        #[diplomat::attr(auto, getter = "top")]
        pub fn get_top(&self) -> i32 {
            self.0.top
        }

        #[diplomat::attr(auto, getter = "right")]
        pub fn get_right(&self) -> i32 {
            self.0.right
        }

        #[diplomat::attr(auto, getter = "bottom")]
        pub fn get_bottom(&self) -> i32 {
            self.0.bottom
        }

        pub fn is_primary(&self) -> bool {
            self.0.flags.contains(ironrdp::pdu::gcc::MonitorFlags::PRIMARY)
        }
    }

    impl ActiveStage {
        pub fn new(connection_result: &mut ConnectionResult) -> Result<Box<Self>, Box<IronRdpError>> {
            let connection_result = connection_result
                .0
                .take()
                .ok_or_else(|| ValueConsumedError::for_item("connection_result"))?;

            // Retain the factory to drive the Deactivation-Reactivation Sequence.
            let activation_factory = connection_result.activation_factory;

            let window_support_level = connection_result.window_support_level;
            let mut stage = ironrdp::session::ActiveStageBuilder {
                static_channels: connection_result.static_channels,
                user_channel_id: connection_result.user_channel_id,
                io_channel_id: connection_result.io_channel_id,
                message_channel_id: connection_result.message_channel_id,
                share_id: connection_result.share_id,
                compression_type: connection_result.compression_type,
                enable_server_pointer: connection_result.enable_server_pointer,
                pointer_software_rendering: connection_result.pointer_software_rendering,
            }
            .build();
            stage.set_window_support_level(window_support_level);

            Ok(Box::new(ActiveStage(stage, activation_factory)))
        }

        /// Produces a fresh connection activation sequence to drive the Deactivation-Reactivation
        /// Sequence.
        ///
        /// Call this upon receiving a [`ActiveStageOutputType::DeactivateAll`] output, drive the
        /// returned sequence until it is finalized, then discard it.
        pub fn create_connection_activation(&self) -> Box<ConnectionActivationSequence> {
            Box::new(ConnectionActivationSequence(Box::new(self.1.create())))
        }

        pub fn process(
            &mut self,
            image: &mut DecodedImage,
            action: &Action,
            payload: &[u8],
        ) -> Result<Box<ActiveStageOutputIterator>, Box<IronRdpError>> {
            // The .NET host calls this right after reading each frame, so the call time stands in
            // for the arrival time.
            let mut outputs = self
                .0
                .process(&mut image.0, action.0, payload, Some(crate::utils::monotonic_now()))?;
            // After DeactivateAll the frame would carry pre-reactivation channel IDs; after
            // Terminate there is no session left. The next poll flushes them instead.
            let session_continues = !outputs.iter().any(|output| {
                matches!(
                    output,
                    ironrdp::session::ActiveStageOutput::DeactivateAll
                        | ironrdp::session::ActiveStageOutput::Terminate(_)
                )
            });
            if session_continues {
                outputs.extend(self.poll_rdpdr_deferred_output()?);
            }
            Ok(Box::new(ActiveStageOutputIterator(outputs.into())))
        }

        /// Collects RDPDR completions that finished asynchronously (e.g. smartcard waits).
        ///
        /// [`Self::process`] already collects them after each frame. Also call this on a short
        /// timer (e.g. every 50 ms) so that they reach the server while it sends no frames. Do
        /// not call it concurrently with other methods of this `ActiveStage`.
        pub fn poll_rdpdr_deferred(&mut self) -> Result<Box<ActiveStageOutputIterator>, Box<IronRdpError>> {
            let outputs = self.poll_rdpdr_deferred_output()?;
            Ok(Box::new(ActiveStageOutputIterator(outputs.into())))
        }

        pub fn process_fastpath_input(
            &mut self,
            image: &mut DecodedImage,
            fastpath_input: &FastPathInputEventIterator,
        ) -> Result<Box<ActiveStageOutputIterator>, Box<IronRdpError>> {
            Ok(self
                .0
                .process_fastpath_input(&mut image.0, &fastpath_input.0)
                .map(|outputs| Box::new(ActiveStageOutputIterator(outputs.into())))?)
        }

        pub fn initiate_clipboard_copy(
            &mut self,
            formats: &ClipboardFormatIterator,
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            let clipboard = self
                .0
                .get_svc_processor_mut::<ironrdp::cliprdr::CliprdrClient>()
                .ok_or("clipboard svc processor not found in active stage")?;

            let formats = crate::clipboard::callback::local_formats(clipboard, &formats.0);
            let result = clipboard.initiate_copy(&formats)?;

            let frame = self.0.process_svc_processor_messages(result)?;

            Ok(Box::new(VecU8(frame)))
        }

        /// Requests the remote clipboard's data in `format_id`, returning the frame to send.
        ///
        /// With `CallbackCliprdr`, the answer arrives as a `FormatDataResponse` event naming
        /// `format_id`; the frame is empty when the paste failed at once.
        pub fn initiate_clipboard_paste(
            &mut self,
            format_id: &ClipboardFormatId,
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            let format_id = format_id.0;
            let clipboard = self
                .0
                .get_svc_processor_mut::<ironrdp::cliprdr::CliprdrClient>()
                .ok_or("clipboard svc processor not found in active stage")?;

            let result = crate::clipboard::callback::initiate_paste(clipboard, format_id)?;

            let frame = self.0.process_svc_processor_messages(result)?;

            Ok(Box::new(VecU8(frame)))
        }

        pub fn submit_clipboard_format_data(
            &mut self,
            format_data_response: &mut FormatDataResponse,
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            let data = format_data_response
                .0
                .take()
                .ok_or_else(|| ValueConsumedError::for_item("format_data_response"))?;
            let clipboard = self
                .0
                .get_svc_processor::<ironrdp::cliprdr::CliprdrClient>()
                .ok_or("clipboard svc processor not found in active stage")?;

            let result = clipboard.submit_format_data(data)?;

            let frame = self.0.process_svc_processor_messages(result)?;

            Ok(Box::new(VecU8(frame)))
        }

        /// Hands any message of the clipboard backend (e.g. `WinCliprdr`) to the clipboard
        /// channel, file transfer messages included, and returns the frame to send.
        ///
        /// The frame is empty when there is nothing to send. A backend `Error` message is
        /// returned as an error. Errors only concern that message: the session can go on.
        pub fn submit_clipboard_message(
            &mut self,
            message: &ClipboardMessage,
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            use ironrdp::cliprdr::backend::ClipboardMessage as Message;

            let clipboard = self
                .0
                .get_svc_processor_mut::<ironrdp::cliprdr::CliprdrClient>()
                .ok_or("clipboard svc processor not found in active stage")?;

            let result = match &message.0 {
                Message::SendInitiateCopy(formats) => clipboard.initiate_copy(formats)?,
                Message::SendInitiateFileCopy(files) => clipboard.initiate_file_copy(files.clone())?,
                Message::SendInitiateFileCopyWithFormats { files, formats } => {
                    clipboard.initiate_file_copy_with_formats(files.clone(), formats)?
                }
                Message::SendFormatData(response) => clipboard.submit_format_data(response.clone())?,
                Message::SendInitiatePaste(format) => crate::clipboard::callback::initiate_paste(clipboard, *format)?,
                Message::SendFileContentsRequest(request) => clipboard.request_file_contents(request.clone())?,
                Message::SendFileContentsResponse(response) => clipboard.submit_file_contents(response.clone())?,
                Message::Error(error) => {
                    let error: &dyn ironrdp::cliprdr::backend::ClipboardError = error.as_ref();
                    return Err(error.into());
                }
            };

            let frame = self.0.process_svc_processor_messages(result)?;

            Ok(Box::new(VecU8(frame)))
        }

        /// Expires clipboard locks and file transfers that timed out, returning the frame to send
        /// (empty when there is nothing to send).
        ///
        /// Call it every few seconds while file transfer is enabled on the clipboard backend.
        pub fn drive_clipboard_timeouts(&mut self) -> Result<Box<VecU8>, Box<IronRdpError>> {
            let clipboard = self
                .0
                .get_svc_processor_mut::<ironrdp::cliprdr::CliprdrClient>()
                .ok_or("clipboard svc processor not found in active stage")?;

            let result = clipboard.drive_timeouts()?;

            let frame = self.0.process_svc_processor_messages(result)?;

            Ok(Box::new(VecU8(frame)))
        }

        pub fn send_dvc_pipe_proxy_message(
            &mut self,
            message: &mut DvcPipeProxyMessage,
        ) -> Result<Box<VecU8>, Box<IronRdpError>> {
            let messages = core::mem::take(&mut message.0.1);

            if messages.is_empty() {
                return Err("no dvc messages to send (message sent twice?)".into());
            }

            let frame = self.0.encode_dvc_messages(messages)?;
            Ok(Box::new(VecU8(frame)))
        }

        pub fn graceful_shutdown(&mut self) -> Result<Box<ActiveStageOutputIterator>, Box<IronRdpError>> {
            let outputs = self.0.graceful_shutdown()?;
            Ok(Box::new(ActiveStageOutputIterator(outputs.into())))
        }

        /// What the MS-RDPEI channel accepts right now; every field is false until the channel
        /// is attached, open and has exchanged `SC_READY` / `CS_READY`.
        #[diplomat::attr(auto, getter = "rdpei_input_state")]
        pub fn get_rdpei_input_state(&self) -> RdpeiInputState {
            let state = self.0.rdpei_input_state();
            RdpeiInputState {
                touch: state.touch,
                pen: state.pen,
                multipen: state.multipen,
                suspended: state.suspended,
            }
        }

        /// What the server has drawn through the graphics pipeline so far, by codec. See
        /// `GraphicsCodecStats`; all zero until the graphics channel opens.
        #[diplomat::attr(auto, getter = "graphics_codec_stats")]
        pub fn get_graphics_codec_stats(&self) -> GraphicsCodecStats {
            super::graphics_codec_stats(&self.0)
        }

        /// Encodes the oldest frames pending in `touches` as one `RDPINPUT_TOUCH_EVENT_PDU` on the
        /// MS-RDPEI channel and returns the frame to write to the transport.
        ///
        /// Returns `None` when no frame is pending.
        /// One PDU carries at most 32767 frames, so call again while `touches` has pending frames.
        /// Fails, and leaves the frames pending, when the channel is missing, not ready, or suspended
        /// ([MS-RDPEI] 3.3.5.4 "Processing an RDPINPUT_SUSPEND_INPUT_PDU message"), or when the
        /// event cannot be encoded.
        ///
        /// [MS-RDPEI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpei/deb1ca39-344a-467a-b9d4-dfe196b46c9d
        pub fn encode_rdpei_touch(
            &mut self,
            touches: &mut TouchFrameBuilder,
        ) -> Result<Option<Box<VecU8>>, Box<IronRdpError>> {
            let state = self.0.rdpei_input_state();
            if !state.touch {
                return Err("RDPEI channel is not ready".into());
            }
            if state.suspended {
                return Err("RDPEI input is suspended".into());
            }

            let Some(event) = touches.take_event() else {
                return Ok(None);
            };

            let Some(encoded) = self.0.encode_rdpei_touch(event.clone()) else {
                touches.restore(event);
                return Err("RDPEI channel is not available".into());
            };

            match encoded {
                Ok(frame) => Ok(Some(Box::new(VecU8(frame)))),
                Err(error) => {
                    touches.restore(event);
                    Err(error.into())
                }
            }
        }

        /// Encodes the oldest frames pending in `pens` as one `RDPINPUT_PEN_EVENT_PDU` on the MS-RDPEI
        /// channel and returns the frame to write to the transport.
        ///
        /// Returns `None` when no frame is pending.
        /// One PDU carries at most 32767 frames, so call again while `pens` has pending frames.
        /// Fails, and leaves the frames pending, when the channel is missing, not ready, did not
        /// negotiate pen input (protocol version 2 or later), or is suspended, or when the event cannot
        /// be encoded.
        pub fn encode_rdpei_pen(
            &mut self,
            pens: &mut PenFrameBuilder,
        ) -> Result<Option<Box<VecU8>>, Box<IronRdpError>> {
            let state = self.0.rdpei_input_state();
            if !state.touch {
                return Err("RDPEI channel is not ready".into());
            }
            if !state.pen {
                return Err("RDPEI pen input is not negotiated".into());
            }
            if state.suspended {
                return Err("RDPEI input is suspended".into());
            }

            let Some(event) = pens.take_event() else {
                return Ok(None);
            };

            let Some(encoded) = self.0.encode_rdpei_pen(event.clone()) else {
                pens.restore(event);
                return Err("RDPEI channel is not available".into());
            };

            match encoded {
                Ok(frame) => Ok(Some(Box::new(VecU8(frame)))),
                Err(error) => {
                    pens.restore(event);
                    Err(error.into())
                }
            }
        }

        /// Encodes an `RDPINPUT_DISMISS_HOVERING_CONTACT_PDU` for the touch contact `contact_id`
        /// ([MS-RDPEI] 2.2.3.6), telling the server to stop tracking a contact that hovers over
        /// the surface.
        ///
        /// Fails when the channel is missing or not ready.
        ///
        /// [MS-RDPEI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpei/deb1ca39-344a-467a-b9d4-dfe196b46c9d
        pub fn encode_rdpei_dismiss_hovering(&mut self, contact_id: u8) -> Result<Box<VecU8>, Box<IronRdpError>> {
            if !self.0.rdpei_input_state().touch {
                return Err("RDPEI channel is not ready".into());
            }
            let frame = self
                .0
                .encode_rdpei_dismiss_hovering(contact_id)
                .ok_or("RDPEI channel is not available")??;
            Ok(Box::new(VecU8(frame)))
        }

        /// Reports whether the Display Control Virtual Channel can carry a resize request.
        ///
        /// Check this after each `process` call: it becomes `Ready` once the server's
        /// capabilities PDU is processed, which is when `encoded_resize` starts returning frames.
        #[diplomat::attr(auto, getter = "display_control_state")]
        pub fn get_display_control_state(&self) -> DisplayControlState {
            match self.0.display_control_ready() {
                None => DisplayControlState::Unavailable,
                Some(false) => DisplayControlState::Pending,
                Some(true) => DisplayControlState::Ready,
            }
        }

        /// Returns the capabilities the server sent over the Display Control Virtual Channel,
        /// or `None` while `display_control_state` is not `Ready`.
        #[diplomat::attr(auto, getter = "display_control_capabilities")]
        pub fn get_display_control_capabilities(&self) -> Option<Box<DisplayControlCapabilities>> {
            self.0
                .display_control_capabilities()
                .map(DisplayControlCapabilities)
                .map(Box::new)
        }

        /// Encodes a resize request for the Display Control Virtual Channel.
        ///
        /// Returns `None` while `display_control_state` is not `Ready`.
        pub fn encoded_resize(
            &mut self,
            width: u32,
            height: u32,
        ) -> Result<Option<Box<ActiveStageOutputIterator>>, Box<IronRdpError>> {
            let (width, height) = ironrdp::displaycontrol::pdu::MonitorLayoutEntry::adjust_display_size(width, height);
            Ok(self
                .0
                .encode_resize(width, height, None, Some((width, height)))
                .map(|outputs| {
                    outputs.map(|outputs| {
                        Box::new(ActiveStageOutputIterator(
                            vec![ironrdp::session::ActiveStageOutput::ResponseFrame(outputs)].into(),
                        ))
                    })
                })
                .transpose()?)
        }

        /// Encodes a resize request like `encoded_resize`, asking the server to scale its desktop by `scale_factor`
        /// percent, clamped to 100 to 500, with the matching device scale factor of 100, 140 or 180
        /// ([MS-RDPEDISP] 2.2.2.2.1).
        ///
        /// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/
        pub fn encoded_resize_with_scale(
            &mut self,
            width: u32,
            height: u32,
            scale_factor: u32,
        ) -> Result<Option<Box<ActiveStageOutputIterator>>, Box<IronRdpError>> {
            let (width, height) = ironrdp::displaycontrol::pdu::MonitorLayoutEntry::adjust_display_size(width, height);
            Ok(self
                .0
                .encode_resize(width, height, Some(scale_factor), None)
                .transpose()?
                .map(|frame| {
                    Box::new(ActiveStageOutputIterator(
                        vec![ironrdp::session::ActiveStageOutput::ResponseFrame(frame)].into(),
                    ))
                }))
        }

        /// Encodes a request for the Display Control Virtual Channel to change to the monitors of `layout`.
        ///
        /// The layout must have exactly one primary monitor, no overlapping monitors, and every monitor touching
        /// another ([MS-RDPEDISP] 2.2.2.2); monitors past the server's `max_num_monitors` are dropped.
        /// Returns `None` while `display_control_state` is not `Ready`.
        /// Fails when the layout breaks a rule above or covers more than the server's `max_monitor_area`; keep the
        /// current layout then.
        ///
        /// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/
        pub fn encoded_monitor_layout(
            &mut self,
            layout: &DisplayMonitorLayout,
        ) -> Result<Option<Box<ActiveStageOutputIterator>>, Box<IronRdpError>> {
            let layout = ironrdp::displaycontrol::pdu::DisplayControlMonitorLayout::new(&layout.0)?;
            Ok(self.0.encode_monitor_layout(&layout).transpose()?.map(|frame| {
                Box::new(ActiveStageOutputIterator(
                    vec![ironrdp::session::ActiveStageOutput::ResponseFrame(frame)].into(),
                ))
            }))
        }

        pub fn set_fastpath_processor(
            &mut self,
            io_channel_id: u16,
            user_channel_id: u16,
            share_id: u32,
            enable_server_pointer: bool,
            pointer_software_rendering: bool,
        ) {
            let static_channel_chunk_size = self.0.static_channel_chunk_size();
            debug_assert!(self.0.reactivate(
                io_channel_id,
                user_channel_id,
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
                static_channel_chunk_size,
            ));
        }

        /// Rebuilds active-stage processors for a Deactivation-Reactivation Sequence.
        ///
        /// This retains negotiated bulk compression and applies the refreshed server-pointer state
        /// and static channel chunk size.
        #[expect(
            clippy::too_many_arguments,
            reason = "the C-compatible reactivation entry point exposes the negotiated activation fields"
        )]
        pub fn reactivate(
            &mut self,
            io_channel_id: u16,
            user_channel_id: u16,
            share_id: u32,
            enable_server_pointer: bool,
            pointer_software_rendering: bool,
            static_channel_chunk_size: usize,
            window_support_level: i8,
        ) -> Result<(), Box<IronRdpError>> {
            let window_support_level = match window_support_level {
                -1 => None,
                1 => Some(ironrdp::pdu::rdp::capability_sets::WindowSupportLevel::Supported),
                2 => Some(ironrdp::pdu::rdp::capability_sets::WindowSupportLevel::SupportedEx),
                _ => return Err("invalid Window List support level".into()),
            };
            if !self.0.reactivate(
                io_channel_id,
                user_channel_id,
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
                static_channel_chunk_size,
            ) {
                return Err("invalid static channel chunk size".into());
            }
            self.0.set_window_support_level(window_support_level);

            Ok(())
        }

        #[diplomat::attr(auto, setter = "enable_server_pointer")]
        pub fn set_enable_server_pointer(&mut self, enable_server_pointer: bool) {
            self.0.set_enable_server_pointer(enable_server_pointer);
        }

        fn poll_rdpdr_deferred_output(
            &mut self,
        ) -> Result<Vec<ironrdp::session::ActiveStageOutput>, Box<IronRdpError>> {
            let Some(rdpdr) = self.0.get_svc_processor_mut::<ironrdp::rdpdr::Rdpdr>() else {
                return Ok(Vec::new());
            };

            let messages = rdpdr.poll_deferred_messages()?;
            if messages.is_empty() {
                return Ok(Vec::new());
            }

            let frame = self
                .0
                .process_svc_messages_by_name(&ironrdp::rdpdr::Rdpdr::NAME, messages)?;
            Ok(vec![ironrdp::session::ActiveStageOutput::ResponseFrame(frame)])
        }
    }

    /// Whether the Display Control Virtual Channel ([MS-RDPEDISP]) accepts resize requests.
    ///
    /// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp
    pub enum DisplayControlState {
        /// No Display Control client is configured; see `ClientConnector.with_dynamic_channel_display_control`.
        Unavailable = 0,
        /// The channel is configured but still opening or waiting for the server's capabilities PDU.
        Pending = 1,
        /// The server's capabilities were received; `ActiveStage.encoded_resize` returns frames.
        Ready = 2,
    }

    /// The DISPLAYCONTROL_CAPS_PDU ([MS-RDPEDISP] 2.2.2.1) the server sent.
    ///
    /// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/8989a211-984e-4ecc-80f3-60694fc4b476
    #[diplomat::opaque]
    pub struct DisplayControlCapabilities(pub ironrdp::displaycontrol::pdu::DisplayControlCapabilities);

    impl DisplayControlCapabilities {
        /// The maximum number of monitors the server accepts in a monitor layout.
        #[diplomat::attr(auto, getter = "max_num_monitors")]
        pub fn get_max_num_monitors(&self) -> u32 {
            self.0.max_num_monitors()
        }

        /// The maximum total area, in square pixels, of a monitor layout.
        #[diplomat::attr(auto, getter = "max_monitor_area")]
        pub fn get_max_monitor_area(&self) -> u64 {
            self.0.max_monitor_area()
        }
    }

    /// The monitors of a DISPLAYCONTROL_MONITOR_LAYOUT_PDU ([MS-RDPEDISP] 2.2.2.2), for
    /// `ActiveStage::encoded_monitor_layout`.
    ///
    /// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/
    #[diplomat::opaque_mut]
    #[derive(Default)]
    pub struct DisplayMonitorLayout(pub Vec<ironrdp::displaycontrol::pdu::MonitorLayoutEntry>);

    impl DisplayMonitorLayout {
        pub fn new() -> Box<DisplayMonitorLayout> {
            Box::<DisplayMonitorLayout>::default()
        }

        /// Adds a monitor of `width` x `height` pixels with its upper-left corner at (`left`, `top`).
        ///
        /// Unlike `ConfigBuilder::add_monitor`, this takes a size rather than inclusive bounds, as
        /// [MS-RDPEDISP] 2.2.2.2.1 does.
        /// The width and height must be 200 to 8192 pixels, and an odd width is rounded down to an even one.
        /// The primary monitor must be at (0, 0).
        /// Fails when one of these does not hold; the layout as a whole is checked by `encoded_monitor_layout`.
        ///
        /// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/
        pub fn add_monitor(
            &mut self,
            left: i32,
            top: i32,
            width: u32,
            height: u32,
            is_primary: bool,
        ) -> Result<(), Box<IronRdpError>> {
            use ironrdp::displaycontrol::pdu::MonitorLayoutEntry;

            let entry = if is_primary {
                MonitorLayoutEntry::new_primary(width, height)?
            } else {
                MonitorLayoutEntry::new_secondary(width, height)?
            };
            self.0.push(entry.with_position(left, top)?);
            Ok(())
        }

        /// Adds a monitor like `add_monitor`, scaled by `scale_factor` percent, 100 to 500, with the matching device
        /// scale factor of 100, 140 or 180 ([MS-RDPEDISP] 2.2.2.2.1).
        /// Fails as `add_monitor` does, or for a factor out of range.
        ///
        /// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/
        pub fn add_monitor_with_scale(
            &mut self,
            left: i32,
            top: i32,
            width: u32,
            height: u32,
            is_primary: bool,
            scale_factor: u32,
        ) -> Result<(), Box<IronRdpError>> {
            use ironrdp::displaycontrol::pdu::{DeviceScaleFactor, MonitorLayoutEntry};

            let entry = if is_primary {
                MonitorLayoutEntry::new_primary(width, height)?
            } else {
                MonitorLayoutEntry::new_secondary(width, height)?
            };
            self.0.push(
                entry
                    .with_position(left, top)?
                    .with_desktop_scale_factor(scale_factor)?
                    .with_device_scale_factor(DeviceScaleFactor::from_desktop_scale_factor(scale_factor)),
            );
            Ok(())
        }

        /// The number of monitors added.
        #[diplomat::attr(auto, getter = "count")]
        pub fn get_count(&self) -> usize {
            self.0.len()
        }
    }

    pub enum ActiveStageOutputType {
        ResponseFrame = 0,
        GraphicsUpdate = 1,
        PointerDefault = 2,
        PointerHidden = 3,
        PointerPosition = 4,
        PointerBitmap = 5,
        Terminate = 6,
        DeactivateAll = 7,
        MultitransportRequest = 8,
        /// Auto-detect network characteristics from server.
        /// Use `get_autodetect_network_characteristics()` to retrieve
        /// RTT and bandwidth values for connection quality monitoring.
        AutoDetect = 9,
        SaveSessionInfo = 10,
        AutoReconnectCookie = 11,
        WindowingOrders = 12,
        AutoReconnectFailed = 13,
        MonitorLayout = 14,
        /// RemoteApp window pixels from graphics pipeline surfaces mapped to RAIL windows.
        /// The pixels are not exposed yet: this binding does not enable RemoteApp,
        /// so servers do not map surfaces to windows.
        WindowSurfaceUpdates = 15,
        /// The server sent a Server Redirection PDU; use `get_server_redirection()` to read the target.
        ServerRedirection = 16,
        LogonErrors = 17,
        /// The ID of the remote session, reported with a completed logon.
        /// Use `get_session_id()` to retrieve it.
        SessionId = 18,
    }

    impl ActiveStageOutput {
        #[diplomat::attr(auto, getter = "enum_type")]
        pub fn get_enum_type(&self) -> ActiveStageOutputType {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::ResponseFrame { .. } => ActiveStageOutputType::ResponseFrame,
                ironrdp::session::ActiveStageOutput::GraphicsUpdate { .. } => ActiveStageOutputType::GraphicsUpdate,
                ironrdp::session::ActiveStageOutput::PointerDefault => ActiveStageOutputType::PointerDefault,
                ironrdp::session::ActiveStageOutput::PointerHidden => ActiveStageOutputType::PointerHidden,
                ironrdp::session::ActiveStageOutput::PointerPosition { .. } => ActiveStageOutputType::PointerPosition,
                ironrdp::session::ActiveStageOutput::PointerBitmap { .. } => ActiveStageOutputType::PointerBitmap,
                ironrdp::session::ActiveStageOutput::WindowingOrders(_) => ActiveStageOutputType::WindowingOrders,
                ironrdp::session::ActiveStageOutput::Terminate { .. } => ActiveStageOutputType::Terminate,
                ironrdp::session::ActiveStageOutput::DeactivateAll => ActiveStageOutputType::DeactivateAll,
                ironrdp::session::ActiveStageOutput::MultitransportRequest { .. } => {
                    ActiveStageOutputType::MultitransportRequest
                }
                ironrdp::session::ActiveStageOutput::AutoDetect { .. } => ActiveStageOutputType::AutoDetect,
                ironrdp::session::ActiveStageOutput::SaveSessionInfo { .. } => ActiveStageOutputType::SaveSessionInfo,
                ironrdp::session::ActiveStageOutput::AutoReconnectCookie { .. } => {
                    ActiveStageOutputType::AutoReconnectCookie
                }
                ironrdp::session::ActiveStageOutput::AutoReconnectFailed => ActiveStageOutputType::AutoReconnectFailed,
                ironrdp::session::ActiveStageOutput::MonitorLayout(_) => ActiveStageOutputType::MonitorLayout,
                ironrdp::session::ActiveStageOutput::WindowSurfaceUpdates(_) => {
                    ActiveStageOutputType::WindowSurfaceUpdates
                }
                ironrdp::session::ActiveStageOutput::LogonErrors(_) => ActiveStageOutputType::LogonErrors,
                ironrdp::session::ActiveStageOutput::SessionId(_) => ActiveStageOutputType::SessionId,
                ironrdp::session::ActiveStageOutput::ServerRedirection(_) => ActiveStageOutputType::ServerRedirection,
            }
        }

        #[diplomat::attr(auto, getter = "response_frame")]
        pub fn get_response_frame(&self) -> Result<Box<VecU8>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::ResponseFrame(frame) => Ok(Box::new(VecU8(frame.clone()))),
                _ => Err(IncorrectEnumTypeError::on_variant("ResponseFrame")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "graphics_update")]
        pub fn get_graphics_update(&self) -> Result<Box<InclusiveRectangle>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::GraphicsUpdate(rect) => {
                    Ok(Box::new(InclusiveRectangle(rect.clone())))
                }
                _ => Err(IncorrectEnumTypeError::on_variant("GraphicsUpdate")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "pointer_position")]
        pub fn get_pointer_position(&self) -> Result<Position, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::PointerPosition { x, y } => Ok(Position { x: *x, y: *y }),
                _ => Err(IncorrectEnumTypeError::on_variant("PointerPosition")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "pointer_bitmap")]
        pub fn get_pointer_bitmap(&self) -> Result<Box<DecodedPointer>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::PointerBitmap(decoded_pointer) => {
                    Ok(DecodedPointer(std::sync::Arc::clone(decoded_pointer)))
                }
                _ => Err(IncorrectEnumTypeError::on_variant("PointerBitmap")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
            .map(Box::new)
        }

        #[diplomat::attr(auto, getter = "windowing_orders")]
        pub fn get_windowing_orders(&self) -> Result<Box<VecU8>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::WindowingOrders(orders) => {
                    let update = super::encode_slow_path_orders_update(orders)?;
                    Ok(Box::new(VecU8(update)))
                }
                _ => Err(IncorrectEnumTypeError::on_variant("WindowingOrders")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "monitor_layout")]
        pub fn get_monitor_layout(&self) -> Result<Box<MonitorLayoutIterator>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::MonitorLayout(monitors) => {
                    Ok(Box::new(MonitorLayoutIterator(monitors.clone().into())))
                }
                _ => Err(IncorrectEnumTypeError::on_variant("MonitorLayout")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "session_id")]
        pub fn get_session_id(&self) -> Result<u32, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::SessionId(session_id) => Ok(*session_id),
                _ => Err(IncorrectEnumTypeError::on_variant("SessionId")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "server_redirection")]
        pub fn get_server_redirection(
            &self,
        ) -> Result<Box<crate::connector::result::ffi::ServerRedirection>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::ServerRedirection(redirection) => Ok(Box::new(
                    crate::connector::result::ffi::ServerRedirection(redirection.as_ref().clone()),
                )),
                _ => Err(IncorrectEnumTypeError::on_variant("ServerRedirection")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        #[diplomat::attr(auto, getter = "terminate")]
        pub fn get_terminate(&self) -> Result<Box<GracefulDisconnectReason>, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::Terminate(reason) => Ok(GracefulDisconnectReason(reason.clone())),
                _ => Err(IncorrectEnumTypeError::on_variant("Terminate")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
            .map(Box::new)
        }

        /// Returns the multitransport request ID and requested protocol.
        ///
        /// The security cookie is intentionally not exposed — it is sensitive
        /// and only needed internally for transport binding.
        #[expect(
            clippy::as_conversions,
            reason = "RequestedProtocol is #[repr(u16)], cast is lossless"
        )]
        #[diplomat::attr(auto, getter = "multitransport_request")]
        pub fn get_multitransport_request(&self) -> Result<MultitransportRequest, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::MultitransportRequest(pdu) => Ok(MultitransportRequest {
                    request_id: pdu.request_id,
                    requested_protocol: pdu.requested_protocol as u16,
                }),
                _ => Err(IncorrectEnumTypeError::on_variant("MultitransportRequest")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }

        /// Connection quality signals from the server's auto-detect mechanism.
        /// Returns RTT and bandwidth measurements for health monitoring.
        /// These values will feed into FramePacingFeedback when the
        /// library-level health observer traits from #1158 land.
        #[diplomat::attr(auto, getter = "autodetect_network_characteristics")]
        pub fn get_autodetect_network_characteristics(&self) -> Result<NetworkCharacteristics, Box<IronRdpError>> {
            match &self.0 {
                ironrdp::session::ActiveStageOutput::AutoDetect(
                    ironrdp::pdu::rdp::autodetect::AutoDetectRequest::NetworkCharacteristicsResult {
                        base_rtt_ms,
                        bandwidth_kbps,
                        average_rtt_ms,
                        ..
                    },
                ) => Ok(NetworkCharacteristics {
                    base_rtt_ms: base_rtt_ms.unwrap_or(0),
                    has_base_rtt: base_rtt_ms.is_some(),
                    average_rtt_ms: *average_rtt_ms,
                    bandwidth_kbps: bandwidth_kbps.unwrap_or(0),
                    has_bandwidth: bandwidth_kbps.is_some(),
                }),
                _ => Err(IncorrectEnumTypeError::on_variant("AutoDetect")
                    .of_enum("ActiveStageOutput")
                    .into()),
            }
        }
    }

    /// Connection quality measurements from server auto-detect (MS-RDPBCGR 2.2.14).
    pub struct NetworkCharacteristics {
        /// Lowest detected round-trip time in milliseconds.
        /// Only valid when `has_base_rtt` is true.
        pub base_rtt_ms: u32,
        pub has_base_rtt: bool,
        /// Current average round-trip time in milliseconds.
        pub average_rtt_ms: u32,
        /// Estimated bandwidth in kilobits per second.
        /// Only valid when `has_bandwidth` is true.
        pub bandwidth_kbps: u32,
        pub has_bandwidth: bool,
    }

    pub struct MultitransportRequest {
        pub request_id: u32,
        pub requested_protocol: u16,
    }

    #[diplomat::opaque]
    pub struct GracefulDisconnectReason(pub ironrdp::session::GracefulDisconnectReason);
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use ironrdp::pdu::gcc::{Monitor, MonitorFlags};

    use super::ffi::{ActiveStageOutput, ActiveStageOutputIterator, ActiveStageOutputType};
    use crate::error::ffi::IronRdpErrorKind;

    #[test]
    fn display_monitor_layout_rejects_monitors_the_channel_cannot_carry() {
        let mut layout = super::ffi::DisplayMonitorLayout::new();

        assert!(layout.add_monitor(10, 0, 1920, 1080, true).is_err());
        assert!(layout.add_monitor(0, 0, 100, 1080, true).is_err());
        assert!(layout.add_monitor(0, 0, 1920, 9000, true).is_err());
        assert!(layout.add_monitor(0, 0, 1920, 1080, true).is_ok());
        assert!(layout.add_monitor(-1280, 0, 1280, 1024, false).is_ok());
        assert_eq!(layout.get_count(), 2);
        assert!(ironrdp::displaycontrol::pdu::DisplayControlMonitorLayout::new(&layout.0).is_ok());
    }

    #[test]
    fn active_stage_output_iterator_preserves_response_frame_order() {
        let mut iterator = ActiveStageOutputIterator(VecDeque::from([
            ironrdp::session::ActiveStageOutput::ResponseFrame(vec![1]),
            ironrdp::session::ActiveStageOutput::ResponseFrame(vec![2]),
        ]));

        let first = iterator.next().unwrap();
        let ironrdp::session::ActiveStageOutput::ResponseFrame(first) = &first.0 else {
            panic!("expected a response frame");
        };
        assert_eq!(first, &[1]);

        let second = iterator.next().unwrap();
        let ironrdp::session::ActiveStageOutput::ResponseFrame(second) = &second.0 else {
            panic!("expected a response frame");
        };
        assert_eq!(second, &[2]);

        assert!(iterator.next().is_none());
    }

    // oracle: spec MS-RDPERP §2.2.1.3.2.2.1 (Version 1 is not a valid notification icon version);
    // the kind comes from `From<EncodeError> for Box<IronRdpError>` in ffi/src/error.rs
    #[test]
    fn windowing_orders_that_cannot_be_encoded_report_an_error() {
        use ironrdp::pdu::window::{NotifyIconOrder, NotifyIconState, WindowingOrder};

        let output = ActiveStageOutput(ironrdp::session::ActiveStageOutput::WindowingOrders(vec![
            WindowingOrder::NotifyIcon(NotifyIconOrder {
                window_id: 7,
                notify_icon_id: 1,
                is_new: false,
                state: Some(Box::new(NotifyIconState {
                    version: Some(1),
                    ..NotifyIconState::default()
                })),
            }),
        ]));

        let Err(error) = output.get_windowing_orders() else {
            panic!("invalid windowing orders should fail to encode");
        };
        assert!(matches!(error.get_kind(), IronRdpErrorKind::EncodeError));
    }

    // oracle: spec MS-RDPBCGR §2.2.9.1.1.3.1, MS-RDPEGDI §2.2.2.1 and MS-RDPERP §2.2.1.3.1.2.4
    #[test]
    fn active_stage_output_exposes_windowing_orders_as_a_slow_path_update() {
        use ironrdp::pdu::window::{WindowOrder, WindowOrderBody, WindowingOrder};

        let output = ActiveStageOutput(ironrdp::session::ActiveStageOutput::WindowingOrders(vec![
            WindowingOrder::Window(WindowOrder {
                window_id: 7,
                is_new: false,
                body: WindowOrderBody::Deleted,
            }),
        ]));

        let Ok(update) = output.get_windowing_orders() else {
            panic!("windowing orders should be accessible");
        };
        assert_eq!(
            update.0,
            [
                0, 0, // updateType: UPDATETYPE_ORDERS
                0, 0, // pad2OctetsA
                1, 0, // numberOrders
                0, 0, // pad2OctetsB
                0x2e, 11, 0, // controlFlags, orderSize
                0, 0, 0, 0x21, // fieldsPresent: WINDOW | DELETED
                7, 0, 0, 0, // WindowId
            ]
        );
    }

    #[test]
    fn active_stage_output_exposes_monitor_layout() {
        let output = ActiveStageOutput(ironrdp::session::ActiveStageOutput::MonitorLayout(vec![Monitor {
            left: -800,
            top: 0,
            right: -1,
            bottom: 599,
            flags: MonitorFlags::PRIMARY,
        }]));

        assert!(matches!(output.get_enum_type(), ActiveStageOutputType::MonitorLayout));

        let Ok(mut monitors) = output.get_monitor_layout() else {
            panic!("monitor layout should be accessible");
        };
        let monitor = monitors.next().expect("the monitor layout should contain one monitor");
        assert_eq!(monitor.get_left(), -800);
        assert_eq!(monitor.get_top(), 0);
        assert_eq!(monitor.get_right(), -1);
        assert_eq!(monitor.get_bottom(), 599);
        assert!(monitor.is_primary());
        assert!(monitors.next().is_none());
    }
}
