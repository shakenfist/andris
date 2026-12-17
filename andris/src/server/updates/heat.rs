//! Finding the area of the desktop worth sending as a video stream:
//! one that keeps changing, frame after frame, and looks like a
//! photograph.
//!
//! # Heat
//!
//! [`HeatMap`] keeps, for each [`TILE`] x [`TILE`] tile, its recent
//! changes, each with its time and whether the tile went out
//! photographic: drawn as JPEG, or as a stream's frame. The two come
//! from different places, at different rates. Times come from the
//! platform, which reports every change it delivers through
//! [`HeatMap::record_change`]; the verdict comes from the encoder, and
//! only with a frame the display channel managed to send, through
//! [`HeatMap::record`]. So nothing here looks at pixels, and a change
//! that carries no verdict of its own takes the tile's last one, a tile
//! nothing has sent yet counting as not photographic. A frame settles
//! its verdict on the change the platform already recorded, where there
//! is one, so a change andris both saw and sent counts once. Change is
//! counted where it happens rather than where it is sent, because a link
//! too slow to send often would otherwise never show a tile as hot.
//!
//! A tile is *hot* when it changed at least [`HOT_FRAMES`] times
//! within [`HOT_WINDOW`], with no gap of more than [`HOT_MAX_GAP`]
//! between one change and the next, nor since the last. A longer gap
//! starts the count again. These are spice-server's numbers for starting
//! a stream, which it counts over drawing commands of the same box; andris
//! has no drawing commands, only tiles that changed, so it counts them a
//! tile at a time.
//!
//! # Candidates
//!
//! A candidate is a 4-connected cluster of hot tiles, as the rectangle
//! that bounds it, clipped to the surface. It must be at least
//! [`MIN_STREAM_SIDE`] pixels each way, and at least
//! [`MIN_PHOTOGRAPHIC_PERCENT`] of its tiles' recent changes must have
//! gone out photographic. That last test is what keeps continuous change
//! that is not a picture from streaming: a scrolling terminal, a build
//! log, an animated progress bar. A client that turned JPEG off therefore
//! never gets a stream, which is deliberate: it asked for exact pixels.
//!
//! [`choose`] then decides, for one channel's one stream: the largest
//! candidate the encoder can take starts a stream, and while one lives,
//! a candidate that outgrows it ends it.
//!
//! Each tile keeps at most [`MAX_TILE_CHANGES`] changes, so its history
//! stays bounded whatever rate change arrives at.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

use super::stream::fits_encoder;
use crate::platform::{Rectangle, Region, Size, TILE};

/// How many times a tile must change, within [`HOT_WINDOW`], for it to
/// be hot: spice-server starts a stream after 20 frames of the same box.
pub const HOT_FRAMES: usize = 20;

/// How far back a tile's changes count. At 30 changes a second,
/// [`HOT_FRAMES`] of them take two thirds of this; a desktop that changes
/// fewer than 10 times a second never streams.
pub const HOT_WINDOW: Duration = Duration::from_secs(2);

/// The longest gap between a tile's changes that keeps its count going:
/// spice-server's limit between frames of a stream-to-be. A video plays
/// at well under this, while a person typing or scrolling now and then
/// leaves gaps over it.
pub const HOT_MAX_GAP: Duration = Duration::from_millis(200);

/// The least share of a candidate's recent changes, in percent, that
/// must have gone out photographic: spice-server's share of "gradual"
/// drawing commands a stream needs.
pub const MIN_PHOTOGRAPHIC_PERCENT: usize = 20;

/// The shortest side of a stream, in pixels: two tiles, above
/// spice-server's 96 pixels, so that a single busy tile, such as a
/// spinner, never streams.
pub const MIN_STREAM_SIDE: u32 = 2 * TILE;

/// The change rate a tile's history is sized for, in changes a second:
/// a 60 Hz desktop. Andris imposes no such limit -- the platform reports
/// change as fast as it happens.
const SIZED_FOR_CHANGES_PER_SECOND: u128 = 60;

