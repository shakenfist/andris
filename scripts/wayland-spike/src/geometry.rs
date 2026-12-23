//! Rectangles, tiles, and the containment arithmetic the soundness number
//! rests on.
//!
//! Nothing here touches PipeWire, the portal or the clock, so all of it can
//! be tested against hand-built rectangle sets. That matters more than usual:
//! a bug in this file reports zero changed tiles outside the reported damage,
//! which reads as "damage is sound" and is indistinguishable from the result
//! the measurement hopes for.

use anyhow::{Result, ensure};

/// The side of a tile, in pixels. 64 matches the tile andris's own encoder
/// works in and the tile FreeRDP's damage workaround compares, so a number
/// measured here is comparable with both.
pub const TILE: u32 = 64;

/// A framebuffer's dimensions in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    pub const fn area(self) -> u64 {
        self.width as u64 * self.height as u64
    }

    /// Tiles across and down, the last of each possibly partial.
    pub const fn grid(self) -> (u32, u32) {
        (self.width.div_ceil(TILE), self.height.div_ceil(TILE))
    }
}

/// An area of a framebuffer, in the signed space PipeWire reports damage in.
///
/// `spa_meta_region` carries a signed position and an unsigned size, and
/// nothing stops a compositor reporting a region that starts off-screen or
/// runs past the edge. So the arithmetic is `i64` throughout -- which cannot
/// overflow for anything built out of an `i32` position and a `u32` size --
/// and clipping to the framebuffer is explicit rather than assumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rectangle {
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}

impl Rectangle {
    pub const fn new(x: i64, y: i64, width: i64, height: i64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// The whole of a framebuffer of `size`.
    pub const fn full(size: Size) -> Self {
        Self::new(0, 0, size.width as i64, size.height as i64)
    }

    /// One past the rightmost column.
    pub const fn right(&self) -> i64 {
        self.x.saturating_add(self.width)
    }

    /// One past the bottom row.
    pub const fn bottom(&self) -> i64 {
        self.y.saturating_add(self.height)
    }

    /// Whether the rectangle has no pixels. A zero side is also how SPA marks
    /// the end of a damage array, so an empty rectangle is never damage.
    pub const fn is_empty(&self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    pub const fn area(&self) -> u64 {
        if self.is_empty() {
            return 0;
        }
        (self.width as u64).saturating_mul(self.height as u64)
    }

    /// The part of the rectangle inside a framebuffer of `size`, or `None`
    /// when no pixel of it is.
    pub fn clip(&self, size: Size) -> Option<Rectangle> {
        let left = self.x.max(0);
        let top = self.y.max(0);
        let right = self.right().min(i64::from(size.width));
        let bottom = self.bottom().min(i64::from(size.height));
        if right <= left || bottom <= top {
            return None;
        }
        Some(Rectangle::new(left, top, right - left, bottom - top))
    }

    /// Whether the two rectangles share a pixel. Edges are half-open, so a
    /// rectangle ending where another begins does not intersect it.
    pub fn intersects(&self, other: &Rectangle) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }
}

/// The rectangle of tile (`col`, `row`) of a framebuffer of `size`, clipped
/// to it: the last column and row are partial unless the framebuffer is a
/// whole number of tiles across and down.
pub fn tile_rect(size: Size, col: u32, row: u32) -> Option<Rectangle> {
    Rectangle::new(
        i64::from(col) * i64::from(TILE),
        i64::from(row) * i64::from(TILE),
        i64::from(TILE),
        i64::from(TILE),
    )
    .clip(size)
}

/// The union of a frame's reported damage rectangles, one bit a pixel.
///
/// A per-pixel union rather than per-rectangle containment, because a tile
/// can be covered by two rectangles that each cover only part of it, and
/// summing rectangle areas double-counts wherever two overlap. With the union
/// rasterised, both questions the measurement asks -- is this pixel covered,
/// is this tile covered -- are a lookup, and neither can be got wrong by an
/// inclusion-exclusion slip.
#[derive(Clone, Debug)]
pub struct Coverage {
    size: Size,
    bits: Vec<u64>,
}

impl Coverage {
    /// Nothing covered, in a framebuffer of `size`.
    pub fn empty(size: Size) -> Self {
        let pixels = usize::try_from(size.area()).unwrap_or(usize::MAX);
        Self {
            size,
            bits: vec![0; pixels.div_ceil(64)],
        }
    }

