//! The qemu platform's copy of the guest's screen, and the pixel formats
//! qemu may describe it in.
//!
//! qemu pushes the screen as it changes, and andris pulls captures when
//! it is ready for them, so the platform keeps a [`Framebuffer`] of its
//! own: each update qemu sends is copied into it as it arrives, and
//! captures read from it. A capture therefore sees each update whole or
//! not at all. On the shared-memory path the rows are first copied out
//! of memory the guest may still be drawing into (by the `shm` module),
//! so a rectangle can hold a mix of two guest frames; the copy keeps that
//! to the moment it was taken, and the next update of the area replaces
//! it.
//!
//! qemu names formats with pixman's format codes. The framebuffer holds
//! BGRX, which is pixman's `x8r8g8b8` on a little-endian host and what
//! virtio-gpu and std-vga use in their 32-bit modes, so those copy
//! straight across. [`PixelFormat`] converts the other packed RGB
//! formats of 16, 24 and 32 bits a pixel, and refuses anything else.
//!
//! An update qemu sends may hold the pixels already on the screen: it
//! describes what the guest's device flushed, not what the guest drew
//! differently. So the copy compares each tile's converted bytes with
//! the ones they would overwrite, writes only the tiles that differ, and
//! reports those as [`PatchUpdate::changed`]. What must be captured
//! again is the whole rectangle either way.

use anyhow::{Context, Result, bail, ensure};

use crate::platform::{Capture, Frame, Patch, Rectangle, Size, TILE};

/// pixman's `PIXMAN_TYPE_ARGB`: channels packed from the least
/// significant bit as blue, green, red, then alpha.
const TYPE_ARGB: u32 = 2;
/// pixman's `PIXMAN_TYPE_ABGR`: red, green, blue, then alpha.
const TYPE_ABGR: u32 = 3;
/// pixman's `PIXMAN_TYPE_BGRA`: alpha, red, green, then blue.
const TYPE_BGRA: u32 = 8;
/// pixman's `PIXMAN_TYPE_RGBA`: alpha, blue, green, then red.
const TYPE_RGBA: u32 = 9;

/// pixman's `x8r8g8b8`: BGRX in memory on a little-endian host.
pub const X8R8G8B8: u32 = 0x2002_0888;
/// pixman's `a8r8g8b8`: BGRA in memory; andris ignores the alpha.
pub const A8R8G8B8: u32 = 0x2002_8888;

/// Where one channel sits in a pixel word, and how wide it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Channel {
    shift: u32,
    bits: u32,
}

impl Channel {
    /// This channel of `word`, scaled to 8 bits by repeating its top bits.
    fn of(self, word: u32) -> u8 {
        let value = (word >> self.shift) & ((1 << self.bits) - 1);
        // Channels are 1 to 8 bits wide (see PixelFormat::from_pixman), so
        // this fits a byte. Repeating the top bits maps all ones to 0xff.
        let mut scaled = value << (8 - self.bits);
        let mut filled = self.bits;
        while filled < 8 {
            scaled |= scaled >> filled;
            filled *= 2;
        }
        (scaled & 0xff) as u8
    }
}

/// A pixel format qemu described with a pixman format code, which andris
/// can convert to BGRX.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
    /// Bytes a pixel.
    bytes: usize,
    red: Channel,
    green: Channel,
    blue: Channel,
}

