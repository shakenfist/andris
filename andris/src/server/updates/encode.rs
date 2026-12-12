//! Encoding one rectangle of the shadow as a `DRAW_COPY`.
//!
//! Each `DRAW_COPY` draws on surface [`SURFACE_ID`]: the rectangle as the
//! box, no clip, `OP_PUT`, no mask, and one image exactly the rectangle's
//! size, all of which is the source area. The image is, in order of
//! preference:
//!
//! 1. JPEG, when the client may take it ([`EncodeOptions::jpeg`]), the
//!    rectangle's content [`compresses_poorly`], it is
//!    [`big_enough_for_jpeg`], and the JPEG comes to at most
//!    [`JPEG_MAX_PERCENT`] of what lossless would send;
//! 2. LZ4, when the client may take LZ4 and the result is smaller than
//!    the raw pixels;
//! 3. an uncompressed top-down 32-bit `BITMAP`.
//!
//! # Where the decision is made
//!
//! Which content a rectangle holds is judged one [`TILE`] at a time, by
//! [`parts`], and a rectangle is cut so that no draw mixes the two
//! kinds. A draw is the unit andris sends, not the unit the guest drew
//! with: one damage rectangle can cover a video and the caption beside
//! it, and a caption inside the video's JPEG stays blurred for as long
//! as the video plays, since the lossless repair of a tile is
//! postponed by every fresh damage to it. Text is kept out of the JPEG
//! instead of being mended after it.
//!
//! The tile is also the granularity the thresholds below were measured
//! at, so [`JPEG_MIN_LZ4_PERCENT`] means what the corpus measured when
//! it is asked of a tile. The size thresholds are a different question
//! -- whether a rectangle is worth a JPEG at all -- and so are asked of
//! the draw rather than of the tile, after the tiles have been merged;
//! and of the damage rectangle before them, because a rectangle too
//! small for a JPEG cannot be cut into a part that is big enough for
//! one.
//!
//! The classifier's thresholds were chosen from measurements of real
//! screens; each constant says what they showed. JPEG is never sent with
//! alpha. Each [`Encoding`] says whether it is lossy, and only JPEG is:
//! [`LossyTiles`] tracks where the client holds JPEG's approximation, so
//! that it can be sent again losslessly once it stops changing. Image ids
//! count from 1, and no image asks to be cached.
//!
//! [`LossyTiles`]: super::LossyTiles

use anyhow::{Context, Result};
use shakenfist_spice_compression::{Bgrx, encode_spice_jpeg, encode_spice_lz4};
use shakenfist_spice_protocol::ImageType;
use shakenfist_spice_protocol::constants::{bitmap_flags, bitmap_fmt, ropd};
use shakenfist_spice_protocol::messages::{
    BinaryData, BitmapHeader, BitmapPalette, BitmapPayload, Clip, DrawBase, DrawCopyBuilder,
    ImageDescriptor, ImagePayload, Rect, SpiceImage,
};

use super::Draw;
use super::shadow::Shadow;
use crate::platform::{Rectangle, Region, TILE};

/// The surface every update draws on: the primary surface.
pub const SURFACE_ID: u32 = 0;

/// The smallest rectangle, in pixels, that may be sent as JPEG: one
/// whole [`TILE`].
///
/// Measured with `andris/tests/jpeg_corpus.rs` on a corpus of real
/// screens, photographic content gains plenty at one tile: the JPEG at
/// quality 85 of a 64 x 64 photo tile is under a tenth of its LZ4.
/// Rectangles are tile-merged, so anything smaller is a tile clipped by
/// the surface's edge, and stays lossless.
pub const JPEG_MIN_AREA: u64 = TILE as u64 * TILE as u64;

/// The shortest side of a rectangle that may be sent as JPEG: one 4:2:0
/// MCU. A thinner strip is mostly padding.
pub const JPEG_MIN_SIDE: u32 = 16;

/// A rectangle is tried as JPEG only if its LZ4 encoding is more than
/// this percentage of its raw bytes: LZ4 saves less than half.
///
/// This is the classifier's signal. In the corpus every 64 x 64 tile of
/// text, whether a terminal, a document or a real desktop, came out
/// under 30%, and almost all under 20%; photographs came out at 40% to
/// 100%, with 1% of their tiles under 50%. Smooth gradients came out at
/// 10% to 40%, overlapping the text, so no threshold separates them, and
/// they stay lossless, where LZ4 already takes them to a fifth or less.
/// 50% keeps the widest margin from text, where a JPEG would smear
/// glyphs, for the cost of that 1% of photo tiles going as LZ4. The size
/// test that follows cannot stand in for this one: JPEG was the smaller
/// for 43% of the real desktop's tiles, and for a whole terminal.
pub const JPEG_MIN_LZ4_PERCENT: u64 = 50;