/// The most changes a tile keeps: as many as [`HOT_WINDOW`] holds at
/// `SIZED_FOR_CHANGES_PER_SECOND`. This bounds memory and nothing else.
/// Change arrives faster than that and the oldest change makes room for
/// the newest, which is the right way round because the newest say
/// whether to stream now; [`HOT_FRAMES`] is far below the cap, so a tile
/// whose history is full still streams.
pub const MAX_TILE_CHANGES: usize =
    (HOT_WINDOW.as_millis() * SIZED_FOR_CHANGES_PER_SECOND / 1000) as usize;

/// How many times its own area a live stream's cluster may grow to
/// before the stream ends, so that detection can start afresh over the
/// larger area: a video window that was moved or enlarged.
pub const OUTGROWN_FACTOR: u64 = 2;

/// One change to one tile.
#[derive(Debug, Clone, Copy)]
struct Change {
    at: Instant,
    /// Whether the tile went out photographic.
    photographic: bool,
    /// Whether an encoder decided that, rather than it being inherited
    /// from the tile's last change. A change still awaiting its verdict
    /// takes the one the frame that sends it brings, so a change the
    /// platform reported and andris sent counts once, not twice.
    verdicted: bool,
}

/// An area worth streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    /// The bounds of the cluster of hot tiles, clipped to the surface:
    /// whole tiles but at the surface's edges.
    pub rect: Rectangle,
}

/// What the display channel should do about its stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Start a stream over the rectangle.
    Start(Rectangle),
    /// End the live stream: a cluster that touches it has outgrown it.
    End,
    /// Nothing: no candidate, or the live stream still fits.
    Stay,
}

/// What the display channel should do, given this frame's `candidates`
/// and the `live` stream's rectangle, if one lives.
///
/// Without a stream, the largest candidate the encoder can take
/// ([`fits_encoder`]) starts one: a larger area is left to the draws
/// whole, rather than streamed in part with the rest of it drawn. With a
/// stream, a candidate that touches it and is more than
/// [`OUTGROWN_FACTOR`] times its area ends it, however large; any other
/// candidate waits until it has ended, since a channel has one stream
/// at a time.
pub fn choose(candidates: &[Candidate], live: Option<Rectangle>) -> Choice {
    match live {
        None => candidates
            .iter()
            .filter(|candidate| fits_encoder(candidate.rect.width, candidate.rect.height))
            .max_by_key(|candidate| candidate.rect.area())
            .map_or(Choice::Stay, |candidate| Choice::Start(candidate.rect)),
        Some(stream) => {
            let outgrown = candidates.iter().any(|candidate| {
                candidate.rect.intersects(&stream)
                    && candidate.rect.area() > stream.area().saturating_mul(OUTGROWN_FACTOR)
            });
            if outgrown { Choice::End } else { Choice::Stay }
        }
    }
}

/// The recent changes of every tile of one surface.
#[derive(Debug, Clone)]
pub struct HeatMap {
    /// The surface's tiles; no tile is held, only the grid.
    grid: Region,
    /// One entry a tile, row by row: its changes since its count last
    /// started, oldest first, none older than [`HOT_WINDOW`] at the last
    /// change.
    tiles: Vec<VecDeque<Change>>,
}

impl HeatMap {
    /// No changes yet, on a surface of `size`.
    pub fn new(size: Size) -> Self {
        let grid = Region::empty(size);
        let (columns, rows) = grid.grid();
        Self {
            grid,
            tiles: vec![VecDeque::new(); columns as usize * rows as usize],
        }
    }

    /// Forget every change, for a new surface of `size`.
    pub fn reset(&mut self, size: Size) {
        *self = Self::new(size);
    }