impl PixelFormat {
    /// The format pixman's `code` names. Fails, naming the code, for
    /// anything but packed RGB of 16, 24 or 32 bits a pixel with channels
    /// of 1 to 8 bits: indexed, greyscale and YUV formats among them.
    pub fn from_pixman(code: u32) -> Result<Self> {
        let bpp = code >> 24;
        let kind = (code >> 16) & 0xff;
        let (a, r, g, b) = (
            (code >> 12) & 0xf,
            (code >> 8) & 0xf,
            (code >> 4) & 0xf,
            code & 0xf,
        );
        let refused = || format!("qemu described the screen in pixman format {code:#010x}");
        ensure!(
            matches!(bpp, 16 | 24 | 32),
            "{}, of {bpp} bits a pixel; andris takes 16, 24 or 32",
            refused()
        );
        ensure!(
            [r, g, b].iter().all(|&bits| (1..=8).contains(&bits)) && a + r + g + b <= bpp,
            "{}, whose channels andris cannot read",
            refused()
        );
        let (red, green, blue) = match kind {
            TYPE_ARGB => (b + g, b, 0),
            TYPE_ABGR => (0, r, r + g),
            TYPE_BGRA => (bpp - b - g - r, bpp - b - g, bpp - b),
            TYPE_RGBA => (bpp - r, bpp - r - g, bpp - r - g - b),
            _ => bail!("{}, which is not packed RGB", refused()),
        };
        Ok(Self {
            bytes: bpp as usize / 8,
            red: Channel {
                shift: red,
                bits: r,
            },
            green: Channel {
                shift: green,
                bits: g,
            },
            blue: Channel {
                shift: blue,
                bits: b,
            },
        })
    }

    /// Bytes a pixel.
    pub fn bytes_per_pixel(&self) -> usize {
        self.bytes
    }

    /// Whether this is BGRX or BGRA in memory, which copies as it is.
    fn is_bgrx(&self) -> bool {
        self.bytes == 4
            && self.blue == (Channel { shift: 0, bits: 8 })
            && self.green == (Channel { shift: 8, bits: 8 })
            && self.red == (Channel { shift: 16, bits: 8 })
    }

    /// Convert one row of `src` pixels into BGRX in `dst`, which holds
    /// exactly as many pixels.
    fn convert_row(&self, src: &[u8], dst: &mut [u8]) {
        if self.is_bgrx() {
            dst.copy_from_slice(src);
            for pixel in dst.as_chunks_mut::<4>().0 {
                pixel[3] = 0;
            }
            return;
        }
        for (pixel, out) in src.chunks_exact(self.bytes).zip(dst.as_chunks_mut::<4>().0) {
            let word = pixel
                .iter()
                .rev()
                .fold(0u32, |word, &byte| (word << 8) | u32::from(byte));
            *out = [
                self.blue.of(word),
                self.green.of(word),
                self.red.of(word),
                0,
            ];
        }
    }
}

/// Pixels qemu sent, as it describes them: `stride` bytes from one row to
/// the next, in pixman format `format`.
#[derive(Debug, Clone, Copy)]
pub struct Source<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub format: u32,
}

/// What one update of the screen leaves for the platform to report.
///
/// The two sets mean different things and must not be swapped:
/// `damaged` decides what is captured and sent, and `changed` only how
/// busy the desktop is counted to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchUpdate {
    /// The part of the update's rectangle that lies on the screen, all
    /// of which must be captured again.
    pub damaged: Rectangle,
    /// The tiles within it whose pixels the update really changed, each
    /// named once, clipped to the screen.
    pub changed: Vec<Rectangle>,
}

/// The platform's copy of the guest's screen: BGRX, with no row padding.
#[derive(Debug, Clone)]
pub struct Framebuffer {
    size: Size,
    data: Vec<u8>,
    /// One converted row, so that the copy can hold a row's new pixels
    /// beside the ones they would overwrite without allocating per
    /// update. Grows to the widest row copied and is never read between
    /// copies.
    scratch: Vec<u8>,
}

impl Framebuffer {
    /// A black screen of `size`. Fails if andris refuses that size (see
    /// [`Size::check`]).
    pub fn new(size: Size) -> Result<Self> {
        size.check()?;
        Ok(Self {
            size,
            data: vec![0; size.width as usize * size.height as usize * 4],
            scratch: Vec::new(),
        })
    }

    /// The screen's size.
    pub fn size(&self) -> Size {
        self.size
    }