/// A JPEG is sent only if it is at most this percentage of what lossless
/// would send.
///
/// An area sent as JPEG is sent again losslessly once still, so a JPEG
/// that saves little costs more than it gains. In the corpus the JPEG of
/// a photograph came to 3% to 9% of its LZ4, by rectangle size, and
/// this limit turned none away; it bounds the waste on content the
/// classifier misjudges.
pub const JPEG_MAX_PERCENT: u64 = 50;

/// The most draws one rectangle is cut into so that none of them holds
/// both kinds of content.
///
/// The shape this is for is a photograph with changed content around
/// it, and that costs five: the merge turns the ring around a central
/// block into a band above, a strip either side and a band below, which
/// with the photograph itself is five rectangles. Eight leaves room for
/// a caption inside the ring as well, while a rectangle whose tiles
/// alternate still collapses to one lossless draw rather than paying a
/// message each. The budget is small on purpose: every draw waits on
/// the ack window, which counts messages rather than bytes, so the cut
/// spends messages to save bytes and must not spend many.
///
/// It is a budget per rectangle, not per frame: a frame carries up to
/// `MAX_RECTS_PER_FRAME` rectangles, each of which may split into
/// pieces, so the worst case is this many times that, against an ack
/// window of 20. The pacing is checked at frame start, so the cost of
/// such a frame lands as delay before the next one rather than as a
/// failure, and a frame of 32 rectangles each mixing both kinds of
/// content is not a shape a desktop produces -- but a per-frame budget
/// is the tightening to make if one ever does.
const MAX_PIECE_DRAWS: usize = 8;

/// A JPEG quality, 1 to 100: `--jpeg-quality` when it is not 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JpegQuality(u8);

impl JpegQuality {
    /// `--jpeg-quality`'s default, and spice-server's.
    pub const DEFAULT: Self = Self(85);

    /// The quality `quality`, or `None` unless it is 1 to 100.
    pub const fn new(quality: u8) -> Option<Self> {
        if matches!(quality, 1..=100) {
            Some(Self(quality))
        } else {
            None
        }
    }

    /// The quality, 1 to 100.
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// What the client may be sent, as far as encoding goes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodeOptions {
    /// Whether images may be LZ4.
    pub lz4: bool,
    /// The quality to encode a photographic rectangle as JPEG at, or
    /// `None` if images must be lossless.
    pub jpeg: Option<JpegQuality>,
}

impl EncodeOptions {
    /// These options with JPEG ruled out: for a lossless refresh.
    pub fn lossless(self) -> Self {
        Self { jpeg: None, ..self }
    }
}

/// How one draw's image is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    /// LZ4-compressed BGRX.
    Lz4,
    /// An uncompressed top-down 32-bit `BITMAP`.
    Bitmap,
    /// A baseline JPEG, with no alpha.
    Jpeg,
}

impl Encoding {
    /// Whether the client's pixels may differ from the shadow's once the
    /// image is drawn: only for JPEG.
    pub fn is_lossy(self) -> bool {
        match self {
            Self::Lz4 | Self::Bitmap => false,
            Self::Jpeg => true,
        }
    }

    /// The SPICE image type this encoding is sent as.
    pub(super) fn image_type(self) -> ImageType {
        match self {
            Self::Lz4 => ImageType::Lz4,
            Self::Bitmap => ImageType::Pixmap,
            Self::Jpeg => ImageType::Jpeg,
        }
    }
}

/// `rect` in pieces of whole rows, top first, each at most `max_bytes`
/// raw, or one row a piece if a row is larger. When a piece may be at
/// least [`TILE`] rows, its height is a whole number of tiles, so that a
/// tile-aligned rectangle splits into tile-aligned pieces and no tile is
/// sent half in one piece and half in another.
pub(super) fn split(rect: Rectangle, max_bytes: usize) -> impl Iterator<Item = Rectangle> {
    let row_bytes = (rect.width as usize * 4).max(1);
    let mut rows = u32::try_from(max_bytes / row_bytes)
        .unwrap_or(u32::MAX)
        .max(1);
    if rows >= TILE {
        rows -= rows % TILE;
    }
    (0..rect.height.div_ceil(rows)).map(move |index| {
        // index * rows < height, so neither overflows.
        let top = index * rows;
        Rectangle::new(
            rect.x,
            rect.y + top,
            rect.width,
            rows.min(rect.height - top),
        )
    })
}

/// A rectangle in SPICE's wire form.
pub(super) fn wire_rect(rect: Rectangle) -> Result<Rect> {
    let as_i32 = |v: u64| i32::try_from(v).context("a coordinate does not fit in an i32");
    Ok(Rect {
        top: as_i32(u64::from(rect.y))?,
        left: as_i32(u64::from(rect.x))?,
        bottom: as_i32(rect.bottom())?,
        right: as_i32(rect.right())?,
    })
}