    /// Record a frame sent at `now`: it changed the tiles of `changed`,
    /// and those also in `photographic` went out photographic. Where the
    /// platform already recorded the change this frame carries, the
    /// verdict settles that change in place; where it did not (the
    /// scrub's findings, the first frame of a new or resized surface),
    /// the frame records a change of its own. Regions of
    /// another size than the surface's record nothing.
    pub fn record(&mut self, now: Instant, changed: &Region, photographic: &Region) {
        if changed.size() != self.grid.size() {
            return;
        }
        let columns = self.grid.grid().0;
        for (col, row) in changed.tiles() {
            let Some(changes) = self.tiles.get_mut(index(columns, col, row)) else {
                continue;
            };
            let verdict =
                photographic.size() == changed.size() && photographic.contains_tile(col, row);
            match changes.back_mut() {
                // Only a change still inside the run this frame belongs
                // to takes the verdict. Further back than that the run
                // has stopped, and a frame settling its verdict there
                // would spend it on a change about to be cleared.
                Some(last)
                    if !last.verdicted && now.saturating_duration_since(last.at) <= HOT_MAX_GAP =>
                {
                    last.photographic = verdict;
                    last.verdicted = true;
                }
                _ => push(changes, now, Some(verdict)),
            }
        }
    }

    /// Record a change the platform delivered at `at`, to the tiles of
    /// `changed`. Nothing has been encoded, so each tile's change takes
    /// that tile's own last photographic verdict, and a tile with none
    /// left to read counts as not photographic: a tile nothing has sent
    /// cannot have earned a JPEG, so waiting for its first verdict can
    /// only delay a stream, never invent one. Regions of another size
    /// than the surface's record nothing.
    pub fn record_change(&mut self, at: Instant, changed: &Region) {
        if changed.size() != self.grid.size() {
            return;
        }
        let columns = self.grid.grid().0;
        for (col, row) in changed.tiles() {
            let Some(changes) = self.tiles.get_mut(index(columns, col, row)) else {
                continue;
            };
            push(changes, at, None);
        }
    }

    /// Forget the changes of every tile of `region`, as when a stream
    /// over it ends: a stream there again needs [`HOT_FRAMES`] fresh
    /// frames.
    pub fn forget(&mut self, region: &Region) {
        if region.size() != self.grid.size() {
            return;
        }
        let columns = self.grid.grid().0;
        for (col, row) in region.tiles() {
            if let Some(changes) = self.tiles.get_mut(index(columns, col, row)) {
                changes.clear();
            }
        }
    }

    /// The candidates for a stream at `now`, largest first.
    pub fn candidates(&self, now: Instant) -> Vec<Candidate> {
        let (columns, rows) = self.grid.grid();
        let hot: Vec<bool> = self
            .tiles
            .iter()
            .map(|changes| recent(changes, now).count() >= HOT_FRAMES && !stale(changes, now))
            .collect();
        let mut seen = vec![false; hot.len()];
        let mut candidates = Vec::new();
        for start in 0..hot.len() {
            if !hot[start] || seen[start] {
                continue;
            }
            // Walk the cluster, four ways.
            seen[start] = true;
            let mut cluster = Region::empty(self.grid.size());
            let (mut changes, mut photographic) = (0, 0);
            let mut queue = vec![start];
            while let Some(at) = queue.pop() {
                let (col, row) = (
                    (at % columns as usize) as u32,
                    (at / columns as usize) as u32,
                );
                cluster.insert_tile(col, row);
                for change in recent(&self.tiles[at], now) {
                    changes += 1;
                    photographic += usize::from(change.photographic);
                }
                let neighbours = [
                    (col > 0).then(|| (col - 1, row)),
                    (col + 1 < columns).then_some((col + 1, row)),
                    (row > 0).then(|| (col, row - 1)),
                    (row + 1 < rows).then_some((col, row + 1)),
                ];
                for (c, r) in neighbours.into_iter().flatten() {
                    let next = index(columns, c, r);
                    if hot[next] && !seen[next] {
                        seen[next] = true;
                        queue.push(next);
                    }
                }
            }
            let Some(rect) = cluster.bounds() else {
                continue;
            };
            if rect.width >= MIN_STREAM_SIDE
                && rect.height >= MIN_STREAM_SIDE
                && photographic * 100 >= changes * MIN_PHOTOGRAPHIC_PERCENT
            {
                candidates.push(Candidate { rect });
            }
        }
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.rect.area()));
        candidates
    }
}