    /// Replace the whole screen with `source`, a `size` image. Fails,
    /// leaving the screen as it was, if andris refuses the size or the
    /// format, or `source` is too short for the image.
    pub fn replace(&mut self, size: Size, source: Source<'_>) -> Result<()> {
        *self = Framebuffer::from_source(size, source)?;
        Ok(())
    }

    /// A screen of `size` holding `source`, a `size` image. Fails if
    /// andris refuses the size or the format, or `source` is too short
    /// for the image.
    pub fn from_source(size: Size, source: Source<'_>) -> Result<Self> {
        let mut screen = Framebuffer::new(size)?;
        // What differs from the black screen this started as says
        // nothing about the guest, so the diff is taken and thrown away.
        // The caller resizes the hub for a fresh scanout instead, which
        // clears the queue, so none of this counts as change.
        screen.copy(Rectangle::full(size), source, (0, 0))?;
        Ok(screen)
    }

    /// Copy `rect` of the screen from `source`, an image whose pixel
    /// `origin` is `rect`'s top left: (0, 0) unless the image holds more
    /// than the rectangle, as when qemu's rectangle started off the top
    /// or left of the screen and was cut. Returns the part of `rect` that
    /// lies on the screen, with the tiles of it the copy changed, or
    /// `None` if no pixel of it is on the screen.
    pub fn update_from_patch(
        &mut self,
        rect: Rectangle,
        source: Source<'_>,
        origin: (u32, u32),
    ) -> Result<Option<PatchUpdate>> {
        let Some(clipped) = rect.clip(self.size) else {
            return Ok(None);
        };
        // Clipping to the screen keeps the top left corner, so `origin`
        // still names its pixel.
        let changed = self.copy(clipped, source, origin)?;
        Ok(Some(PatchUpdate {
            damaged: clipped,
            changed,
        }))
    }

    /// Copy `rect`, which lies on the screen, from `source`, whose pixel
    /// `origin` is the rectangle's top left pixel. Returns the tiles of
    /// `rect` whose pixels this changed: a copy of the pixels already
    /// there changes none, and writes none.
    fn copy(
        &mut self,
        rect: Rectangle,
        source: Source<'_>,
        origin: (u32, u32),
    ) -> Result<Vec<Rectangle>> {
        let format = PixelFormat::from_pixman(source.format)?;
        let src_row_bytes = rect.width as usize * format.bytes_per_pixel();
        let (left, top) = (origin.0 as usize, origin.1 as usize);
        let Some(last) = (top + rect.height as usize - 1)
            .checked_mul(source.stride)
            .and_then(|start| start.checked_add((left * format.bytes_per_pixel()) + src_row_bytes))
        else {
            bail!(
                "{rect} with a stride of {} bytes is too large to address",
                source.stride
            );
        };
        ensure!(
            source.data.len() >= last,
            "qemu sent {} bytes for {rect} with a stride of {} bytes, which needs {last}",
            source.data.len(),
            source.stride
        );
        let dst_stride = self.size.width as usize * 4;
        let dst_row_bytes = rect.width as usize * 4;
        if self.scratch.len() < dst_row_bytes {
            self.scratch.resize(dst_row_bytes, 0);
        }
        // Split, so that a row's new pixels and the screen can be held
        // at once.
        let Self {
            size,
            data,
            scratch,
        } = self;
        let converted = &mut scratch[..dst_row_bytes];
        // The tile columns the rectangle spans, and which of them a row
        // of it has changed. Rows are copied top down, so a row's tile
        // row is this one until it moves on, and each tile is reported
        // as that happens.
        let first_col = rect.x / TILE;
        let last_col = (rect.x + rect.width - 1) / TILE;
        let mut dirty = vec![false; (last_col - first_col + 1) as usize];
        let mut tile_row = rect.y / TILE;
        let mut changed = Vec::new();
        for row in 0..rect.height as usize {
            let y = rect.y + row as u32;
            if y / TILE != tile_row {
                take_tiles(*size, tile_row, first_col, &mut dirty, &mut changed);
                tile_row = y / TILE;
            }
            let src_start = (top + row) * source.stride + left * format.bytes_per_pixel();
            let dst_start = y as usize * dst_stride + rect.x as usize * 4;
            format.convert_row(
                &source.data[src_start..src_start + src_row_bytes],
                converted,
            );
            for (index, marked) in dirty.iter_mut().enumerate() {
                let col = first_col + index as u32;
                // This tile column's span of the row, as bytes from its
                // start.
                let from = ((col * TILE).max(rect.x) - rect.x) as usize * 4;
                let to = (((col + 1) * TILE).min(rect.x + rect.width) - rect.x) as usize * 4;
                let screen = &mut data[dst_start + from..dst_start + to];
                if screen != &converted[from..to] {
                    screen.copy_from_slice(&converted[from..to]);
                    *marked = true;
                }
            }
        }
        take_tiles(*size, tile_row, first_col, &mut dirty, &mut changed);
        Ok(changed)
    }