/// Whether a `width` x `height` image whose LZ4 encoding is `lz4_len`
/// bytes looks photographic enough to try as JPEG: large enough, and
/// LZ4 leaves more than [`JPEG_MIN_LZ4_PERCENT`] of its raw bytes.
///
/// Both halves at once, as the corpus measurements in
/// `andris/tests/jpeg_corpus.rs` ask them of a whole rectangle. Where
/// the encoder cuts a rectangle up it asks them separately instead:
/// [`compresses_poorly`] of each tile, and [`big_enough_for_jpeg`] of
/// the draw its tiles merge into. This is what judges a rectangle whose
/// tiles were not judged, which is [`parts`]'s fallback for a rectangle
/// holding part of a tile.
pub fn looks_photographic(width: u32, height: u32, lz4_len: usize) -> bool {
    big_enough_for_jpeg(width, height) && compresses_poorly(width, height, lz4_len)
}

/// Whether a `width` x `height` image's content looks photographic: LZ4
/// leaves more than [`JPEG_MIN_LZ4_PERCENT`] of its raw bytes.
///
/// This is the classifier's signal, and it is asked of one [`TILE`],
/// which is what [`JPEG_MIN_LZ4_PERCENT`] was measured on.
pub(super) fn compresses_poorly(width: u32, height: u32, lz4_len: usize) -> bool {
    let raw_len = u64::from(width) * u64::from(height) * 4;
    (lz4_len as u64).saturating_mul(100) > raw_len * JPEG_MIN_LZ4_PERCENT
}

/// Whether a `width` x `height` rectangle is worth a JPEG at all:
/// [`JPEG_MIN_AREA`] in area and [`JPEG_MIN_SIDE`] on its shortest
/// side.
///
/// Asked of a draw rather than of a tile. A tile the surface's edge
/// clipped is under the area, but it is not sent on its own: it merges
/// with the tiles beside it, and what that merge comes to is what this
/// judges.
pub(super) fn big_enough_for_jpeg(width: u32, height: u32) -> bool {
    width.min(height) >= JPEG_MIN_SIDE && u64::from(width) * u64::from(height) >= JPEG_MIN_AREA
}

/// One draw of a rectangle that was cut up: the pixels it covers, and
/// whether JPEG may be tried for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Part {
    /// The pixels this draw covers.
    pub rect: Rectangle,
    /// Whether these pixels earned a JPEG: [`compresses_poorly`] of
    /// each of their tiles, and [`big_enough_for_jpeg`] of the draw
    /// those tiles merged into.
    pub photographic: bool,
}

/// How `rect` of `shadow` is cut up so that no draw holds both
/// photographic and non-photographic tiles.
///
/// Every tile `rect` covers is judged on its own pixels with
/// [`compresses_poorly`]. Tiles that agree are merged back into
/// rectangles by [`Region::rectangles`], which is the same merge the
/// update pipeline uses for changed tiles, asked for an exact answer so
/// that no part reaches over a tile of the other kind. A part is
/// offered as JPEG only if the merge leaves it [`big_enough_for_jpeg`].
///
/// A cut is only ever made to keep a JPEG off tiles that should not
/// carry one, so a cut that leaves no JPEG behind is not made: the
/// draws it costs would buy nothing. Five cases come back as the whole
/// rectangle, one draw:
///
/// 1. the rectangle is not [`big_enough_for_jpeg`], which is answered
///    before any tile is judged, since a part of a rectangle is no
///    larger than the rectangle on either side or in area;
/// 2. every tile photographic;
/// 3. no tile photographic;
/// 4. a mixture the merge leaves no [`big_enough_for_jpeg`] part of;
/// 5. a mixture whose parts would take more than [`MAX_PIECE_DRAWS`]
///    draws.
///
/// The last is the guard on the cost of this: a message is paced by the
/// ack window and the client pays per message, so a rectangle whose two
/// kinds of content are interleaved tile by tile is sent as one
/// lossless draw rather than as a dozen.
///
/// That draw is lossless rather than judged by [`looks_photographic`]
/// of the whole rectangle, which is what the one-draw fallback for a
/// rectangle holding part of a tile gets, and the difference is what
/// the two know. Nothing is known of a rectangle whose tiles were never
/// judged, so it gets the question the thresholds were measured asking.
/// A rectangle over the budget has been judged, and is known to hold
/// tiles a JPEG should not cover: half of such a rectangle can be text
/// and still leave the whole of it over the classifier's threshold, so
/// judging it whole would send that text as JPEG, which is what the cut
/// exists to stop. The guard spends bytes, which are bounded, rather
/// than the property.
pub(super) fn parts(shadow: &Shadow, rect: Rectangle, options: EncodeOptions) -> Result<Vec<Part>> {
    let whole = |photographic| Ok(vec![Part { rect, photographic }]);
    // The size question is the draw's, and every draw a cut of this
    // rectangle could make is at most this rectangle, so a rectangle no
    // JPEG could be sent for is one lossless draw and no tile of it is
    // classified at all.
    if options.jpeg.is_none() || !big_enough_for_jpeg(rect.width, rect.height) {
        return whole(false);
    }
    // The shadow's tile grid, which [`Region::tile_rect`] answers from
    // the region's size alone: the tiles an empty region holds, none,
    // play no part in it.
    let grid = Region::empty(shadow.size);
    let mut photographic = Region::empty(shadow.size);
    let mut rest = Region::empty(shadow.size);
    for (col, row) in rect.tiles() {
        let Some(part) = rect.tile_part(col, row) else {
            continue;
        };
        // Only a rectangle made of whole tiles is cut up: the merge
        // below works in tiles, so a rectangle that holds part of one
        // would come back covering pixels outside itself. `split` cuts
        // whole tile rows unless one row of the rectangle is already
        // over `MAX_DRAW_BYTES`, which a desktop wide enough makes
        // possible, so this is a fallback rather than an assertion.
        if part != grid.tile_rect(col, row) {
            let lz4 = encode_spice_lz4(&shadow.image(rect)?);
            return whole(looks_photographic(rect.width, rect.height, lz4.len()));
        }
        let lz4 = encode_spice_lz4(&shadow.image(part)?);
        if compresses_poorly(part.width, part.height, lz4.len()) {
            photographic.insert_tile(col, row);
        } else {
            rest.insert_tile(col, row);
        }
    }
    if photographic.is_empty() {
        return whole(false);
    }
    if rest.is_empty() {
        // The whole rectangle is this draw, and it passed the size
        // question above.
        return whole(true);
    }
    let exact = usize::MAX;
    let mut parts: Vec<Part> = photographic
        .rectangles(exact)
        .into_iter()
        .map(|rect| Part {
            rect,
            photographic: big_enough_for_jpeg(rect.width, rect.height),
        })
        .chain(rest.rectangles(exact).into_iter().map(|rect| Part {
            rect,
            photographic: false,
        }))
        .collect();
    // A cut whose photographic parts the merge left too small for a
    // JPEG, and one over the budget, both cost draws for nothing.
    if !parts.iter().any(|part| part.photographic) || parts.len() > MAX_PIECE_DRAWS {
        return whole(false);
    }
    parts.sort_by_key(|part| (part.rect.y, part.rect.x));
    Ok(parts)
}

