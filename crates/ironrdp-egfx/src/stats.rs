//! Per-codec counters of what the server draws through the graphics pipeline.
//!
//! [`GraphicsPipelineClient`](crate::client::GraphicsPipelineClient) counts the pictures
//! and pixels of every drawing command as it arrives, so a client can show which codecs the
//! server uses: H.264, RemoteFX Progressive, planar and the rest. The counters only ever grow
//! within a session. A client turns two snapshots into rates by subtracting them.
//!
//! The counters are plain integers owned by the client, which processes one message at a time,
//! so counting costs an addition per picture and needs no lock.

use core::time::Duration;

use ironrdp_pdu::geometry::ExclusiveRectangle;

use crate::pdu::Codec1Type;

/// Pictures and pixels counted for one kind of drawing command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CodecCount {
    /// Commands received.
    pub pictures: u64,
    /// Pixels the commands cover.
    ///
    /// For a `WireToSurface1` picture, the area of its destination rectangle. For progressive
    /// (`WireToSurface2`), the area of the tiles that decoded; a picture that fails to decode
    /// covers none. For `SolidFill`, the rectangles filled. For `SurfaceToSurface` and
    /// `CacheToSurface`, the area copied to every destination point. All of these are as the
    /// server asked, before clipping to the surface.
    pub pixels: u64,
    /// Nanoseconds spent handling the commands: decoding and compositing into the surface, as
    /// timed around the client's own work. For H.264 this includes the decoder, the YUV-to-RGB
    /// conversion and the composite. Time the handler spends in its callbacks is included too.
    pub nanos: u64,
}

impl CodecCount {
    pub(crate) fn add_nanos(&mut self, elapsed: Duration) {
        self.nanos = self
            .nanos
            .saturating_add(u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX));
    }

    fn add(&mut self, pixels: u64) {
        self.pictures = self.pictures.saturating_add(1);
        self.pixels = self.pixels.saturating_add(pixels);
    }
}

/// What the server has drawn since the session started, by codec.
///
/// Take a snapshot with [`GraphicsPipelineClient::codec_stats`](crate::client::GraphicsPipelineClient::codec_stats).
/// A picture counts when it arrives for a known surface with a valid destination rectangle,
/// whether or not it then decodes; [`GraphicsPipelineClient::dropped_updates`](crate::client::GraphicsPipelineClient::dropped_updates)
/// counts the failures. The counts are not reset by a protocol reset or a channel restart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CodecStats {
    /// Uncompressed bitmaps (`WireToSurface1` with `RDPGFX_CODECID_UNCOMPRESSED`).
    pub uncompressed: CodecCount,
    /// RemoteFX (`RDPGFX_CODECID_CAVIDEO`).
    pub remote_fx: CodecCount,
    /// ClearCodec.
    pub clear_codec: CodecCount,
    /// Planar (RDP 6.0 bitmap compression).
    pub planar: CodecCount,
    /// H.264 AVC420.
    pub avc420: CodecCount,
    /// Alpha.
    pub alpha: CodecCount,
    /// H.264 AVC444.
    pub avc444: CodecCount,
    /// H.264 AVC444v2.
    pub avc444v2: CodecCount,
    /// RemoteFX Progressive (`WireToSurface2`).
    pub progressive: CodecCount,
    /// `SolidFill` commands.
    pub solid_fill: CodecCount,
    /// `SurfaceToSurface` commands.
    pub surface_to_surface: CodecCount,
    /// `CacheToSurface` commands.
    pub cache_to_surface: CodecCount,
    /// The AVC capability sets were advertised, because an H.264 decoder started.
    ///
    /// False before the channel opens, and when the platform has no H.264 decoder or the client
    /// was configured without one. The server still has to pick an AVC set from those offered.
    pub h264_offered: bool,
    /// Nanoseconds of the AVC420 and AVC444 `nanos` spent converting decoded YUV to RGBA, a part
    /// of those figures rather than an addition to them.
    pub h264_convert_nanos: u64,
}

impl CodecStats {
    pub(crate) fn count_picture(&mut self, codec: Codec1Type, rect: &ExclusiveRectangle) {
        let pixels = rect_area(rect);
        match codec {
            Codec1Type::Uncompressed => self.uncompressed.add(pixels),
            Codec1Type::RemoteFx => self.remote_fx.add(pixels),
            Codec1Type::ClearCodec => self.clear_codec.add(pixels),
            Codec1Type::Planar => self.planar.add(pixels),
            Codec1Type::Avc420 => self.avc420.add(pixels),
            Codec1Type::Alpha => self.alpha.add(pixels),
            Codec1Type::Avc444 => self.avc444.add(pixels),
            Codec1Type::Avc444v2 => self.avc444v2.add(pixels),
        }
    }

    pub(crate) fn add_nanos(&mut self, codec: Codec1Type, elapsed: Duration) {
        match codec {
            Codec1Type::Uncompressed => self.uncompressed.add_nanos(elapsed),
            Codec1Type::RemoteFx => self.remote_fx.add_nanos(elapsed),
            Codec1Type::ClearCodec => self.clear_codec.add_nanos(elapsed),
            Codec1Type::Planar => self.planar.add_nanos(elapsed),
            Codec1Type::Avc420 => self.avc420.add_nanos(elapsed),
            Codec1Type::Alpha => self.alpha.add_nanos(elapsed),
            Codec1Type::Avc444 => self.avc444.add_nanos(elapsed),
            Codec1Type::Avc444v2 => self.avc444v2.add_nanos(elapsed),
        }
    }

    pub(crate) fn add_h264_convert(&mut self, elapsed: Duration) {
        self.h264_convert_nanos = self
            .h264_convert_nanos
            .saturating_add(u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX));
    }

    pub(crate) fn count_progressive_picture(&mut self) {
        self.progressive.add(0);
    }

    pub(crate) fn add_progressive_pixels(&mut self, pixels: u64) {
        self.progressive.pixels = self.progressive.pixels.saturating_add(pixels);
    }

    pub(crate) fn count_solid_fill(&mut self, rects: &[ExclusiveRectangle]) {
        let pixels = rects.iter().fold(0u64, |sum, rect| sum.saturating_add(rect_area(rect)));
        self.solid_fill.add(pixels);
    }

    pub(crate) fn count_surface_to_surface(&mut self, source: &ExclusiveRectangle, destinations: usize) {
        self.surface_to_surface
            .add(copies_area(rect_area(source), destinations));
    }

    pub(crate) fn count_cache_to_surface(&mut self, tile_pixels: u64, destinations: usize) {
        self.cache_to_surface.add(copies_area(tile_pixels, destinations));
    }
}

/// Area of a rectangle with exclusive `right` and `bottom`; zero when the sides are reversed.
pub(crate) fn rect_area(rect: &ExclusiveRectangle) -> u64 {
    u64::from(rect.right.saturating_sub(rect.left)) * u64::from(rect.bottom.saturating_sub(rect.top))
}

fn copies_area(pixels: u64, copies: usize) -> u64 {
    pixels.saturating_mul(u64::try_from(copies).unwrap_or(u64::MAX))
}