/// Add a change at `now` to one tile's history, first dropping what no
/// longer counts: everything, when the gap since the last change is over
/// [`HOT_MAX_GAP`] and the count starts again; then the front while it is
/// older than [`HOT_WINDOW`]; then the front once more at
/// [`MAX_TILE_CHANGES`], so the cap costs the oldest change rather than
/// the new one. A `photographic` of `None` means the caller has no
/// verdict for the change and it takes the tile's last.
fn push(changes: &mut VecDeque<Change>, now: Instant, photographic: Option<bool>) {
    if changes
        .back()
        .is_some_and(|last| now.saturating_duration_since(last.at) > HOT_MAX_GAP)
    {
        changes.clear();
    }
    while changes
        .front()
        .is_some_and(|first| now.saturating_duration_since(first.at) > HOT_WINDOW)
    {
        changes.pop_front();
    }
    if changes.len() >= MAX_TILE_CHANGES {
        changes.pop_front();
    }
    // An inherited verdict is read from what is left, so a run a gap
    // cleared carries none of its old character forward: a terminal
    // scrolling where a video stopped is not taken for a video until the
    // encoder has said it is one.
    let verdicted = photographic.is_some();
    let photographic =
        photographic.unwrap_or_else(|| changes.back().is_some_and(|last| last.photographic));
    changes.push_back(Change {
        at: now,
        photographic,
        verdicted,
    });
}

/// The changes within [`HOT_WINDOW`] of `now`.
fn recent(changes: &VecDeque<Change>, now: Instant) -> impl Iterator<Item = &Change> {
    changes
        .iter()
        .filter(move |change| now.saturating_duration_since(change.at) <= HOT_WINDOW)
}

/// Whether the last change is more than [`HOT_MAX_GAP`] before `now`, or
/// there is none: the tile's count has stopped.
fn stale(changes: &VecDeque<Change>, now: Instant) -> bool {
    changes
        .back()
        .is_none_or(|last| now.saturating_duration_since(last.at) > HOT_MAX_GAP)
}