/// Choose how to encode `image`, and encode it.
///
/// - JPEG if `options` allow it, [`Part::photographic`] says its tiles
///   earned it, and the JPEG is at most [`JPEG_MAX_PERCENT`] of
///   what lossless would send. The LZ4 that comparison needs is made
///   whether or not LZ4 may be sent.
/// - Otherwise LZ4 if `options` allow it and it comes out smaller than
///   the raw pixels.
/// - Otherwise a top-down 32-bit `BITMAP` with no row padding.
fn choose_encoding(
    image: &Bgrx<'_>,
    options: EncodeOptions,
    photographic: bool,
) -> Result<(Encoding, ImagePayload)> {
    let row_bytes = image.width() as usize * 4;
    let raw_len = row_bytes * image.height() as usize;
    let needs_lz4 = options.lz4 || (photographic && options.jpeg.is_some());
    let lz4 = needs_lz4.then(|| encode_spice_lz4(image));
    if let (Some(quality), Some(lz4)) = (options.jpeg, &lz4)
        && photographic
    {
        let lossless_len = if options.lz4 {
            lz4.len().min(raw_len)
        } else {
            raw_len
        };
        let data = encode_spice_jpeg(image, quality.get())
            .with_context(|| format!("encoding a {}x{} JPEG", image.width(), image.height()))?;
        if data.len() as u64 * 100 <= lossless_len as u64 * JPEG_MAX_PERCENT {
            return Ok((Encoding::Jpeg, ImagePayload::Jpeg(BinaryData { data })));
        }
    }
    if options.lz4
        && let Some(data) = lz4
        && data.len() < raw_len
    {
        return Ok((Encoding::Lz4, ImagePayload::Lz4(BinaryData { data })));
    }
    let mut data = Vec::with_capacity(raw_len);
    for row in image
        .data()
        .chunks(image.stride())
        .take(image.height() as usize)
    {
        data.extend_from_slice(row.get(..row_bytes).context("an image row is short")?);
    }
    let header = BitmapHeader {
        format: bitmap_fmt::BIT32,
        flags: bitmap_flags::TOP_DOWN,
        x: image.width(),
        y: image.height(),
        stride: u32::try_from(row_bytes).context("an image row is too wide")?,
        palette: BitmapPalette::None,
    };
    Ok((
        Encoding::Bitmap,
        ImagePayload::Bitmap(BitmapPayload { header, data }),
    ))
}