    /// Cover every pixel of `rect` that lies inside the framebuffer.
    pub fn add(&mut self, rect: Rectangle) {
        let Some(rect) = rect.clip(self.size) else {
            return;
        };
        let width = self.size.width as usize;
        for y in rect.y..rect.bottom() {
            let row = y as usize * width;
            self.set_run(row + rect.x as usize, row + rect.right() as usize);
        }
    }

    /// Set bits `[from, to)`, a word at a time.
    fn set_run(&mut self, from: usize, to: usize) {
        let mut at = from;
        while at < to {
            let word = at / 64;
            let offset = at % 64;
            let span = (64 - offset).min(to - at);
            let mask = if span == 64 {
                u64::MAX
            } else {
                ((1u64 << span) - 1) << offset
            };
            self.bits[word] |= mask;
            at += span;
        }
    }

    pub fn is_covered(&self, x: u32, y: u32) -> bool {
        if x >= self.size.width || y >= self.size.height {
            return false;
        }
        let at = y as usize * self.size.width as usize + x as usize;
        self.bits[at / 64] & (1u64 << (at % 64)) != 0
    }

    /// How many pixels of the framebuffer the union covers.
    pub fn area(&self) -> u64 {
        self.bits
            .iter()
            .map(|word| u64::from(word.count_ones()))
            .sum()
    }
}

/// One frame's reported damage, clipped to the framebuffer.
#[derive(Clone, Debug)]
pub struct Damage {
    size: Size,
    rectangles: Vec<Rectangle>,
    coverage: Coverage,
    sum_area: u64,
}

impl Damage {
    /// The damage a frame reported. Rectangles are clipped to the framebuffer
    /// and empty ones are dropped -- a zero side is how SPA marks the end of
    /// the damage array, and a rectangle wholly off-screen covers nothing.
    pub fn reported(size: Size, reported: &[Rectangle]) -> Self {
        let mut coverage = Coverage::empty(size);
        let mut rectangles = Vec::with_capacity(reported.len());
        let mut sum_area = 0;
        for rectangle in reported {
            let Some(clipped) = rectangle.clip(size) else {
                continue;
            };
            coverage.add(clipped);
            sum_area += clipped.area();
            rectangles.push(clipped);
        }
        Self {
            size,
            rectangles,
            coverage,
            sum_area,
        }
    }

    /// What a buffer that carried no damage metadata has to be read as: the
    /// compositor reported nothing, so a client can only assume everything
    /// changed. Reported separately from arrival, so "no metadata" is never
    /// confused with "metadata saying everything changed".
    pub fn whole_frame(size: Size) -> Self {
        Self::reported(size, &[Rectangle::full(size)])
    }

    pub fn size(&self) -> Size {
        self.size
    }

    pub fn rectangles(&self) -> &[Rectangle] {
        &self.rectangles
    }

    /// The area of the union of the reported rectangles. This is the numerator
    /// of the coarseness ratio: overlapping rectangles, which Mutter's stale
    /// array tail can produce, are counted once.
    pub fn union_area(&self) -> u64 {
        self.coverage.area()
    }

    /// The areas of the reported rectangles added up, counting an overlap
    /// twice. Above the union area, it says the rectangles overlapped.
    pub fn sum_area(&self) -> u64 {
        self.sum_area
    }

    /// Whether any reported rectangle shares a pixel with `tile`.
    ///
    /// This is the predicate that matters for a backend built like andris's:
    /// damage fed into a `Region` marks every tile a rectangle touches, so a
    /// changed tile no rectangle touches is a tile such a backend never looks
    /// at.
    pub fn touches(&self, tile: Rectangle) -> bool {
        self.rectangles
            .iter()
            .any(|rectangle| rectangle.intersects(&tile))
    }

    /// Whether the reported rectangles between them cover every pixel of
    /// `tile` that lies inside the framebuffer.
    pub fn covers_tile(&self, tile: Rectangle) -> bool {
        let Some(tile) = tile.clip(self.size) else {
            return true;
        };
        for y in tile.y..tile.bottom() {
            for x in tile.x..tile.right() {
                if !self.coverage.is_covered(x as u32, y as u32) {
                    return false;
                }
            }
        }
        true
    }