/// The entry of tile (`col`, `row`) in a grid `columns` tiles wide.
fn index(columns: u32, col: u32, row: u32) -> usize {
    row as usize * columns as usize + col as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Size = Size {
        width: 640,
        height: 384,
    };

    /// A frame every 33 ms, the default rate.
    const FRAME: Duration = Duration::from_millis(33);

    fn region(rects: &[Rectangle]) -> Region {
        let mut region = Region::empty(SIZE);
        for &rect in rects {
            region.add(rect);
        }
        region
    }

    /// Record `frames` frames from `start`, one every [`FRAME`], each
    /// changing `area`, photographic if `photo`. Returns the time of the
    /// last.
    fn frames(
        heat: &mut HeatMap,
        start: Instant,
        frames: u32,
        area: Rectangle,
        photo: bool,
    ) -> Instant {
        let changed = region(&[area]);
        let photographic = if photo {
            changed.clone()
        } else {
            Region::empty(SIZE)
        };
        let mut at = start;
        for frame in 0..frames {
            at = start + FRAME * frame;
            heat.record(at, &changed, &photographic);
        }
        at
    }

    /// Record `count` platform changes from `start`, one every
    /// `interval`, each changing `area`. Returns the time of the last.
    fn platform(
        heat: &mut HeatMap,
        start: Instant,
        count: u32,
        interval: Duration,
        area: Rectangle,
    ) -> Instant {
        let changed = region(&[area]);
        let mut at = start;
        for change in 0..count {
            at = start + interval * change;
            heat.record_change(at, &changed);
        }
        at
    }

    const VIDEO: Rectangle = Rectangle::new(128, 64, 256, 192);

    #[test]
    fn a_moving_photograph_streams_after_twenty_frames() {
        let mut heat = HeatMap::new(SIZE);
        let start = Instant::now();
        let last = frames(&mut heat, start, 19, VIDEO, true);
        assert!(heat.candidates(last).is_empty(), "19 frames are not enough");
        let last = frames(&mut heat, last + FRAME, 1, VIDEO, true);
        assert_eq!(heat.candidates(last), vec![Candidate { rect: VIDEO }]);
        assert_eq!(choose(&heat.candidates(last), None), Choice::Start(VIDEO));
        // Still hot until the gap passes.
        assert_eq!(heat.candidates(last + HOT_MAX_GAP).len(), 1);
        assert!(heat.candidates(last + HOT_MAX_GAP + FRAME).is_empty());
    }

    #[test]
    fn continuous_change_that_is_not_a_photograph_never_streams() {
        let mut heat = HeatMap::new(SIZE);
        let last = frames(&mut heat, Instant::now(), 100, VIDEO, false);
        assert!(heat.candidates(last).is_empty());
    }

    #[test]
    fn a_fifth_photographic_is_enough() {
        // Four frames in five lossless, every fifth photographic.
        let mut heat = HeatMap::new(SIZE);
        let changed = region(&[VIDEO]);
        let start = Instant::now();
        let mut at = start;
        for frame in 0..40u32 {
            at = start + FRAME * frame;
            let photographic = if frame % 5 == 0 {
                changed.clone()
            } else {
                Region::empty(SIZE)
            };
            heat.record(at, &changed, &photographic);
        }
        assert_eq!(heat.candidates(at).len(), 1);

        // One in six is not.
        let mut heat = HeatMap::new(SIZE);
        for frame in 0..42u32 {
            at = start + FRAME * frame;
            let photographic = if frame % 6 == 0 {
                changed.clone()
            } else {
                Region::empty(SIZE)
            };
            heat.record(at, &changed, &photographic);
        }
        assert!(heat.candidates(at).is_empty());
    }

    #[test]
    fn a_one_tile_animation_never_streams() {
        let mut heat = HeatMap::new(SIZE);
        let last = frames(
            &mut heat,
            Instant::now(),
            100,
            Rectangle::new(64, 64, 64, 64),
            true,
        );
        assert!(heat.candidates(last).is_empty());
        // Nor does a strip one tile tall.
        let mut heat = HeatMap::new(SIZE);
        let last = frames(
            &mut heat,
            Instant::now(),
            100,
            Rectangle::new(0, 64, 640, 64),
            true,
        );
        assert!(heat.candidates(last).is_empty());
    }

    #[test]
    fn a_pause_over_the_gap_starts_the_count_again() {
        let mut heat = HeatMap::new(SIZE);
        let start = Instant::now();
        let last = frames(&mut heat, start, 15, VIDEO, true);
        // 250 ms later, 15 more frames make 30 in under 2 s, but the run
        // is only 15 long.
        let resumed = last + Duration::from_millis(250);
        let last = frames(&mut heat, resumed, 15, VIDEO, true);
        assert!(heat.candidates(last).is_empty());
        let last = frames(&mut heat, last + FRAME, 5, VIDEO, true);
        assert_eq!(heat.candidates(last).len(), 1);
    }

    #[test]
    fn a_pause_within_the_gap_does_not() {
        let mut heat = HeatMap::new(SIZE);
        let start = Instant::now();
        let last = frames(&mut heat, start, 10, VIDEO, true);
        let last = frames(&mut heat, last + HOT_MAX_GAP, 10, VIDEO, true);
        assert_eq!(heat.candidates(last).len(), 1);
    }

    #[test]
    fn only_the_window_counts() {
        // One frame every 150 ms: 20 of them take 2.85 s, so at most 14
        // fall within any 2 s.
        let mut heat = HeatMap::new(SIZE);
        let changed = region(&[VIDEO]);
        let start = Instant::now();
        let mut at = start;
        for frame in 0..40u32 {
            at = start + Duration::from_millis(150) * frame;
            heat.record(at, &changed, &changed);
        }
        assert!(heat.candidates(at).is_empty());
    }

    #[test]
    fn clusters_are_four_connected_and_the_largest_comes_first() {
        let mut heat = HeatMap::new(SIZE);
        let small = Rectangle::new(0, 0, 128, 128);
        // Touches `small` only at a corner.
        let large = Rectangle::new(128, 128, 256, 256);
        let changed = region(&[small, large]);
        let start = Instant::now();
        let mut at = start;
        for frame in 0..20u32 {
            at = start + FRAME * frame;
            heat.record(at, &changed, &changed);
        }
        let candidates = heat.candidates(at);
        assert_eq!(
            candidates,
            vec![Candidate { rect: large }, Candidate { rect: small }]
        );
        assert_eq!(choose(&candidates, None), Choice::Start(large));
    }

    #[test]
    fn a_cluster_at_the_edge_is_clipped_to_the_surface() {
        let size = Size {
            width: 300,
            height: 200,
        };
        let mut heat = HeatMap::new(size);
        let mut changed = Region::empty(size);
        changed.add(Rectangle::new(128, 64, 172, 136));
        let start = Instant::now();
        let mut at = start;
        for frame in 0..20u32 {
            at = start + FRAME * frame;
            heat.record(at, &changed, &changed);
        }
        assert_eq!(
            heat.candidates(at),
            vec![Candidate {
                rect: Rectangle::new(128, 64, 172, 136)
            }]
        );
    }

    #[test]
    fn forgotten_tiles_need_fresh_frames() {
        let mut heat = HeatMap::new(SIZE);
        let last = frames(&mut heat, Instant::now(), 20, VIDEO, true);
        heat.forget(&region(&[VIDEO]));
        assert!(heat.candidates(last).is_empty());
        let last = frames(&mut heat, last + FRAME, 19, VIDEO, true);
        assert!(heat.candidates(last).is_empty());
        let last = frames(&mut heat, last + FRAME, 1, VIDEO, true);
        assert_eq!(heat.candidates(last).len(), 1);
    }

    #[test]
    fn a_live_stream_ends_only_when_outgrown() {
        let stream = Rectangle::new(128, 128, 128, 128);
        let candidate = |rect| Candidate { rect };
        // Inside it, or the same: it feeds the stream.
        assert_eq!(choose(&[candidate(stream)], Some(stream)), Choice::Stay);
        // Twice its area: still within the limit.
        let twice = Rectangle::new(128, 128, 256, 128);
        assert_eq!(choose(&[candidate(twice)], Some(stream)), Choice::Stay);
        // More than twice, and touching it: outgrown.
        let larger = Rectangle::new(64, 128, 320, 128);
        assert_eq!(choose(&[candidate(larger)], Some(stream)), Choice::End);
        // A larger candidate elsewhere waits.
        let elsewhere = Rectangle::new(384, 0, 256, 256);
        assert_eq!(choose(&[candidate(elsewhere)], Some(stream)), Choice::Stay);
        assert_eq!(choose(&[], Some(stream)), Choice::Stay);
        assert_eq!(choose(&[], None), Choice::Stay);
    }

    #[test]
    fn regions_of_another_size_are_ignored() {
        let mut heat = HeatMap::new(SIZE);
        let other = Region::full(Size {
            width: 64,
            height: 64,
        });
        let start = Instant::now();
        for frame in 0..30u32 {
            heat.record(start + FRAME * frame, &other, &other);
            heat.record_change(start + FRAME * frame, &other);
        }
        heat.forget(&other);
        assert!(heat.candidates(start + FRAME * 29).is_empty());
    }

    #[test]
    fn a_tile_keeps_a_bounded_history_however_fast_frames_come() {
        // A frame every millisecond, ten times the command line's fastest
        // rate, for longer than the window.
        let mut heat = HeatMap::new(SIZE);
        let changed = region(&[VIDEO]);
        let start = Instant::now();
        let mut at = start;
        for frame in 0..3000u32 {
            at = start + Duration::from_millis(u64::from(frame));
            heat.record(at, &changed, &changed);
        }
        assert_eq!(MAX_TILE_CHANGES, 120);
        assert!(
            heat.tiles
                .iter()
                .all(|changes| changes.len() <= MAX_TILE_CHANGES)
        );
        // Still hot.
        assert_eq!(heat.candidates(at).len(), 1);
    }

    #[test]
    fn a_tile_with_no_verdict_yet_counts_as_not_photographic() {
        let mut heat = HeatMap::new(SIZE);
        let last = platform(&mut heat, Instant::now(), 100, FRAME, VIDEO);
        assert!(heat.candidates(last).is_empty());
    }

    #[test]
    fn a_tile_inherits_its_last_verdict() {
        // One photographic frame sent, then change the platform reported
        // with no encoder behind it: the tile keeps the verdict.
        let mut heat = HeatMap::new(SIZE);
        let start = Instant::now();
        let sent = frames(&mut heat, start, 1, VIDEO, true);
        let last = platform(&mut heat, sent + FRAME, 59, FRAME, VIDEO);
        assert_eq!(heat.candidates(last), vec![Candidate { rect: VIDEO }]);

        // A later frame that went out lossless turns the inheritance
        // around, and the share falls away as the window moves on.
        let sent = frames(&mut heat, last + FRAME, 1, VIDEO, false);
        let last = platform(&mut heat, sent + FRAME, 59, FRAME, VIDEO);
        assert!(heat.candidates(last).is_empty());
    }

    #[test]
    fn changes_at_thirty_hertz_with_verdicts_at_four_hertz_stream() {
        // The arithmetic the split exists for: the platform reports
        // change every 33 ms while the link carries a frame only every
        // 250 ms, so one change in eight has a verdict of its own. That
        // is under MIN_PHOTOGRAPHIC_PERCENT by itself; the share holds up
        // because the other seven inherit it.
        let mut heat = HeatMap::new(SIZE);
        let changed = region(&[VIDEO]);
        let start = Instant::now();
        let mut at = start;
        for change in 0..60u32 {
            at = start + FRAME * change;
            if change % 8 == 7 {
                heat.record(at, &changed, &changed);
            } else {
                heat.record_change(at, &changed);
            }
        }
        assert_eq!(heat.candidates(at), vec![Candidate { rect: VIDEO }]);

        // The verdicts still decide it: the same changes under lossless
        // frames never stream.
        let mut heat = HeatMap::new(SIZE);
        for change in 0..60u32 {
            at = start + FRAME * change;
            if change % 8 == 7 {
                heat.record(at, &changed, &Region::empty(SIZE));
            } else {
                heat.record_change(at, &changed);
            }
        }
        assert!(heat.candidates(at).is_empty());
    }

    #[test]
    fn platform_changes_obey_the_gap_and_the_window() {
        let mut heat = HeatMap::new(SIZE);
        let start = Instant::now();
        // A verdict first, so that inherited change can stream at all.
        let sent = frames(&mut heat, start, 1, VIDEO, true);
        // 15 changes, a pause over the gap, then 15 more: the run is 15
        // long, and 5 more finish it. The cleared run inherits nothing,
        // so the frame that resumes it brings the verdict again.
        let last = platform(&mut heat, sent + FRAME, 15, FRAME, VIDEO);
        let resumed = frames(&mut heat, last + Duration::from_millis(250), 1, VIDEO, true);
        let last = platform(&mut heat, resumed + FRAME, 14, FRAME, VIDEO);
        assert!(heat.candidates(last).is_empty());
        let last = platform(&mut heat, last + FRAME, 5, FRAME, VIDEO);
        assert_eq!(heat.candidates(last).len(), 1);

        // One change every 150 ms: 20 of them take 2.85 s, so at most 14
        // fall within any 2 s.
        let mut heat = HeatMap::new(SIZE);
        let sent = frames(&mut heat, start, 1, VIDEO, true);
        let interval = Duration::from_millis(150);
        let last = platform(&mut heat, sent + FRAME, 40, interval, VIDEO);
        assert!(heat.candidates(last).is_empty());
    }

    #[test]
    fn a_change_and_the_frame_that_sends_it_are_one_entry() {
        let mut heat = HeatMap::new(SIZE);
        let changed = region(&[VIDEO]);
        let at = Instant::now();
        heat.record_change(at, &changed);
        heat.record(at, &changed, &changed);
        let held: Vec<usize> = heat
            .tiles
            .iter()
            .map(VecDeque::len)
            .filter(|&held| held > 0)
            .collect();
        assert_eq!(held, vec![1; changed.tiles().count()]);
        assert!(
            heat.tiles
                .iter()
                .flatten()
                .all(|change| change.photographic)
        );

        // A frame the platform never reported a change for still counts:
        // the display adds damage of its own on the refresh path.
        let mut heat = HeatMap::new(SIZE);
        heat.record(at, &changed, &changed);
        assert!(heat.tiles.iter().flatten().count() > 0);
    }

    #[test]
    fn a_sent_change_counts_once_toward_hotness() {
        // A channel keeping up with the desktop: every change goes out in
        // a frame of its own. Twenty ticks must still be twenty changes.
        let mut heat = HeatMap::new(SIZE);
        let changed = region(&[VIDEO]);
        let start = Instant::now();
        let mut at = start;
        for tick in 0..19u32 {
            at = start + FRAME * tick;
            heat.record_change(at, &changed);
            heat.record(at, &changed, &changed);
        }
        assert!(heat.candidates(at).is_empty(), "19 ticks are not enough");
        at = start + FRAME * 19;
        heat.record_change(at, &changed);
        heat.record(at, &changed, &changed);
        assert_eq!(heat.candidates(at), vec![Candidate { rect: VIDEO }]);
    }

    #[test]
    fn a_cleared_run_carries_no_verdict_forward() {
        // A video, a pause long enough to clear the run, then a terminal
        // scrolling over the same tiles. Eight changes arrive before the
        // first frame of text is sent, as a 250 ms frame interval leaves
        // at 30 Hz; were they to inherit the video's verdict they would
        // be two fifths of the twenty a tile needs, and the text would
        // stream.
        let mut heat = HeatMap::new(SIZE);
        let video = frames(&mut heat, Instant::now(), 30, VIDEO, true);
        let resumed = video + Duration::from_millis(250);
        let last = platform(&mut heat, resumed, 8, FRAME, VIDEO);
        let sent = frames(&mut heat, last + FRAME, 1, VIDEO, false);
        let last = platform(&mut heat, sent + FRAME, 11, FRAME, VIDEO);
        assert!(heat.candidates(last).is_empty());
    }

    #[test]
    fn platform_changes_keep_a_bounded_history() {
        // A change every millisecond, far faster than a display delivers
        // them, for longer than the window.
        let mut heat = HeatMap::new(SIZE);
        let sent = frames(&mut heat, Instant::now(), 1, VIDEO, true);
        let millisecond = Duration::from_millis(1);
        let last = platform(&mut heat, sent + FRAME, 3000, millisecond, VIDEO);
        assert_eq!(MAX_TILE_CHANGES, 120);
        assert!(
            heat.tiles
                .iter()
                .all(|changes| changes.len() <= MAX_TILE_CHANGES)
        );
        // Still hot, and still photographic.
        assert_eq!(heat.candidates(last).len(), 1);
    }

    #[test]
    fn an_area_too_large_to_encode_starts_no_stream() {
        let candidate = |rect| Candidate { rect };
        let huge = Rectangle::new(0, 256, 5120, 256);
        let small = Rectangle::new(0, 0, 256, 256);
        // The largest that fits wins; a larger one is left to the draws.
        assert_eq!(
            choose(&[candidate(huge), candidate(small)], None),
            Choice::Start(small)
        );
        assert_eq!(choose(&[candidate(huge)], None), Choice::Stay);
        // The encoder's largest frame fits, either way round.
        let largest = Rectangle::new(0, 0, 3840, 2160);
        assert_eq!(choose(&[candidate(largest)], None), Choice::Start(largest));
        let portrait = Rectangle::new(0, 0, 2160, 3840);
        assert_eq!(
            choose(&[candidate(portrait)], None),
            Choice::Start(portrait)
        );
        // But a live stream it outgrows still ends.
        let stream = Rectangle::new(0, 256, 1024, 256);
        assert_eq!(choose(&[candidate(huge)], Some(stream)), Choice::End);
    }
}