/// The `DRAW_COPY` that puts `part` of `shadow` on the surface, its
/// image carrying id `image_id`.
pub(super) fn encode_draw(
    shadow: &Shadow,
    part: Part,
    image_id: u64,
    options: EncodeOptions,
) -> Result<Draw> {
    let Part { rect, photographic } = part;
    let image = shadow.image(rect)?;
    let (encoding, payload) = choose_encoding(&image, options, photographic)?;
    let image = SpiceImage {
        descriptor: ImageDescriptor {
            image_id,
            image_type: encoding.image_type() as u8,
            flags: 0,
            width: rect.width,
            height: rect.height,
        },
        payload,
    };
    let base = DrawBase {
        surface_id: SURFACE_ID,
        bbox: wire_rect(rect)?,
        clip: Clip::none(),
    };
    let src_area = wire_rect(Rectangle::new(0, 0, rect.width, rect.height))?;
    let body = DrawCopyBuilder::new(&base, &image, src_area)
        .rop_descriptor(ropd::OP_PUT)
        .build();
    Ok(Draw {
        rect,
        encoding,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::Size;
    use crate::server::updates::UpdateEncoder;
    use crate::server::updates::test_support::*;

    /// The part `rect` with `photographic`, for comparing with
    /// [`parts`]'s answer.
    fn part(rect: Rectangle, photographic: bool) -> Part {
        Part { rect, photographic }
    }

    #[test]
    fn split_cuts_whole_rows_within_the_limit() {
        let r = rect(3, 5, 10, 25);
        // 40 bytes a row: 10 rows a piece.
        assert_eq!(
            split(r, 400).collect::<Vec<_>>(),
            vec![rect(3, 5, 10, 10), rect(3, 15, 10, 10), rect(3, 25, 10, 5)]
        );
        assert_eq!(split(r, 1000).collect::<Vec<_>>(), vec![r], "exactly fits");
        assert_eq!(split(r, 999).count(), 2, "one byte over");
        assert_eq!(split(r, 10).count(), 25, "a row each when a row is over");
        assert_eq!(split(rect(0, 0, 10, 0), 400).count(), 0);
        // 100 rows fit, but pieces are whole tiles.
        assert_eq!(
            split(rect(0, 64, 1, 200), 400).collect::<Vec<_>>(),
            vec![
                rect(0, 64, 1, 64),
                rect(0, 128, 1, 64),
                rect(0, 192, 1, 64),
                rect(0, 256, 1, 8)
            ]
        );
    }

    #[test]
    fn lz4_only_when_allowed_and_smaller() {
        let desktop = Desktop::pattern(SIZE);
        let mut client = Client::new(SIZE);
        let update = UpdateEncoder::new()
            .update(&desktop.capture_all(), LZ4)
            .unwrap();
        assert_eq!(update.draws[0].encoding, Encoding::Lz4);
        assert!(update.encoded_bytes() < update.raw_bytes());
        client.apply_all(&update);
        client.assert_shows(&desktop);

        let update = UpdateEncoder::new()
            .update(&desktop.capture_all(), RAW)
            .unwrap();
        assert_eq!(update.draws[0].encoding, Encoding::Bitmap);
        client.apply_all(&update);
        client.assert_shows(&desktop);

        let noise = Desktop::noise(SIZE);
        let update = UpdateEncoder::new()
            .update(&noise.capture_all(), LZ4)
            .unwrap();
        assert_eq!(update.draws[0].encoding, Encoding::Bitmap);
        client.apply_all(&update);
        client.assert_shows(&noise);

        assert!(!Encoding::Lz4.is_lossy());
        assert!(!Encoding::Bitmap.is_lossy());
        assert!(Encoding::Jpeg.is_lossy());
    }

    /// The encodings of the draws of `desktop`'s first, complete update,
    /// encoded under `options`.
    fn first_encodings(desktop: &Desktop, options: EncodeOptions) -> Vec<Encoding> {
        UpdateEncoder::new()
            .update(&desktop.capture_all(), options)
            .unwrap()
            .draws
            .iter()
            .map(|draw| draw.encoding)
            .collect()
    }

    #[test]
    fn jpeg_quality_is_one_to_one_hundred() {
        assert_eq!(JpegQuality::new(0), None);
        assert_eq!(JpegQuality::new(1).map(JpegQuality::get), Some(1));
        assert_eq!(JpegQuality::new(100).map(JpegQuality::get), Some(100));
        assert_eq!(JpegQuality::new(101), None);
        assert_eq!(JpegQuality::DEFAULT.get(), 85);
        assert_eq!(AUTO.lossless(), LZ4);
    }

    #[test]
    fn a_photographic_rectangle_is_jpeg_when_allowed() {
        let desktop = Desktop::photo(size(160, 128));
        for options in [AUTO, JPEG_ONLY] {
            let update = UpdateEncoder::new()
                .update(&desktop.capture_all(), options)
                .unwrap();
            assert_eq!(rects(&update), vec![Rectangle::full(desktop.size)]);
            let draw = &update.draws[0];
            assert_eq!(draw.encoding, Encoding::Jpeg, "{options:?}");
            assert!(draw.is_lossy());
            // Far smaller than lossless would have been.
            assert!(draw.encoded_bytes() * 4 < draw.raw_bytes());

            // It decodes to the rectangle's size, and close to the desktop.
            let mut client = Client::new(desktop.size);
            client.apply_all(&update);
            let worst = client.worst_difference(&desktop);
            assert!(worst > 0, "a JPEG of this is not exact");
            assert!(worst < 64, "the JPEG is off by {worst}");
        }
    }

    #[test]
    fn a_photographic_rectangle_is_lossless_unless_allowed() {
        let desktop = Desktop::photo(size(160, 128));
        // lz4 is an explicit choice, OFF is RAW, and --jpeg-quality 0 is
        // LZ4 with no JPEG: none of them is ever JPEG.
        for options in [LZ4, RAW] {
            let update = UpdateEncoder::new()
                .update(&desktop.capture_all(), options)
                .unwrap();
            assert!(update.draws.iter().all(|draw| !draw.is_lossy()));
            let mut client = Client::new(desktop.size);
            client.apply_all(&update);
            client.assert_shows(&desktop);
        }
    }

    #[test]
    fn text_is_never_jpeg() {
        let desktop = Desktop::text(size(512, 384));
        for options in [AUTO, JPEG_ONLY] {
            let encodings = first_encodings(&desktop, options);
            assert!(
                !encodings.contains(&Encoding::Jpeg),
                "{options:?}: {encodings:?}"
            );
        }
        // Tile by tile too, as a frame of small changes would send it.
        let (mut encoder, mut client) = started(&desktop);
        let mut changed = desktop.clone();
        for row in 0..6 {
            for col in 0..8 {
                changed.flip(col * TILE + 9, row * TILE + 9);
            }
        }
        let update = encoder.update(&changed.capture_all(), AUTO).unwrap();
        assert!(update.draws.iter().all(|draw| !draw.is_lossy()));
        client.apply_all(&update);
        client.assert_shows(&changed);
    }

    #[test]
    fn small_rectangles_are_never_jpeg() {
        // Under a tile's area, or too thin, however photographic.
        for small in [size(63, 64), size(64, 63), size(400, 10), size(10, 400)] {
            let desktop = Desktop::photo(small);
            assert_eq!(
                first_encodings(&desktop, AUTO),
                vec![Encoding::Lz4],
                "{small}"
            );
        }
        // A tile clipped by the surface's edge: SIZE's last column is 36
        // pixels wide.
        let mut desktop = Desktop::photo(SIZE);
        let mut encoder = UpdateEncoder::new();
        encoder.update(&desktop.capture_all(), LZ4).unwrap();
        desktop.flip(SIZE.width - 1, 0);
        let update = encoder.update(&desktop.capture_all(), AUTO).unwrap();
        assert_eq!(rects(&update), vec![rect(192, 0, 36, 64)]);
        assert!(!update.draws[0].is_lossy());
        assert!(!looks_photographic(TILE - 1, TILE, usize::MAX));
        assert!(!looks_photographic(4096, JPEG_MIN_SIDE - 1, usize::MAX));
        assert!(looks_photographic(TILE, TILE, usize::MAX));
    }

    #[test]
    fn the_classifier_needs_lz4_to_save_less_than_half() {
        let raw = (TILE * TILE * 4) as usize;
        assert!(!looks_photographic(TILE, TILE, raw / 2));
        assert!(looks_photographic(TILE, TILE, raw / 2 + 1));
    }

    #[test]
    fn the_content_question_is_the_tiles_and_the_size_question_the_draws() {
        let raw = (TILE * TILE * 4) as usize;
        assert!(!compresses_poorly(TILE, TILE, raw / 2));
        assert!(compresses_poorly(TILE, TILE, raw / 2 + 1));
        // A tile the surface's edge clipped cannot earn a JPEG of its
        // own, whatever it holds, and a thin strip is mostly padding.
        assert!(!big_enough_for_jpeg(TILE - 1, TILE));
        assert!(!big_enough_for_jpeg(4096, JPEG_MIN_SIDE - 1));
        assert!(big_enough_for_jpeg(TILE, TILE));
        // The corpus asks both at once, of a rectangle.
        assert!(looks_photographic(TILE, TILE, usize::MAX));
        assert!(!looks_photographic(TILE - 1, TILE, usize::MAX));
    }

    /// A photograph with text beside it, inside one damage rectangle.
    /// Do not send the text as part of the photograph's JPEG: fresh
    /// damage to the photograph postpones the lossless repair of every
    /// tile of the draw, so text sent as part of a changing photograph
    /// stays blurred for as long as it keeps changing rather than for
    /// `LossyTiles`'s delay.
    #[test]
    fn a_rectangle_holding_a_photo_and_text_keeps_the_text_exact() {
        let size = size(TILE * 4, TILE * 2);
        let photo = rect(0, 0, TILE * 2, TILE * 2);
        let text = rect(TILE * 2, 0, TILE * 2, TILE * 2);
        let mut desktop = Desktop::photo(size);
        desktop.paste(text, &Desktop::text(size));

        let update = UpdateEncoder::new()
            .update(&desktop.capture_all(), AUTO)
            .unwrap();

        // The merge made one rectangle of the whole desktop; its
        // content cut it in two.
        assert_eq!(rects(&update), vec![photo, text]);
        assert_eq!(update.draws[0].encoding, Encoding::Jpeg, "the photograph");
        assert!(!update.draws[1].is_lossy(), "the text");

        let mut client = Client::new(size);
        client.apply_all(&update);
        assert_eq!(
            client.worst_difference_in(&desktop, text),
            0,
            "the text is not exact"
        );
        assert!(
            client.worst_difference_in(&desktop, photo) > 0,
            "the photograph was not sent as a JPEG of it"
        );
    }

    #[test]
    fn a_photograph_with_changed_content_around_it_is_still_one_jpeg() {
        // The shape [`MAX_PIECE_DRAWS`] is sized for: the merge turns
        // the ring of text around the photograph into four rectangles,
        // which with the photograph is five draws, and only the
        // photograph's is lossy.
        let size = size(TILE * 5, TILE * 5);
        let middle = rect(TILE, TILE, TILE * 3, TILE * 3);
        let mut desktop = Desktop::text(size);
        desktop.paste(middle, &Desktop::photo(size));
        let update = UpdateEncoder::new()
            .update(&desktop.capture_all(), AUTO)
            .unwrap();
        assert_eq!(rects(&update).len(), 5, "{:?}", rects(&update));
        let lossy: Vec<_> = update
            .draws
            .iter()
            .filter(|draw| draw.is_lossy())
            .map(|draw| draw.rect)
            .collect();
        assert_eq!(lossy, vec![middle]);
        let mut client = Client::new(size);
        client.apply_all(&update);
        for band in [
            rect(0, 0, size.width, TILE),
            rect(0, TILE, TILE, TILE * 3),
            rect(TILE * 4, TILE, TILE, TILE * 3),
            rect(0, TILE * 4, size.width, TILE),
        ] {
            assert_eq!(
                client.worst_difference_in(&desktop, band),
                0,
                "the text in {band} is not exact"
            );
        }
        assert!(
            client.worst_difference_in(&desktop, middle) > 0,
            "the photograph was not sent as a JPEG of it"
        );
    }

    /// A desktop of `columns` tile columns, `TILE * 2` tall, whose odd
    /// columns hold `other` and whose even ones hold a photograph: one
    /// part per column, so the cut costs as many draws as there are
    /// columns.
    fn alternating(columns: u32, other: fn(Size) -> Desktop) -> Desktop {
        let size = size(TILE * columns, TILE * 2);
        let mut desktop = Desktop::photo(size);
        let other = other(size);
        for col in (1..columns).step_by(2) {
            desktop.paste(rect(col * TILE, 0, TILE, TILE * 2), &other);
        }
        desktop
    }

    #[test]
    fn tiles_that_alternate_go_lossless_rather_than_as_many_draws() {
        let desktop = alternating(10, Desktop::text);
        let size = desktop.size;
        let full = Rectangle::full(size);
        // Half of this desktop is text, and the whole of it is still
        // over the classifier's threshold: judging it whole, as the
        // other one-draw fallback does, would send that text inside a
        // JPEG. So the lossless draw below is the guard's choice and
        // not an accident of the content.
        let shadow = Shadow::from_capture(&desktop.capture_all()).unwrap();
        let lz4 = encode_spice_lz4(&shadow.image(full).unwrap());
        assert!(
            looks_photographic(size.width, size.height, lz4.len()),
            "the whole desktop is under the threshold, so this test proves nothing"
        );

        let update = UpdateEncoder::new()
            .update(&desktop.capture_all(), AUTO)
            .unwrap();
        // Ten draws would be the exact cut; one lossless draw is the
        // trade, and nothing is approximate.
        assert_eq!(rects(&update), vec![full]);
        assert!(!update.draws[0].is_lossy());
        let mut client = Client::new(size);
        client.apply_all(&update);
        client.assert_shows(&desktop);
    }

    #[test]
    fn the_cut_is_taken_up_to_the_budget_and_not_past_it() {
        // One part per tile column, so the column count is the cut's
        // cost: MAX_PIECE_DRAWS columns are cut, one more is not. The
        // far side of the budget is what the alternating test above
        // covers; this pins the boundary itself.
        let columns = u32::try_from(MAX_PIECE_DRAWS).unwrap();
        for (columns, draws) in [(columns, MAX_PIECE_DRAWS), (columns + 1, 1)] {
            let desktop = alternating(columns, Desktop::text);
            let shadow = Shadow::from_capture(&desktop.capture_all()).unwrap();
            let cut = parts(&shadow, Rectangle::full(desktop.size), AUTO).unwrap();
            assert_eq!(cut.len(), draws, "{columns} columns: {cut:?}");
        }
    }

    #[test]
    fn a_photograph_the_budget_turns_away_costs_bytes_and_not_exactness() {
        // What the guard costs, since a photograph is not uniformly
        // hard to compress: a flat background or letterboxing gives it
        // tiles that are not photographic, and enough of them
        // scattered through it blow the budget. Two such tiles leave
        // the merge nine parts -- a band above each, the strips either
        // side of it, a band below, and the tiles themselves -- so this
        // photograph goes losslessly where one without them is a JPEG.
        // Exact pixels for more bytes is the trade; it is the right way
        // round, because the guard cannot tell a flat patch from a
        // caption, and only one of the two would be smeared.
        let size = size(TILE * 5, TILE * 5);
        let mut desktop = Desktop::photo(size);
        for (col, row) in [(1, 1), (3, 3)] {
            desktop.fill(rect(col * TILE, row * TILE, TILE, TILE), [0x80; 4]);
        }
        let update = UpdateEncoder::new()
            .update(&desktop.capture_all(), AUTO)
            .unwrap();
        assert_eq!(rects(&update), vec![Rectangle::full(size)]);
        assert!(!update.draws[0].is_lossy());
        let mut client = Client::new(size);
        client.apply_all(&update);
        client.assert_shows(&desktop);
    }

    #[test]
    fn a_photograph_the_surfaces_edge_clips_is_still_one_jpeg() {
        // SIZE's last column is 36 pixels wide and its last row 8 rows
        // tall. Those tiles are photographic and too small for a JPEG
        // of their own, and must not be cut out of the draw that
        // covers them.
        let desktop = Desktop::photo(SIZE);
        let update = UpdateEncoder::new()
            .update(&desktop.capture_all(), AUTO)
            .unwrap();
        assert_eq!(rects(&update), vec![Rectangle::full(SIZE)]);
        assert_eq!(update.draws[0].encoding, Encoding::Jpeg);
    }

    #[test]
    fn a_photographic_sliver_beside_text_stays_lossless() {
        // SIZE's last tile column is 36 pixels wide, so a photograph
        // there is cut out as a part too small to be worth a JPEG --
        // the size question being the draw's, asked after the merge.
        // With no JPEG left for the cut to protect, the cut is not
        // made: three lossless draws where one does the same work are
        // messages spent for nothing.
        let mut desktop = Desktop::text(SIZE);
        desktop.paste(
            rect(TILE * 3, 0, SIZE.width - TILE * 3, TILE),
            &Desktop::photo(SIZE),
        );
        let update = UpdateEncoder::new()
            .update(&desktop.capture_all(), AUTO)
            .unwrap();
        assert_eq!(rects(&update), vec![Rectangle::full(SIZE)]);
        assert!(
            update.draws.iter().all(|draw| !draw.is_lossy()),
            "{:?}",
            rects(&update)
        );
        let mut client = Client::new(SIZE);
        client.apply_all(&update);
        client.assert_shows(&desktop);
    }

    #[test]
    fn a_rectangle_that_cuts_a_tile_is_judged_whole() {
        let size = size(TILE * 2, TILE * 2);
        let mut desktop = Desktop::photo(size);
        desktop.paste(rect(0, 0, TILE, TILE * 2), &Desktop::text(size));
        let shadow = Shadow::from_capture(&desktop.capture_all()).unwrap();
        // Half a tile row: the pipeline does not ask this, and the
        // answer must still be one rectangle that reaches no further
        // than it was asked about, since the merge works in tiles.
        let half = rect(0, 0, TILE * 2, TILE / 2);
        let cut = parts(&shadow, half, AUTO).unwrap();
        assert_eq!(cut.len(), 1, "{cut:?}");
        for part in cut {
            assert!(
                half.contains(&part.rect),
                "{} reaches outside {half}",
                part.rect
            );
        }
        // And a rectangle of whole tiles is cut by its content.
        let whole = rect(0, 0, TILE * 2, TILE * 2);
        assert_eq!(
            parts(&shadow, whole, AUTO).unwrap(),
            vec![
                part(rect(0, 0, TILE, TILE * 2), false),
                part(rect(TILE, 0, TILE, TILE * 2), true)
            ]
        );
    }

    #[test]
    fn a_lossless_refresh_is_never_cut_up() {
        let size = size(TILE * 4, TILE * 2);
        let mut desktop = Desktop::photo(size);
        desktop.paste(rect(TILE * 2, 0, TILE * 2, TILE * 2), &Desktop::text(size));
        let mut encoder = UpdateEncoder::new();
        encoder.update(&desktop.capture_all(), AUTO).unwrap();
        let mut region = Region::empty(size);
        region.add(Rectangle::full(size));
        let update = encoder.refresh(&region, AUTO.lossless()).unwrap();
        assert_eq!(rects(&update), vec![Rectangle::full(size)]);
        assert!(!update.draws[0].is_lossy());
    }
}