    /// The screen's pixels in `rect`, which must lie on it.
    fn crop(&self, rect: Rectangle) -> Result<Frame> {
        let stride = self.size.width as usize * 4;
        let row_bytes = rect.width as usize * 4;
        let mut data = Vec::with_capacity(row_bytes * rect.height as usize);
        for y in rect.y as usize..(rect.y + rect.height) as usize {
            let start = y * stride + rect.x as usize * 4;
            data.extend_from_slice(&self.data[start..start + row_bytes]);
        }
        Frame::new(rect.width, rect.height, row_bytes, data)
            .with_context(|| format!("cropping {rect} from a {} screen", self.size))
    }

    /// `rects`, each clipped to the screen, as
    /// [`crate::platform::ScreenSource::capture`] returns them.
    pub fn capture(&self, rects: &[Rectangle]) -> Result<Capture> {
        let patches = rects
            .iter()
            .filter_map(|rect| rect.clip(self.size))
            .map(|rect| Patch::new(rect, self.crop(rect)?))
            .collect::<Result<_>>()?;
        Capture::new(self.size, patches)
    }

    /// The whole screen, as one patch.
    pub fn capture_all(&self) -> Result<Capture> {
        Capture::whole(self.crop(Rectangle::full(self.size))?)
    }
}

/// Append the tiles of tile row `row` whose columns `marked` marks,
/// counted from `first_col`, to `changed`, clipped to a `size` screen
/// and with neighbouring columns joined into one rectangle. Clears the
/// marks, so a tile is never reported twice.
fn take_tiles(
    size: Size,
    row: u32,
    first_col: u32,
    marked: &mut [bool],
    changed: &mut Vec<Rectangle>,
) {
    let mut run: Option<u32> = None;
    // One past the end as well, so a run reaching the last column ends.
    for index in 0..=marked.len() {
        match (run, marked.get(index) == Some(&true)) {
            (None, true) => run = Some(first_col + index as u32),
            (Some(from), false) => {
                let to = first_col + index as u32;
                // Each tile of a screen andris accepts starts within it
                // (see `Size::check`), so these fit a u32.
                let tiles = Rectangle::new(from * TILE, row * TILE, (to - from) * TILE, TILE);
                changed.extend(tiles.clip(size));
                run = None;
            }
            _ => {}
        }
    }
    marked.fill(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Size = Size {
        width: 4,
        height: 3,
    };

    /// A `size` x8r8g8b8 image whose pixel (x, y) is BGRX (x, y, 7, 0xee),
    /// rows `stride` bytes apart with the padding set to 0xaa.
    fn image(size: Size, stride: usize) -> Vec<u8> {
        let mut data = vec![0xaa; stride * size.height as usize];
        for y in 0..size.height as usize {
            for x in 0..size.width as usize {
                let at = y * stride + x * 4;
                data[at..at + 4].copy_from_slice(&[x as u8, y as u8, 7, 0xee]);
            }
        }
        data
    }

    fn pixel(frame: &Frame, x: u32, y: u32) -> [u8; 4] {
        let row = frame.row(y).unwrap();
        let at = x as usize * 4;
        row[at..at + 4].try_into().unwrap()
    }

    /// What an update reported damaged, for the tests that care about
    /// nothing else of it.
    fn damaged(update: Option<PatchUpdate>) -> Option<Rectangle> {
        update.map(|update| update.damaged)
    }

    /// A screen three tiles wide and two tall, for the tests that need
    /// the copy's diff to tell one tile from another.
    const TILED: Size = Size {
        width: 3 * TILE,
        height: 2 * TILE,
    };

    /// `data`, an x8r8g8b8 image of `size` whose rows are `stride` bytes
    /// apart, as a screen holding it reads: packed rows with the unused
    /// byte cleared. Worked out without the copy, so that it is an
    /// expectation rather than a restatement.
    fn as_screen(size: Size, stride: usize, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for y in 0..size.height as usize {
            for x in 0..size.width as usize {
                let at = y * stride + x * 4;
                out.extend_from_slice(&[data[at], data[at + 1], data[at + 2], 0]);
            }
        }
        out
    }

    /// Every pixel the screen holds.
    fn screen_pixels(fb: &Framebuffer) -> Vec<u8> {
        let whole = fb.capture_all().unwrap().into_whole().unwrap();
        let mut out = Vec::new();
        for y in 0..fb.size().height {
            out.extend_from_slice(whole.row(y).unwrap());
        }
        out
    }

    /// `TILED`'s image, with the blue byte of pixel (`x`, `y`) bumped,
    /// and the whole of it as one source.
    fn with_pixel_changed(points: &[(usize, usize)]) -> Vec<u8> {
        let stride = TILED.width as usize * 4;
        let mut data = image(TILED, stride);
        for &(x, y) in points {
            data[y * stride + x * 4] ^= 0x80;
        }
        data
    }

    fn whole_of(data: &[u8]) -> Source<'_> {
        Source {
            data,
            stride: TILED.width as usize * 4,
            format: X8R8G8B8,
        }
    }

    /// The tile at column `col`, row `row` of `TILED`.
    fn tile(col: u32, row: u32) -> Rectangle {
        Rectangle::new(col * TILE, row * TILE, TILE, TILE)
    }

    /// A `TILED` screen holding its image, and that image.
    fn tiled() -> (Framebuffer, Vec<u8>) {
        let data = image(TILED, TILED.width as usize * 4);
        let mut fb = Framebuffer::new(TILED).unwrap();
        fb.replace(TILED, whole_of(&data)).unwrap();
        (fb, data)
    }

    /// qemu's updates describe what the guest's device flushed, not what
    /// it drew differently, so an update may hold exactly the pixels
    /// already on the screen. It must still be captured -- the hub's
    /// damage decides that -- but counting it as change would call the
    /// desktop busy while it stands still.
    #[test]
    fn an_identical_update_damages_and_changes_nothing() {
        let (mut fb, data) = tiled();
        let before = screen_pixels(&fb);
        let update = fb
            .update_from_patch(Rectangle::full(TILED), whole_of(&data), (0, 0))
            .unwrap()
            .expect("the whole screen lies on the screen");
        assert_eq!(update.damaged, Rectangle::full(TILED));
        assert!(
            update.changed.is_empty(),
            "a repaint of the same pixels was counted as change: {:?}",
            update.changed
        );
        assert_eq!(
            screen_pixels(&fb),
            as_screen(TILED, TILED.width as usize * 4, &data),
            "the copy left the pixels an unconditional one would have"
        );
        assert_eq!(screen_pixels(&fb), before);
    }

    /// Heat is counted per tile, so a pixel is reported as its whole
    /// tile -- and only the tiles holding a differing pixel are
    /// reported, each of them once however many of its rows differ.
    #[test]
    fn only_the_tiles_holding_a_differing_pixel_are_reported() {
        let (mut fb, data) = tiled();
        // One pixel in the top right tile, and three rows of a tile of
        // the bottom row, which must still be named once.
        let changed = with_pixel_changed(&[(140, 3), (10, 70), (10, 71), (10, 72)]);
        let update = fb
            .update_from_patch(Rectangle::full(TILED), whole_of(&changed), (0, 0))
            .unwrap()
            .unwrap();
        assert_eq!(update.damaged, Rectangle::full(TILED));
        assert_eq!(update.changed, vec![tile(2, 0), tile(0, 1)]);
        assert_eq!(
            screen_pixels(&fb),
            as_screen(TILED, TILED.width as usize * 4, &changed),
            "the copy left the pixels an unconditional one would have"
        );

        // Pixels going back to what they held before is change too: the
        // comparison is against the screen, not against an original.
        let update = fb
            .update_from_patch(Rectangle::full(TILED), whole_of(&data), (0, 0))
            .unwrap()
            .unwrap();
        assert_eq!(update.changed, vec![tile(2, 0), tile(0, 1)]);
    }

    /// A scanout of the size the screen already is is put through the
    /// update path rather than rebuilding the screen, so the two must
    /// land the same bytes: were they ever to differ, that swap would
    /// corrupt the picture a client is sent.
    #[test]
    fn a_full_screen_update_lands_what_building_the_screen_afresh_would() {
        let (mut fb, _) = tiled();
        let next = with_pixel_changed(&[(10, 3), (100, 100)]);
        fb.update_from_patch(Rectangle::full(TILED), whole_of(&next), (0, 0))
            .unwrap()
            .unwrap();
        let rebuilt = Framebuffer::from_source(TILED, whole_of(&next)).unwrap();
        assert_eq!(screen_pixels(&fb), screen_pixels(&rebuilt));
        assert_eq!(
            screen_pixels(&fb),
            as_screen(TILED, TILED.width as usize * 4, &next),
            "and both hold the source, worked out without either path"
        );
    }

    /// The hub rounds a rectangle out to tiles, so joining a row's
    /// neighbouring tiles costs nothing and keeps a full-screen update
    /// to a rectangle a tile row rather than one a tile.
    #[test]
    fn neighbouring_changed_tiles_of_a_row_join() {
        let (mut fb, _) = tiled();
        let changed = with_pixel_changed(&[(10, 3), (70, 3), (140, 3)]);
        let update = fb
            .update_from_patch(Rectangle::full(TILED), whole_of(&changed), (0, 0))
            .unwrap()
            .unwrap();
        assert_eq!(update.changed, vec![Rectangle::new(0, 0, 3 * TILE, TILE)]);
    }

    /// A rectangle need not start on a tile boundary, and the tiles it
    /// reports are of the screen's grid rather than its own.
    #[test]
    fn a_partial_rectangle_reports_the_screens_tiles() {
        let (mut fb, data) = tiled();
        let stride = TILED.width as usize * 4;
        let mut changed = data.clone();
        // A rectangle spanning three tile columns, with a pixel in the
        // first and last of them differing and the middle one untouched.
        let rect = Rectangle::new(60, 10, 70, 2);
        for (x, y) in [(60, 10), (129, 11)] {
            changed[y * stride + x * 4] ^= 0x80;
        }
        let update = fb
            .update_from_patch(
                rect,
                Source {
                    data: &changed[10 * stride + 60 * 4..],
                    stride,
                    format: X8R8G8B8,
                },
                (0, 0),
            )
            .unwrap()
            .unwrap();
        assert_eq!(update.damaged, rect);
        assert_eq!(update.changed, vec![tile(0, 0), tile(2, 0)]);
        assert_eq!(
            screen_pixels(&fb),
            as_screen(TILED, stride, &changed),
            "the copy left the pixels an unconditional one would have"
        );
    }

    #[test]
    fn x8r8g8b8_copies_across_and_clears_the_unused_byte() {
        let mut fb = Framebuffer::new(SIZE).unwrap();
        let data = image(SIZE, 20);
        fb.replace(
            SIZE,
            Source {
                data: &data,
                stride: 20,
                format: X8R8G8B8,
            },
        )
        .unwrap();
        let whole = fb.capture_all().unwrap().into_whole().unwrap();
        assert_eq!(whole.stride(), 16, "the copy has no padding");
        assert_eq!(pixel(&whole, 3, 2), [3, 2, 7, 0]);
        assert_eq!(pixel(&whole, 0, 1), [0, 1, 7, 0]);
    }

    #[test]
    fn the_other_formats_convert_to_bgrx() {
        // Red 0xc0, green 0x80 and blue 0x40 in each 8-bit format, and
        // pure red in the narrow ones, as the bytes qemu sends.
        const MIXED: [u8; 4] = [0x40, 0x80, 0xc0, 0];
        const RED: [u8; 4] = [0, 0, 0xff, 0];
        let cases: &[(u32, &[u8], [u8; 4])] = &[
            (A8R8G8B8, &[0x40, 0x80, 0xc0, 0x80], MIXED),
            (0x2003_0888, &[0xc0, 0x80, 0x40, 0x00], MIXED), // x8b8g8r8
            (0x2008_0888, &[0x00, 0xc0, 0x80, 0x40], MIXED), // b8g8r8x8
            (0x2009_0888, &[0x00, 0x40, 0x80, 0xc0], MIXED), // r8g8b8x8
            (0x1802_0888, &[0x40, 0x80, 0xc0], MIXED),       // r8g8b8
            (0x1803_0888, &[0xc0, 0x80, 0x40], MIXED),       // b8g8r8
            (0x1002_0565, &[0x00, 0xf8], RED),               // r5g6b5
            (0x1002_0555, &[0x00, 0x7c], RED),               // x1r5g5b5
        ];
        let size = Size {
            width: 1,
            height: 1,
        };
        for &(format, bytes, expected) in cases {
            let mut fb = Framebuffer::new(size).unwrap();
            fb.replace(
                size,
                Source {
                    data: bytes,
                    stride: bytes.len(),
                    format,
                },
            )
            .unwrap();
            let whole = fb.capture_all().unwrap().into_whole().unwrap();
            assert_eq!(pixel(&whole, 0, 0), expected, "format {format:#010x}");
        }
    }

    #[test]
    fn narrow_channels_scale_to_the_full_range() {
        // r5g6b5 with green at its midpoint and blue at its smallest step.
        let word: u16 = (0b100000 << 5) | 0b00001;
        let format = PixelFormat::from_pixman(0x1002_0565).unwrap();
        let mut out = [0u8; 4];
        format.convert_row(&word.to_le_bytes(), &mut out);
        assert_eq!(out, [0b0000_1000, 0b1000_0010, 0, 0]);
    }

    #[test]
    fn unreadable_formats_are_refused_by_code() {
        for code in [
            0x0804_0000_u32, // c8, indexed
            0x2001_0800,     // a8, alpha only
            0x2002_0aaa,     // 10-bit channels: not 1 to 8
            0x0801_0332,     // r3g3b2: 8 bits a pixel
        ] {
            let error = PixelFormat::from_pixman(code).unwrap_err().to_string();
            assert!(error.contains(&format!("{code:#010x}")), "{error}");
        }
    }

    #[test]
    fn updates_from_a_screen_and_from_a_patch_land_in_place() {
        let mut fb = Framebuffer::new(SIZE).unwrap();
        let screen = image(SIZE, 16);
        let rect = Rectangle::new(1, 1, 2, 2);
        assert_eq!(
            damaged(
                fb.update_from_patch(
                    rect,
                    Source {
                        data: &screen,
                        stride: 16,
                        format: X8R8G8B8,
                    },
                    (1, 1),
                )
                .unwrap()
            ),
            Some(rect)
        );
        let whole = fb.capture_all().unwrap().into_whole().unwrap();
        assert_eq!(pixel(&whole, 0, 0), [0, 0, 0, 0], "outside the rectangle");
        assert_eq!(pixel(&whole, 2, 2), [2, 2, 7, 0]);

        // A 2x1 patch with padding, landing at (2, 0).
        let patch = [9, 9, 9, 9, 8, 8, 8, 8, 0xaa, 0xaa];
        fb.update_from_patch(
            Rectangle::new(2, 0, 2, 1),
            Source {
                data: &patch,
                stride: 10,
                format: X8R8G8B8,
            },
            (0, 0),
        )
        .unwrap();
        let whole = fb.capture_all().unwrap().into_whole().unwrap();
        assert_eq!(pixel(&whole, 2, 0), [9, 9, 9, 0]);
        assert_eq!(pixel(&whole, 3, 0), [8, 8, 8, 0]);
    }

    #[test]
    fn updates_clip_to_the_screen_and_refuse_short_data() {
        let mut fb = Framebuffer::new(SIZE).unwrap();
        let screen = image(SIZE, 16);
        let source = Source {
            data: &screen,
            stride: 16,
            format: X8R8G8B8,
        };
        assert_eq!(
            damaged(
                fb.update_from_patch(Rectangle::new(3, 2, 5, 5), source, (3, 2))
                    .unwrap()
            ),
            Some(Rectangle::new(3, 2, 1, 1))
        );
        assert_eq!(
            damaged(
                fb.update_from_patch(Rectangle::new(9, 9, 1, 1), source, (0, 0))
                    .unwrap()
            ),
            None
        );
        // With padded rows, the last row needs only its pixels: 56 bytes
        // hold the screen, and 55 do not.
        let padded = image(SIZE, 20);
        let cut = |len: usize| Source {
            data: &padded[..len],
            stride: 20,
            format: X8R8G8B8,
        };
        assert!(
            fb.update_from_patch(Rectangle::full(SIZE), cut(56), (0, 0))
                .is_ok()
        );
        assert!(
            fb.update_from_patch(Rectangle::full(SIZE), cut(55), (0, 0))
                .is_err()
        );
        let unaddressable = Source {
            data: &screen,
            stride: usize::MAX,
            format: X8R8G8B8,
        };
        let error = fb
            .update_from_patch(Rectangle::full(SIZE), unaddressable, (0, 0))
            .unwrap_err();
        assert!(
            error.to_string().contains("too large to address"),
            "{error}"
        );
        let refused = Source {
            data: &screen,
            stride: 16,
            format: 0x0804_0000,
        };
        assert!(
            fb.update_from_patch(Rectangle::full(SIZE), refused, (0, 0))
                .is_err()
        );
    }

    #[test]
    fn a_refused_replacement_leaves_the_screen_as_it_was() {
        let mut fb = Framebuffer::new(SIZE).unwrap();
        let bigger = Size {
            width: 8,
            height: 8,
        };
        let short = vec![0; 16];
        assert!(
            fb.replace(
                bigger,
                Source {
                    data: &short,
                    stride: 32,
                    format: X8R8G8B8,
                },
            )
            .is_err()
        );
        assert_eq!(fb.size(), SIZE);
    }

    #[test]
    fn captures_clip_and_drop_rectangles() {
        let mut fb = Framebuffer::new(SIZE).unwrap();
        let screen = image(SIZE, 16);
        fb.replace(
            SIZE,
            Source {
                data: &screen,
                stride: 16,
                format: X8R8G8B8,
            },
        )
        .unwrap();
        let capture = fb
            .capture(&[Rectangle::new(2, 1, 9, 9), Rectangle::new(7, 7, 1, 1)])
            .unwrap();
        assert_eq!(capture.size(), SIZE);
        assert_eq!(capture.patches().len(), 1);
        let patch = &capture.patches()[0];
        assert_eq!(patch.rect(), Rectangle::new(2, 1, 2, 2));
        assert_eq!(pixel(patch.pixels(), 1, 1), [3, 2, 7, 0]);
    }
}