    pub fn covers_pixel(&self, x: u32, y: u32) -> bool {
        self.coverage.is_covered(x, y)
    }
}

/// How one frame's pixels are laid out in a tightly packed framebuffer of our
/// own, and how many bytes of each pixel carry picture information.
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    pub size: Size,
    pub bytes_per_pixel: u32,
    /// The leading bytes of each pixel that are compared. For a format whose
    /// fourth byte is padding rather than alpha, the compositor need not
    /// define it, and comparing it would report changes that carry no picture.
    pub compared_bytes: u32,
}

impl Frame {
    pub const fn row_bytes(&self) -> usize {
        self.size.width as usize * self.bytes_per_pixel as usize
    }

    pub const fn byte_len(&self) -> usize {
        self.row_bytes() * self.size.height as usize
    }

    /// How many bytes of a PipeWire chunk a whole frame at this stride
    /// occupies: every row but the last at full stride, then the last row's
    /// pixels. The padding after the final row is not part of the picture and
    /// a producer need not write it, so counting it would read a complete
    /// frame as a short one.
    pub const fn strided_byte_len(&self, stride: usize) -> usize {
        stride
            .saturating_mul(self.size.height.saturating_sub(1) as usize)
            .saturating_add(self.row_bytes())
    }
}

/// How a frame's changed pixels and its reported damage line up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameDiff {
    /// Tiles with at least one changed pixel.
    pub changed_tiles: u64,
    /// Changed tiles that no reported rectangle touches at all. This is the
    /// soundness number: a backend that trusted damage would never look here.
    pub changed_tiles_outside_damage: u64,
    /// Changed tiles a rectangle touches but the reported rectangles do not
    /// between them cover. Granularity, not an omission, but worth separating.
    pub changed_tiles_partly_covered: u64,
    pub changed_pixels: u64,
    /// Changed pixels no reported rectangle covers. The same question asked
    /// at pixel granularity, for a backend that trusted the rectangles
    /// exactly rather than rounding them out to tiles.
    pub changed_pixels_outside_damage: u64,
}

/// Compare two frames tile by tile and ask, of every tile whose pixels
/// changed, whether the reported damage accounts for it.
///
/// Assumes each buffer holds a complete frame. If the compositor blitted only
/// the damaged region into a recycled buffer, the diff would compare two
/// buffers' histories, and a non-zero soundness result must be checked against
/// partial buffer writes before it is read as omitted damage.
pub fn compare(
    previous: &[u8],
    current: &[u8],
    frame: Frame,
    damage: &Damage,
) -> Result<FrameDiff> {
    ensure!(
        frame.compared_bytes > 0 && frame.compared_bytes <= frame.bytes_per_pixel,
        "comparing {} of {} bytes a pixel is not a sane pixel layout",
        frame.compared_bytes,
        frame.bytes_per_pixel
    );
    ensure!(
        previous.len() >= frame.byte_len() && current.len() >= frame.byte_len(),
        "a {}x{} frame of {} bytes a pixel needs {} bytes, got {} and {}",
        frame.size.width,
        frame.size.height,
        frame.bytes_per_pixel,
        frame.byte_len(),
        previous.len(),
        current.len()
    );
    ensure!(
        damage.size() == frame.size,
        "damage was reported for a {}x{} frame but the pixels are {}x{}",
        damage.size().width,
        damage.size().height,
        frame.size.width,
        frame.size.height
    );

    let (columns, rows) = frame.size.grid();
    let compared = frame.compared_bytes as usize;
    let pixel = frame.bytes_per_pixel as usize;
    let row_bytes = frame.row_bytes();
    let mut diff = FrameDiff::default();

    for row in 0..rows {
        for column in 0..columns {
            let Some(tile) = tile_rect(frame.size, column, row) else {
                continue;
            };
            let mut changed_pixels = 0;
            let mut changed_outside = 0;
            for y in tile.y..tile.bottom() {
                let line = y as usize * row_bytes;
                for x in tile.x..tile.right() {
                    let at = line + x as usize * pixel;
                    if previous[at..at + compared] != current[at..at + compared] {
                        changed_pixels += 1;
                        if !damage.covers_pixel(x as u32, y as u32) {
                            changed_outside += 1;
                        }
                    }
                }
            }
            if changed_pixels == 0 {
                continue;
            }
            diff.changed_tiles += 1;
            diff.changed_pixels += changed_pixels;
            diff.changed_pixels_outside_damage += changed_outside;
            if !damage.touches(tile) {
                diff.changed_tiles_outside_damage += 1;
            } else if !damage.covers_tile(tile) {
                diff.changed_tiles_partly_covered += 1;
            }
        }
    }
    Ok(diff)
}

/// Where one frame's pixels sit in a PipeWire buffer.
#[derive(Clone, Copy, Debug)]
pub struct BufferLayout {
    pub offset: usize,
    pub stride: usize,
    pub size: Size,
    pub bytes_per_pixel: u32,
}

/// Copy the rows of a frame out of a PipeWire buffer into a tightly packed
/// framebuffer of our own, dropping whatever padding the stride carries past
/// the end of each row. The padding is dropped rather than compared because a
/// compositor need not write it, and a frame-to-frame difference there is not
/// a changed pixel.
pub fn copy_rows(source: &[u8], layout: BufferLayout, destination: &mut [u8]) -> Result<()> {
    let row_bytes = layout.size.width as usize * layout.bytes_per_pixel as usize;
    ensure!(
        layout.stride >= row_bytes,
        "a stride of {} bytes cannot hold a row of {} pixels at {} bytes each",
        layout.stride,
        layout.size.width,
        layout.bytes_per_pixel
    );
    let height = layout.size.height as usize;
    let needed = layout
        .offset
        .saturating_add(layout.stride.saturating_mul(height.saturating_sub(1)))
        .saturating_add(row_bytes);
    ensure!(
        source.len() >= needed,
        "a {}x{} frame at offset {} with stride {} needs {} bytes of buffer, got {}",
        layout.size.width,
        layout.size.height,
        layout.offset,
        layout.stride,
        needed,
        source.len()
    );
    ensure!(
        destination.len() >= row_bytes * height,
        "a framebuffer of {} bytes cannot hold a {}x{} frame",
        destination.len(),
        layout.size.width,
        layout.size.height
    );
    for y in 0..height {
        let from = layout.offset + y * layout.stride;
        let to = y * row_bytes;
        destination[to..to + row_bytes].copy_from_slice(&source[from..from + row_bytes]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Size = Size::new(256, 128);

    fn frame(size: Size) -> Frame {
        Frame {
            size,
            bytes_per_pixel: 4,
            compared_bytes: 4,
        }
    }

    /// A framebuffer where every pixel differs from `base`'s inside `changed`.
    fn with_changes(size: Size, changed: &[Rectangle]) -> (Vec<u8>, Vec<u8>) {
        let frame = frame(size);
        let base = vec![0u8; frame.byte_len()];
        let mut changed_frame = base.clone();
        for rectangle in changed {
            for y in rectangle.y..rectangle.bottom() {
                for x in rectangle.x..rectangle.right() {
                    let at = y as usize * frame.row_bytes() + x as usize * 4;
                    changed_frame[at] = 0xff;
                }
            }
        }
        (base, changed_frame)
    }

    #[test]
    fn a_tile_exactly_on_a_rectangle_boundary_is_covered_and_its_neighbours_are_not() {
        let damage = Damage::reported(SCREEN, &[Rectangle::new(64, 64, 64, 64)]);
        let tile = |col, row| tile_rect(SCREEN, col, row).expect("tile inside the screen");

        assert!(damage.touches(tile(1, 1)));
        assert!(damage.covers_tile(tile(1, 1)));

        // The rectangle's edges are half-open: the tiles that begin where it
        // ends, and end where it begins, share no pixel with it.
        for (col, row) in [(0, 1), (2, 1), (1, 0)] {
            assert!(!damage.touches(tile(col, row)), "tile {col},{row} touched");
            assert!(
                !damage.covers_tile(tile(col, row)),
                "tile {col},{row} covered"
            );
        }
    }

    #[test]
    fn a_tile_straddling_two_adjacent_rectangles_is_covered_by_neither_alone() {
        let left = Rectangle::new(0, 0, 32, 64);
        let right = Rectangle::new(32, 0, 32, 64);
        let tile = tile_rect(SCREEN, 0, 0).expect("tile inside the screen");

        assert!(!Damage::reported(SCREEN, &[left]).covers_tile(tile));
        assert!(!Damage::reported(SCREEN, &[right]).covers_tile(tile));

        let both = Damage::reported(SCREEN, &[left, right]);
        assert!(both.covers_tile(tile));
        assert!(both.touches(tile));
        assert_eq!(both.union_area(), 64 * 64);
        assert_eq!(both.sum_area(), 64 * 64);
    }

    #[test]
    fn a_tile_the_rectangles_only_partly_cover_is_touched_but_not_covered() {
        let damage = Damage::reported(SCREEN, &[Rectangle::new(0, 0, 32, 64)]);
        let tile = tile_rect(SCREEN, 0, 0).expect("tile inside the screen");
        assert!(damage.touches(tile));
        assert!(!damage.covers_tile(tile));

        let (previous, current) = with_changes(SCREEN, &[Rectangle::new(0, 0, 64, 64)]);
        let diff = compare(&previous, &current, frame(SCREEN), &damage).expect("comparable");
        assert_eq!(diff.changed_tiles, 1);
        assert_eq!(diff.changed_tiles_outside_damage, 0);
        assert_eq!(diff.changed_tiles_partly_covered, 1);
        assert_eq!(diff.changed_pixels, 64 * 64);
        assert_eq!(diff.changed_pixels_outside_damage, 32 * 64);
    }

    #[test]
    fn an_empty_damage_list_covers_nothing_and_every_changed_tile_is_outside_it() {
        let damage = Damage::reported(SCREEN, &[]);
        assert_eq!(damage.rectangles().len(), 0);
        assert_eq!(damage.union_area(), 0);
        assert_eq!(damage.sum_area(), 0);

        let tile = tile_rect(SCREEN, 0, 0).expect("tile inside the screen");
        assert!(!damage.touches(tile));
        assert!(!damage.covers_tile(tile));

        let (previous, current) = with_changes(SCREEN, &[Rectangle::new(70, 70, 10, 10)]);
        let diff = compare(&previous, &current, frame(SCREEN), &damage).expect("comparable");
        assert_eq!(diff.changed_tiles, 1);
        assert_eq!(diff.changed_tiles_outside_damage, 1);
        assert_eq!(diff.changed_tiles_partly_covered, 0);
        assert_eq!(diff.changed_pixels, 100);
        assert_eq!(diff.changed_pixels_outside_damage, 100);
    }

    #[test]
    fn a_zero_sided_rectangle_is_not_damage() {
        // SPA's damage array runs to its first invalid entry, where invalid
        // means a zero side. One that reaches this far covers nothing.
        let damage = Damage::reported(SCREEN, &[Rectangle::new(0, 0, 0, 64)]);
        assert_eq!(damage.rectangles().len(), 0);
        assert!(!damage.touches(tile_rect(SCREEN, 0, 0).expect("tile inside the screen")));
    }

    #[test]
    fn a_rectangle_running_past_the_framebuffer_edge_is_clipped_to_it() {
        let small = Size::new(100, 100);
        let damage = Damage::reported(small, &[Rectangle::new(80, 80, 100, 100)]);
        assert_eq!(damage.rectangles(), &[Rectangle::new(80, 80, 20, 20)]);
        assert_eq!(damage.union_area(), 20 * 20);

        // The bottom right tile is 36x36 of real pixels, of which the clipped
        // rectangle covers 20x20, so it is touched but not covered.
        let tile = tile_rect(small, 1, 1).expect("tile inside the screen");
        assert_eq!(tile, Rectangle::new(64, 64, 36, 36));
        assert!(damage.touches(tile));
        assert!(!damage.covers_tile(tile));

        // And nothing was written outside the framebuffer on the way.
        assert!(!damage.covers_pixel(100, 100));
        assert!(damage.covers_pixel(99, 99));
    }

    #[test]
    fn a_rectangle_wholly_outside_the_framebuffer_is_dropped() {
        let damage = Damage::reported(SCREEN, &[Rectangle::new(-40, -40, 20, 20)]);
        assert_eq!(damage.rectangles().len(), 0);
        assert_eq!(damage.union_area(), 0);
    }

    #[test]
    fn a_negative_origin_is_clipped_rather_than_wrapped() {
        let damage = Damage::reported(SCREEN, &[Rectangle::new(-10, -10, 80, 80)]);
        assert_eq!(damage.rectangles(), &[Rectangle::new(0, 0, 70, 70)]);
        assert!(damage.covers_tile(tile_rect(SCREEN, 0, 0).expect("tile inside the screen")));
    }

    #[test]
    fn overlapping_rectangles_count_once_towards_the_union_and_twice_towards_the_sum() {
        let damage = Damage::reported(
            SCREEN,
            &[Rectangle::new(0, 0, 64, 64), Rectangle::new(32, 0, 64, 64)],
        );
        assert_eq!(damage.union_area(), 96 * 64);
        assert_eq!(damage.sum_area(), 2 * 64 * 64);
    }

    #[test]
    fn whole_frame_damage_covers_every_tile_including_the_partial_ones() {
        let odd = Size::new(100, 70);
        let damage = Damage::whole_frame(odd);
        assert_eq!(damage.union_area(), odd.area());
        let (columns, rows) = odd.grid();
        assert_eq!((columns, rows), (2, 2));
        for row in 0..rows {
            for column in 0..columns {
                let tile = tile_rect(odd, column, row).expect("tile inside the screen");
                assert!(damage.covers_tile(tile), "tile {column},{row} uncovered");
            }
        }
    }

    #[test]
    fn a_change_the_damage_covers_is_sound_and_one_beside_it_is_not() {
        let damage = Damage::reported(SCREEN, &[Rectangle::new(64, 0, 64, 64)]);
        let (previous, current) = with_changes(
            SCREEN,
            &[Rectangle::new(70, 10, 8, 8), Rectangle::new(200, 100, 4, 4)],
        );
        let diff = compare(&previous, &current, frame(SCREEN), &damage).expect("comparable");
        assert_eq!(diff.changed_tiles, 2);
        assert_eq!(diff.changed_tiles_outside_damage, 1);
        assert_eq!(diff.changed_pixels, 8 * 8 + 4 * 4);
        assert_eq!(diff.changed_pixels_outside_damage, 4 * 4);
    }

    #[test]
    fn an_unchanged_frame_has_no_changed_tiles_whatever_the_damage_says() {
        let damage = Damage::whole_frame(SCREEN);
        let (previous, current) = with_changes(SCREEN, &[]);
        let diff = compare(&previous, &current, frame(SCREEN), &damage).expect("comparable");
        assert_eq!(diff, FrameDiff::default());
    }

    #[test]
    fn padding_bytes_are_not_compared_when_the_format_leaves_them_undefined() {
        let size = Size::new(64, 64);
        let frame = Frame {
            size,
            bytes_per_pixel: 4,
            compared_bytes: 3,
        };
        let previous = vec![0u8; frame.byte_len()];
        let mut current = previous.clone();
        for pixel in 0..size.area() as usize {
            current[pixel * 4 + 3] = 0xff;
        }
        let damage = Damage::reported(size, &[]);
        let diff = compare(&previous, &current, frame, &damage).expect("comparable");
        assert_eq!(diff, FrameDiff::default());

        // The same change one byte earlier is a changed pixel.
        current[0] = 0xff;
        let diff = compare(&previous, &current, frame, &damage).expect("comparable");
        assert_eq!(diff.changed_pixels, 1);
        assert_eq!(diff.changed_pixels_outside_damage, 1);
    }

    #[test]
    fn comparing_a_frame_against_a_short_buffer_is_an_error_not_a_panic() {
        let frame = frame(SCREEN);
        let full = vec![0u8; frame.byte_len()];
        let short = vec![0u8; frame.byte_len() - 1];
        let damage = Damage::whole_frame(SCREEN);
        assert!(compare(&short, &full, frame, &damage).is_err());
        assert!(compare(&full, &short, frame, &damage).is_err());
    }

    #[test]
    fn damage_reported_for_another_size_of_frame_is_an_error() {
        let frame = frame(SCREEN);
        let pixels = vec![0u8; frame.byte_len()];
        let damage = Damage::whole_frame(Size::new(128, 128));
        assert!(compare(&pixels, &pixels, frame, &damage).is_err());
    }

    #[test]
    fn rows_are_copied_out_from_behind_a_padded_stride() {
        let size = Size::new(3, 2);
        let layout = BufferLayout {
            offset: 5,
            stride: 16,
            size,
            bytes_per_pixel: 4,
        };
        let mut source = vec![0u8; 5 + 16 + 12];
        source[5..17].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        source[21..33].copy_from_slice(&[21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32]);
        let mut destination = vec![0u8; 24];
        copy_rows(&source, layout, &mut destination).expect("copyable");
        assert_eq!(
            destination,
            vec![
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31,
                32
            ]
        );
    }

    #[test]
    fn a_stride_too_short_for_a_row_is_an_error() {
        let layout = BufferLayout {
            offset: 0,
            stride: 8,
            size: Size::new(3, 2),
            bytes_per_pixel: 4,
        };
        let source = vec![0u8; 1024];
        let mut destination = vec![0u8; 24];
        assert!(copy_rows(&source, layout, &mut destination).is_err());
    }

    #[test]
    fn a_buffer_too_short_for_the_frame_it_claims_is_an_error() {
        let layout = BufferLayout {
            offset: 0,
            stride: 12,
            size: Size::new(3, 2),
            bytes_per_pixel: 4,
        };
        let source = vec![0u8; 23];
        let mut destination = vec![0u8; 24];
        assert!(copy_rows(&source, layout, &mut destination).is_err());
    }

    #[test]
    fn an_omitted_region_survives_the_whole_path_from_buffer_to_soundness() {
        // The measurement end to end, minus PipeWire: two buffers with a
        // padded stride, copied out and compared against a damage list that
        // reports one of the two changes and omits the other.
        let size = Size::new(192, 128);
        let layout = BufferLayout {
            offset: 64,
            stride: size.width as usize * 4 + 48,
            size,
            bytes_per_pixel: 4,
        };
        let buffer_bytes = layout.offset + layout.stride * size.height as usize;
        let mut first = vec![0u8; buffer_bytes];
        // Padding bytes nobody writes, to prove the copy drops them rather
        // than comparing them.
        for (at, byte) in first.iter_mut().enumerate() {
            *byte = (at % 251) as u8;
        }
        let paint = |buffer: &mut [u8], rectangle: Rectangle, value: u8| {
            for y in rectangle.y..rectangle.bottom() {
                for x in rectangle.x..rectangle.right() {
                    let at = layout.offset + y as usize * layout.stride + x as usize * 4;
                    buffer[at..at + 4].fill(value);
                }
            }
        };
        paint(&mut first, Rectangle::full(size), 0x10);
        let mut second = first.clone();
        let reported = Rectangle::new(0, 0, 64, 64);
        let omitted = Rectangle::new(128, 64, 64, 64);
        paint(&mut second, reported, 0x20);
        paint(&mut second, omitted, 0x30);

        let frame = frame(size);
        let mut previous = vec![0u8; frame.byte_len()];
        let mut current = vec![0u8; frame.byte_len()];
        copy_rows(&first, layout, &mut previous).expect("copyable");
        copy_rows(&second, layout, &mut current).expect("copyable");

        let damage = Damage::reported(size, &[reported]);
        let diff = compare(&previous, &current, frame, &damage).expect("comparable");
        assert_eq!(diff.changed_tiles, 2);
        assert_eq!(diff.changed_tiles_outside_damage, 1);
        assert_eq!(diff.changed_pixels, 2 * 64 * 64);
        assert_eq!(diff.changed_pixels_outside_damage, 64 * 64);

        // And with both reported, nothing is left out.
        let damage = Damage::reported(size, &[reported, omitted]);
        let diff = compare(&previous, &current, frame, &damage).expect("comparable");
        assert_eq!(diff.changed_tiles, 2);
        assert_eq!(diff.changed_tiles_outside_damage, 0);
        assert_eq!(diff.changed_pixels_outside_damage, 0);
    }

    #[test]
    fn the_tile_grid_rounds_out_and_the_last_tiles_are_partial() {
        assert_eq!(Size::new(128, 128).grid(), (2, 2));
        assert_eq!(Size::new(129, 1).grid(), (3, 1));
        assert_eq!(
            tile_rect(Size::new(129, 1), 2, 0),
            Some(Rectangle::new(128, 0, 1, 1))
        );
        assert_eq!(tile_rect(Size::new(129, 1), 3, 0), None);
    }
}
