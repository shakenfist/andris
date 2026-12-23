//! The PipeWire side: consume a screen-cast stream, read its damage
//! metadata, and measure arrival, coarseness and soundness.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use pipewire::context::ContextRc;
use pipewire::main_loop::MainLoopRc;
use pipewire::properties::properties;
use pipewire::spa::buffer::meta::{MetaCursor, MetaVideoDamage};
use pipewire::spa::buffer::{ChunkFlags, DataType};
use pipewire::spa::param::ParamType;
use pipewire::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pipewire::spa::param::format_utils::parse_format;
use pipewire::spa::param::video::{VideoFormat, VideoInfoRaw};
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::pod::{ChoiceValue, Object, Pod, Property, Value, object, property};
use pipewire::spa::sys as spa_sys;
use pipewire::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, SpaTypes};
use pipewire::stream::{StreamFlags, StreamRc, StreamState};

use crate::geometry::{BufferLayout, Damage, Frame, FrameDiff, Rectangle, Size};

/// How many damage rectangles to negotiate room for.
///
/// Mutter advertises `SPA_META_VideoDamage` as a choice range from its
/// `NUM_DAMAGED_RECTS`, 32, down to 1, and collapses the array to a single
/// whole-frame region when the negotiated slot count cannot hold the
/// rectangles it has. A client that negotiates one slot therefore sees
/// whole-frame damage from every source, including the virtual one, which is
/// indistinguishable from the bug this measures. So ask for all 32, and report
/// what was actually negotiated.
pub const DAMAGE_SLOTS: u32 = 32;

/// The largest cursor bitmap to negotiate room for.
///
/// Mutter asks for 384x384 on its own side; a client that negotiates less
/// would see the metadata arrive with no bitmap rather than a smaller one, so
/// the figure is matched rather than guessed at.
pub const CURSOR_BITMAP_SIDE: u32 = 384;

/// How many painted buffers a cursor run will hold records for before it gives
/// up on an image. Three minutes of a 60 Hz desktop, so `--timeout-seconds`
/// ends every run before this does at any value a person would pass; it bounds
/// the memory the records take and answers nothing.
const PAINTED_CEILING: u64 = 10_000;

/// What to measure.
#[derive(Clone, Copy, Debug)]
pub struct CaptureRequest {
    pub node_id: u32,
    pub frames: usize,
    pub damage_slots: u32,
    /// Negotiate exactly this many buffers instead of the 2..=16 range. One buffer rules out a partial write
    /// into a buffer the compositor is still filling, which is how a non-zero soundness result is checked.
    pub buffers: Option<i32>,
    pub timeout: Duration,
    /// Negotiate `SPA_META_Cursor` and record what arrives on it. Off for the
    /// damage measurement, which hides the cursor instead.
    pub cursor_meta: bool,
}

/// The format the stream settled on.
#[derive(Clone, Copy, Debug)]
pub struct Negotiated {
    pub size: Size,
    pub format: VideoFormat,
    pub bytes_per_pixel: u32,
    pub compared_bytes: u32,
    pub max_framerate: Fraction,
}

impl Negotiated {
    fn frame(&self) -> Frame {
        Frame {
            size: self.size,
            bytes_per_pixel: self.bytes_per_pixel,
            compared_bytes: self.compared_bytes,
        }
    }
}

/// Everything counted over the whole run.
#[derive(Clone, Debug, Default)]
pub struct Tally {
    /// Buffers the server allocated for this stream, counted from
    /// `add_buffer`. A stream that negotiated a format but no buffers sits in
    /// Paused for ever and delivers nothing, so this separates "the
    /// compositor sent no frames" from "there was nowhere to put one".
    pub buffers_allocated: u64,
    pub buffers_dequeued: u64,
    pub buffers_measured: u64,
    pub buffers_corrupted: u64,
    pub buffers_without_data: u64,
    pub buffers_unmappable: u64,
    pub buffers_short: u64,
    pub buffers_with_damage_metadata: u64,
    pub buffers_with_cursor_metadata: u64,
    pub cursor_updates: u64,
    pub cursor_bitmaps: u64,
    pub damage_slots_negotiated: Option<u32>,
    pub comparisons: u64,
    pub diff: FrameDiff,
    pub damage_union_area: u64,
    pub damage_sum_area: u64,
}

/// One measured buffer.
#[derive(Clone, Debug)]
pub struct FrameRecord {
    pub index: u64,
    pub damage_metadata_present: bool,
    pub reported_rectangles: usize,
    /// Reported rectangles identical, slot for slot, to what the previous frame on this buffer reported: the
    /// part of the array that may be a stale tail rather than this frame's damage. None for a buffer's first frame.
    pub rectangles_repeated_from_buffer: Option<usize>,
    pub damage_rectangles: usize,
    pub damage_slots: Option<u32>,
    pub damage_union_area: u64,
    pub damage_sum_area: u64,
    pub coarseness: f64,
    pub rectangles: Vec<Rectangle>,
    pub diff: Option<FrameDiff>,
}

/// One `SPA_META_Cursor` update, as it arrived.
#[derive(Clone, Debug)]
pub struct CursorRecord {
    pub dequeued_index: u64,
    pub id: u32,
    pub flags: u32,
    pub position: (i32, i32),
    pub hotspot: (i32, i32),
    pub bitmap_offset: u32,
    /// Whether the buffer carrying this update had no pixels, which is how a
    /// compositor sends a cursor move on its own.
    pub cursor_only_frame: bool,
    pub bitmap: Option<CursorBitmap>,
}

/// The cursor image inside a cursor update.
#[derive(Clone, Debug)]
pub struct CursorBitmap {
    pub format: String,
    pub width: u32,
    pub height: u32,
    pub stride: i32,
    /// `width` times the bytes a pixel takes, which is the stride a row-packed
    /// image would have.
    pub row_bytes: u64,
    pub data_len: usize,
    /// Which byte of a pixel holds alpha, `None` for a format the spike does
    /// not know the byte order of.
    pub alpha_byte: Option<u32>,
    pub transparent_pixels: u64,
    pub translucent_pixels: u64,
    pub opaque_pixels: u64,
}

/// What a run came to.
pub struct CaptureOutcome {
    pub negotiated: Option<Negotiated>,
    pub tally: Tally,
    pub frames: Vec<FrameRecord>,
    pub cursors: Vec<CursorRecord>,
    pub stream_error: Option<String>,
    pub timed_out: bool,
    pub buffer_types: Vec<String>,
    /// The state the stream was left in. A stream the compositor tore down
    /// reads as unconnected, which with no error and a deadline that passed
    /// says the session went away rather than that nothing changed.
    pub final_state: String,
    /// Every state the stream passed through, in order. A run that never
    /// reached Streaming stopped in negotiation, and which state it stopped in
    /// says where.
    pub state_history: Vec<String>,
}

/// Mutable state the stream callbacks share.
struct Measure {
    request: CaptureRequest,
    negotiated: Option<Negotiated>,
    previous: Vec<u8>,
    current: Vec<u8>,
    have_previous: bool,
    /// What each buffer's damage array held the last time it was measured,
    /// keyed by the address its data block is mapped at. That is the only
    /// identity a buffer has under both negotiated data types: a `MemPtr`
    /// buffer carries no file descriptor of its own, so a key built from one
    /// would put every buffer in the pool under a single entry and compare
    /// each frame against a different buffer's rectangles.
    damage_by_buffer: HashMap<usize, Vec<Rectangle>>,
    tally: Tally,
    frames: Vec<FrameRecord>,
    cursors: Vec<CursorRecord>,
    buffer_types: Vec<String>,
    state_history: Vec<String>,
    failure: Option<anyhow::Error>,
    stream_error: Option<String>,
    timed_out: bool,
}

impl Measure {
    fn new(request: CaptureRequest) -> Self {
        Self {
            request,
            negotiated: None,
            previous: Vec::new(),
            current: Vec::new(),
            have_previous: false,
            damage_by_buffer: HashMap::new(),
            tally: Tally::default(),
            frames: Vec::new(),
            cursors: Vec::new(),
            buffer_types: Vec::new(),
            state_history: Vec::new(),
            failure: None,
            stream_error: None,
            timed_out: false,
        }
    }

    fn done(&self) -> bool {
        if self.failure.is_some() || self.stream_error.is_some() {
            return true;
        }
        if self.request.cursor_meta {
            // A cursor image arrives only when the shape changes, which needs a
            // pointer that moves, which repaints: counting painted buffers here
            // would end the run before the question can be answered. Cursor
            // images are the only count that completes it, and the deadline is
            // what ends a run that gets none. PAINTED_CEILING is a bound on the
            // records held in memory, not an answer.
            return self.tally.cursor_bitmaps as usize >= self.request.frames
                || self.tally.buffers_measured >= PAINTED_CEILING;
        }
        self.tally.buffers_measured as usize >= self.request.frames
    }

    /// Count a cursor update and keep it, returning where it was kept.
    ///
    /// Every counted arrival is in `cursors`, which is what lets the report's
    /// per-update rows be read as the whole of what arrived; `on_process` calls
    /// this before it looks at the pixels so that no path which gives up on them
    /// can count an arrival it then drops, and `check_cursor_records` holds the
    /// run to that.
    fn record_cursor(&mut self, mut update: CursorRecord) -> usize {
        self.tally.buffers_with_cursor_metadata += 1;
        update.dequeued_index = self.tally.buffers_dequeued.saturating_sub(1);
        if update.id != 0 {
            self.tally.cursor_updates += 1;
        }
        if update.bitmap.is_some() {
            self.tally.cursor_bitmaps += 1;
        }
        self.cursors.push(update);
        self.cursors.len() - 1
    }

    /// Fail a run whose cursor arrivals and cursor records disagree.
    ///
    /// An arrival counted but not kept is a number with no row behind it, and
    /// the cursor findings are read off the rows. Every path that gives up on a
    /// buffer's pixels runs after `record_cursor`, so this cannot fail without
    /// one of them having been moved in front of it -- a wrong number being
    /// worth a failed run rather than a quiet publication.
    fn check_cursor_records(&self) -> Result<()> {
        ensure!(
            self.tally.buffers_with_cursor_metadata as usize == self.cursors.len(),
            "{} cursor updates were counted on arrival but {} kept",
            self.tally.buffers_with_cursor_metadata,
            self.cursors.len()
        );
        Ok(())
    }

    /// Count a buffer that carried nothing to measure, and clear the
    /// baseline. A skipped buffer may still have changed the screen, so
    /// comparing the next frame against the one before it would pin the
    /// skipped frame's changes on damage that never described them. This is
    /// the only place the baseline is cleared once a format is negotiated, so
    /// no skip can forget to.
    fn skip(&mut self, reason: Skipped) {
        match reason {
            Skipped::WithoutData => self.tally.buffers_without_data += 1,
            Skipped::CursorOnly => self.tally.buffers_corrupted += 1,
            Skipped::Short => self.tally.buffers_short += 1,
        }
        self.have_previous = false;
    }

    fn note_buffer_type(&mut self, data_type: DataType) {
        let name = format!("{data_type:?}");
        if !self.buffer_types.contains(&name) {
            self.buffer_types.push(name);
        }
    }
}

/// Read `request.frames` buffers off the node the portal named, over the
/// PipeWire socket it handed back.
pub fn capture(pipewire_fd: OwnedFd, request: CaptureRequest) -> Result<CaptureOutcome> {
    ensure!(
        request.frames > 0,
        "there is nothing to measure in 0 frames"
    );
    ensure!(
        request.damage_slots > 0,
        "a stream with no damage slots can report no damage"
    );

    pipewire::init();

    let main_loop = MainLoopRc::new(None).context("creating a PipeWire main loop")?;
    let context = ContextRc::new(&main_loop, None).context("creating a PipeWire context")?;
    let core = context
        .connect_fd_rc(pipewire_fd, None)
        .context("connecting to the PipeWire socket the portal opened")?;
    let stream = StreamRc::new(
        core,
        "wayland-spike",
        properties! {
            *pipewire::keys::MEDIA_TYPE => "Video",
            *pipewire::keys::MEDIA_CATEGORY => "Capture",
            *pipewire::keys::MEDIA_ROLE => "Screen",
        },
    )
    .context("creating a PipeWire stream")?;

    let measure = Rc::new(RefCell::new(Measure::new(request)));

    let quit = main_loop.clone();
    let state_measure = measure.clone();
    let quit_on_param = main_loop.clone();
    let param_measure = measure.clone();
    let quit_on_process = main_loop.clone();
    let process_measure = measure.clone();
    let buffer_measure = measure.clone();

    let _listener = stream
        .add_local_listener::<()>()
        .state_changed(move |_stream, _, _old, new| {
            let mut state = state_measure.borrow_mut();
            state.state_history.push(format!("{new:?}"));
            if let StreamState::Error(error) = &new {
                state.stream_error = Some(error.clone());
                drop(state);
                quit.quit();
            }
        })
        .add_buffer(move |_stream, _, _buffer| {
            buffer_measure.borrow_mut().tally.buffers_allocated += 1;
        })
        .param_changed(move |stream, _, id, param| {
            if let Err(error) = on_param_changed(stream, id, param, &param_measure, request) {
                param_measure.borrow_mut().failure = Some(error);
                quit_on_param.quit();
            }
        })
        .process(move |stream, _| {
            if let Err(error) = on_process(stream, &process_measure) {
                process_measure.borrow_mut().failure = Some(error);
            }
            if process_measure.borrow().done() {
                quit_on_process.quit();
            }
        })
        .register()
        .context("registering the PipeWire stream listener")?;

    let format = enum_format_pod()?;
    let format = Pod::from_bytes(&format).ok_or_else(|| anyhow!("built a malformed format pod"))?;
    stream
        .connect(
            Direction::Input,
            Some(request.node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut [format],
        )
        .with_context(|| format!("connecting to PipeWire node {}", request.node_id))?;

    // Connecting without StreamFlags::INACTIVE is supposed to leave the stream
    // active, but saying so costs nothing and a stream that never leaves
    // Paused delivers no buffers at all.
    stream
        .set_active(true)
        .map_err(|error| anyhow!("activating the stream: {error}"))?;

    // One deadline for the whole run: a session that shares a still desktop
    // may legitimately send nothing, and that is a result rather than a hang.
    let deadline_measure = measure.clone();
    let deadline_quit = main_loop.clone();
    let deadline = main_loop.loop_().add_timer(move |_| {
        deadline_measure.borrow_mut().timed_out = true;
        deadline_quit.quit();
    });
    deadline
        .update_timer(Some(request.timeout), None)
        .into_result()
        .map_err(|error| anyhow!("arming the capture deadline: {error}"))?;

    main_loop.run();
    let final_state = format!("{:?}", stream.state());
    let _ = stream.disconnect();

    let mut state = measure.borrow_mut();
    if let Some(failure) = state.failure.take() {
        return Err(failure);
    }
    state.check_cursor_records()?;
    Ok(CaptureOutcome {
        negotiated: state.negotiated,
        tally: std::mem::take(&mut state.tally),
        frames: std::mem::take(&mut state.frames),
        cursors: std::mem::take(&mut state.cursors),
        stream_error: state.stream_error.take(),
        timed_out: state.timed_out,
        buffer_types: std::mem::take(&mut state.buffer_types),
        final_state,
        state_history: std::mem::take(&mut state.state_history),
    })
}

/// The formats the spike can read. All four are four bytes a pixel; the two
/// whose fourth byte is padding rather than alpha have it excluded from the
/// comparison, because a compositor need not define it.
fn pixel_layout(format: VideoFormat) -> Option<(u32, u32)> {
    match format {
        VideoFormat::BGRx | VideoFormat::RGBx => Some((4, 3)),
        VideoFormat::BGRA | VideoFormat::RGBA => Some((4, 4)),
        _ => None,
    }
}

/// What the stream asks the compositor for.
fn enum_format_pod() -> Result<Vec<u8>> {
    let object = object! {
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        property!(FormatProperties::MediaType, Id, MediaType::Video),
        property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::RGBx,
            VideoFormat::BGRA,
            VideoFormat::RGBA,
        ),
        property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            pipewire::spa::utils::Rectangle {
                width: 1920,
                height: 1080
            },
            pipewire::spa::utils::Rectangle {
                width: 1,
                height: 1
            },
            pipewire::spa::utils::Rectangle {
                width: 8192,
                height: 8192
            }
        ),
        property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 60, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: 1000,
                denom: 1
            }
        ),
    };
    serialize(&Value::Object(object))
}

/// Room for `slots` damage rectangles, asked for as a range so that a
/// compositor offering fewer narrows the negotiation rather than failing it.
fn damage_meta_pod(slots: u32) -> Result<Vec<u8>> {
    let one = i32::try_from(std::mem::size_of::<spa_sys::spa_meta_region>())
        .context("the size of a spa_meta_region does not fit in an i32")?;
    let all = one
        .checked_mul(i32::try_from(slots).context("the damage slot count does not fit in an i32")?)
        .context("room for that many damage rectangles does not fit in an i32")?;
    let object = Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(
                spa_sys::SPA_PARAM_META_type,
                Value::Id(Id(spa_sys::SPA_META_VideoDamage)),
            ),
            Property::new(
                spa_sys::SPA_PARAM_META_size,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: all,
                        min: one,
                        max: all,
                    },
                ))),
            ),
        ],
    };
    serialize(&Value::Object(object))
}

/// Room for a cursor update and an image of up to `side` by `side` pixels,
/// asked for as a range so that a compositor offering a smaller image narrows
/// the negotiation rather than failing it.
///
/// The minimum is the two structures with no pixels behind them, which is what
/// a cursor update that only moves the pointer needs.
fn cursor_meta_pod(side: u32) -> Result<Vec<u8>> {
    let header = std::mem::size_of::<spa_sys::spa_meta_cursor>()
        .checked_add(std::mem::size_of::<spa_sys::spa_meta_bitmap>())
        .context("the cursor metadata header does not fit in a usize")?;
    let header =
        i32::try_from(header).context("the cursor metadata header does not fit in an i32")?;
    let pixels = i32::try_from(side)
        .ok()
        .and_then(|side| side.checked_mul(side))
        .and_then(|area| area.checked_mul(4))
        .context("room for that cursor image does not fit in an i32")?;
    let all = header
        .checked_add(pixels)
        .context("room for that cursor image does not fit in an i32")?;
    let object = Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(
                spa_sys::SPA_PARAM_META_type,
                Value::Id(Id(spa_sys::SPA_META_Cursor)),
            ),
            Property::new(
                spa_sys::SPA_PARAM_META_size,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: all,
                        min: header,
                        max: all,
                    },
                ))),
            ),
        ],
    };
    serialize(&Value::Object(object))
}

fn header_meta_pod() -> Result<Vec<u8>> {
    let size = i32::try_from(std::mem::size_of::<spa_sys::spa_meta_header>())
        .context("the size of a spa_meta_header does not fit in an i32")?;
    let object = Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(
                spa_sys::SPA_PARAM_META_type,
                Value::Id(Id(spa_sys::SPA_META_Header)),
            ),
            Property::new(spa_sys::SPA_PARAM_META_size, Value::Int(size)),
        ],
    };
    serialize(&Value::Object(object))
}

/// Buffers the CPU can read. A DMA-BUF cannot be read without importing it
/// into a GL context, so asking for memory-backed buffers turns what would be
/// an unreadable buffer into a negotiation failure that says so.
///
/// One block, said explicitly. Mutter offers two buffer parameters: the first
/// carries three blocks and demands `SPA_META_SyncTimeline`, which a client
/// that does not wait on timeline file descriptors must not accept, because
/// it would read pixels the GPU has not finished writing; the second is the
/// plain single-block fallback. Naming one block is true of what this reads
/// and leaves only the fallback to agree on.
fn buffers_pod(fixed: Option<i32>) -> Result<Vec<u8>> {
    let memory = (1 << spa_sys::SPA_DATA_MemFd) | (1 << spa_sys::SPA_DATA_MemPtr);
    let object = Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property::new(spa_sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
            Property::new(
                spa_sys::SPA_PARAM_BUFFERS_buffers,
                match fixed {
                    Some(count) => Value::Int(count),
                    None => Value::Choice(ChoiceValue::Int(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Range {
                            default: 4,
                            min: 2,
                            max: 16,
                        },
                    ))),
                },
            ),
            Property::new(
                spa_sys::SPA_PARAM_BUFFERS_dataType,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: memory,
                        flags: vec![memory],
                    },
                ))),
            ),
        ],
    };
    serialize(&Value::Object(object))
}

fn serialize(value: &Value) -> Result<Vec<u8>> {
    let (cursor, _) = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), value)
        .map_err(|error| anyhow!("serialising a pod: {error}"))?;
    Ok(cursor.into_inner())
}

/// Reply to the format the compositor chose with the buffers and metadata the
/// measurement needs.
fn on_param_changed(
    stream: &pipewire::stream::Stream,
    id: u32,
    param: Option<&Pod>,
    measure: &Rc<RefCell<Measure>>,
    request: CaptureRequest,
) -> Result<()> {
    let Some(param) = param else {
        return Ok(());
    };
    if id != ParamType::Format.as_raw() {
        return Ok(());
    }
    let (media_type, media_subtype) = parse_format(param).context("parsing the chosen format")?;
    if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
        bail!("the compositor chose {media_type:?}/{media_subtype:?}, which is not raw video");
    }

    let mut info = VideoInfoRaw::new();
    info.parse(param)
        .map_err(|error| anyhow!("parsing the chosen raw video format: {error}"))?;
    let format = info.format();
    let (bytes_per_pixel, compared_bytes) = pixel_layout(format).ok_or_else(|| {
        anyhow!("the compositor chose {format:?}, which the spike cannot read pixel by pixel")
    })?;
    let size = Size::new(info.size().width, info.size().height);
    ensure!(
        size.width > 0 && size.height > 0,
        "the compositor chose a {}x{} stream",
        size.width,
        size.height
    );

    let negotiated = Negotiated {
        size,
        format,
        bytes_per_pixel,
        compared_bytes,
        max_framerate: info.max_framerate(),
    };
    {
        let mut measure = measure.borrow_mut();
        let bytes = negotiated.frame().byte_len();
        measure.previous = vec![0; bytes];
        measure.current = vec![0; bytes];
        measure.have_previous = false;
        measure.negotiated = Some(negotiated);
    }

    let buffers = buffers_pod(request.buffers)?;
    let header = header_meta_pod()?;
    let damage = damage_meta_pod(request.damage_slots)?;
    let cursor = cursor_meta_pod(CURSOR_BITMAP_SIDE)?;
    let mut params = vec![
        Pod::from_bytes(&buffers).ok_or_else(|| anyhow!("built a malformed buffers pod"))?,
        Pod::from_bytes(&header).ok_or_else(|| anyhow!("built a malformed header meta pod"))?,
        Pod::from_bytes(&damage).ok_or_else(|| anyhow!("built a malformed damage meta pod"))?,
    ];
    if request.cursor_meta {
        params.push(
            Pod::from_bytes(&cursor).ok_or_else(|| anyhow!("built a malformed cursor meta pod"))?,
        );
    }
    stream
        .update_params(&mut params)
        .context("asking the stream for buffers and damage metadata")?;
    Ok(())
}

/// Which byte of a four-byte pixel holds alpha, for the cursor formats whose
/// byte order the spike knows. `None` means the alpha of that image cannot be
/// read, not that the image has none.
fn alpha_byte(format: VideoFormat) -> Option<u32> {
    match format {
        VideoFormat::BGRA | VideoFormat::RGBA => Some(3),
        VideoFormat::ARGB | VideoFormat::ABGR => Some(0),
        _ => None,
    }
}

/// Read a cursor update off a buffer, if it carries one.
///
/// An id of zero means "no new cursor data" in SPA's contract, so such an
/// update is counted as metadata that arrived and nothing more.
fn read_cursor(cursor: &MetaCursor) -> CursorRecord {
    let bitmap = cursor.bitmap().and_then(|bitmap| {
        let data = bitmap.bitmap_data()?;
        let size = bitmap.size();
        let format = bitmap.format();
        // A stride that does not convert, or is shorter than a row, means the
        // alpha cannot be read, which is not the same as fully transparent.
        let stride = usize::try_from(bitmap.stride())
            .ok()
            .filter(|stride| *stride as u64 >= u64::from(size.width) * 4);
        // Likewise a bitmap shorter than its own geometry: the missing pixels
        // are unknown, not transparent.
        let complete = stride.is_some_and(|stride| {
            data.len() as u64 >= (size.height as u64).saturating_mul(stride as u64)
        });
        let alpha = alpha_byte(format).filter(|_| complete);
        let stride = stride.unwrap_or(0);
        let mut transparent = 0;
        let mut translucent = 0;
        let mut opaque = 0;
        if let Some(alpha) = alpha {
            for row in 0..size.height as usize {
                let start = row.saturating_mul(stride);
                for column in 0..size.width as usize {
                    let at = start + column * 4 + alpha as usize;
                    match data.get(at) {
                        Some(0) => transparent += 1,
                        Some(255) => opaque += 1,
                        Some(_) => translucent += 1,
                        None => {}
                    }
                }
            }
        }
        Some(CursorBitmap {
            format: format!("{format:?}"),
            width: size.width,
            height: size.height,
            stride: bitmap.stride(),
            row_bytes: u64::from(size.width) * 4,
            data_len: data.len(),
            alpha_byte: alpha,
            transparent_pixels: transparent,
            translucent_pixels: translucent,
            opaque_pixels: opaque,
        })
    });
    CursorRecord {
        dequeued_index: 0,
        id: cursor.id(),
        flags: cursor.flags(),
        position: (cursor.position().x, cursor.position().y),
        hotspot: (cursor.hotspot().x, cursor.hotspot().y),
        bitmap_offset: cursor.bitmap_offset(),
        cursor_only_frame: false,
        bitmap,
    }
}

/// Why a dequeued buffer carried nothing to measure. Each variant names both
/// a tally and the fact that the baseline has to be cleared; `Measure::skip`
/// is what joins the two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Skipped {
    /// No data block at all.
    WithoutData,
    /// A chunk with no pixels of its own: Mutter's cursor-only frame.
    CursorOnly,
    /// Fewer bytes written than the negotiated frame needs.
    Short,
}

/// Whether a dequeued buffer can be measured, and why not when it cannot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Usable {
    /// The chunk holds a whole frame, written at this stride.
    Yes {
        stride: usize,
    },
    No(Skipped),
    /// The chunk reports a stride that is not a byte count, so no frame size
    /// can be derived from it. A broken producer rather than a frame to skip,
    /// so the run fails on it.
    UnreadableStride,
}

/// The facts about a buffer's data block that decide whether it can be
/// measured, lifted out of PipeWire's types so the decision can be tested.
#[derive(Clone, Copy, Debug)]
struct ChunkFacts {
    /// Bytes of the mapping the producer says it wrote.
    size: u64,
    /// Bytes from the start of one row to the start of the next.
    stride: i32,
    corrupted: bool,
}

/// Decide whether a buffer carries a frame to measure.
///
/// Pure, because this is the decision the soundness number rests on and the
/// one a live stream cannot be made to rehearse: a baseline wrongly kept
/// across a skipped frame invents a soundness failure, and one wrongly
/// cleared drops comparisons silently.
fn usable(chunk: Option<ChunkFacts>, frame: Frame) -> Usable {
    let Some(chunk) = chunk else {
        return Usable::No(Skipped::WithoutData);
    };
    // Mutter marks a cursor-only frame with chunk size 0 and the corrupted
    // flag, leaving the damage array holding whatever the previous frame on
    // this buffer wrote, and PipeWire sets the same flag on data it truncated
    // or dropped. Asked before the stride, which such a chunk need not carry.
    if chunk.corrupted || chunk.size == 0 {
        return Usable::No(Skipped::CursorOnly);
    }
    let Ok(stride) = usize::try_from(chunk.stride) else {
        return Usable::UnreadableStride;
    };
    // A chunk too short for the negotiated frame would leave the tail of the
    // framebuffer holding whatever was there before, and a difference in
    // bytes nobody wrote reads as a changed tile -- the direction that
    // invents a soundness failure rather than hiding one.
    if chunk.size < u64::try_from(frame.strided_byte_len(stride)).unwrap_or(u64::MAX) {
        return Usable::No(Skipped::Short);
    }
    Usable::Yes { stride }
}

/// Measure one buffer.
fn on_process(stream: &pipewire::stream::Stream, measure: &Rc<RefCell<Measure>>) -> Result<()> {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return Ok(());
    };
    let mut state = measure.borrow_mut();
    let state = &mut *state;
    state.tally.buffers_dequeued += 1;
    let Some(negotiated) = state.negotiated else {
        bail!("a buffer arrived before the stream had a format");
    };

    // The damage array first, while the buffer is only borrowed. The iterator
    // stops at the first entry with a zero side, which is SPA's end marker;
    // Mutter writes the rectangles it has and leaves whatever an earlier frame
    // put in the slots behind them, so this can over-report. That inflates the
    // coarseness ratio and can also hide an omitted region inside a stale
    // rectangle, biasing soundness toward zero; each frame records how many of
    // its rectangles repeat the buffer's previous frame so the exposure shows.
    let mut rectangles = Vec::new();
    let mut slots = None;
    let damage_present = match buffer.find_meta::<MetaVideoDamage>() {
        Some(damage) => {
            let region =
                u32::try_from(std::mem::size_of::<spa_sys::spa_meta_region>()).unwrap_or(u32::MAX);
            slots = Some(damage.as_raw().size / region.max(1));
            for reported in damage.iter() {
                let position = reported.position();
                let size = reported.size();
                rectangles.push(Rectangle::new(
                    i64::from(position.x),
                    i64::from(position.y),
                    i64::from(size.width),
                    i64::from(size.height),
                ));
            }
            true
        }
        None => false,
    };

    // Read and recorded while the buffer is only borrowed, as the damage array
    // was, and before anything below can return: a cursor update rides on a
    // buffer with no pixels of its own, so the paths that give up on the pixels
    // are where an update is most likely to be. Everything but
    // `cursor_only_frame` is known here; that one needs the chunk, so the stored
    // record is amended once the verdict is in.
    let cursor_index = if state.request.cursor_meta {
        buffer
            .find_meta::<MetaCursor>()
            .map(read_cursor)
            .map(|update| state.record_cursor(update))
    } else {
        None
    };

    let datas = buffer.datas_mut();
    let Some(data) = datas.first_mut() else {
        // No data block is no pixels, which is what a zero-size chunk reports
        // further down.
        if let Some(index) = cursor_index {
            state.cursors[index].cursor_only_frame = true;
        }
        state.skip(Skipped::WithoutData);
        return Ok(());
    };
    let data_type = data.type_();
    if data_type == DataType::DmaBuf {
        state.note_buffer_type(data_type);
        state.tally.buffers_unmappable += 1;
        bail!(
            "the compositor sent a DMA-BUF buffer, which cannot be read without a GL context. \
             The stream asked for memory-backed buffers, so this should not have been negotiated."
        );
    }
    // The address the block is mapped at, which is what identifies this buffer
    // among the pool for the stale-tail comparison below. A null pointer is no
    // identity, and such a buffer reports no comparison rather than a wrong one.
    let buffer_key =
        std::ptr::NonNull::new(data.as_raw().data).map(|block| block.as_ptr() as usize);
    let chunk = data.chunk();
    let chunk_offset = chunk.offset();
    let facts = ChunkFacts {
        size: u64::from(chunk.size()),
        stride: chunk.stride(),
        corrupted: chunk.flags().contains(ChunkFlags::CORRUPTED),
    };
    let verdict = usable(Some(facts), negotiated.frame());

    if let Some(index) = cursor_index {
        state.cursors[index].cursor_only_frame = verdict == Usable::No(Skipped::CursorOnly);
    }

    let stride = match verdict {
        Usable::No(reason) => {
            state.skip(reason);
            return Ok(());
        }
        Usable::UnreadableStride => {
            let reported = facts.stride;
            return Err(anyhow!("the buffer reports a stride of {reported} bytes"));
        }
        Usable::Yes { stride } => stride,
    };
    let Some(pixels) = data.data() else {
        state.note_buffer_type(data_type);
        state.tally.buffers_unmappable += 1;
        bail!("a {data_type:?} buffer arrived with no mapped memory");
    };
    let layout = BufferLayout {
        offset: usize::try_from(chunk_offset).unwrap_or(usize::MAX),
        stride,
        size: negotiated.size,
        bytes_per_pixel: negotiated.bytes_per_pixel,
    };
    crate::geometry::copy_rows(pixels, layout, &mut state.current)
        .context("copying a frame out of its PipeWire buffer")?;
    state.note_buffer_type(data_type);

    if damage_present {
        state.tally.buffers_with_damage_metadata += 1;
    }
    if slots.is_some() && state.tally.damage_slots_negotiated.is_none() {
        state.tally.damage_slots_negotiated = slots;
    }

    // A buffer that carried no damage metadata can only be read as "the
    // compositor reported nothing, so assume everything changed". Counted in
    // arrival separately, so the two are never confused.
    let damage = if damage_present {
        Damage::reported(negotiated.size, &rectangles)
    } else {
        Damage::whole_frame(negotiated.size)
    };
    let union_area = damage.union_area();
    let sum_area = damage.sum_area();
    let screen_area = negotiated.size.area().max(1);

    let diff = if state.have_previous {
        Some(
            crate::geometry::compare(&state.previous, &state.current, negotiated.frame(), &damage)
                .context("comparing a frame against its predecessor")?,
        )
    } else {
        None
    };

    let repeated = buffer_key.and_then(|key| {
        state.damage_by_buffer.get(&key).map(|earlier| {
            rectangles
                .iter()
                .zip(earlier)
                .filter(|(now, before)| now == before)
                .count()
        })
    });
    if let Some(key) = buffer_key {
        state.damage_by_buffer.insert(key, rectangles.clone());
    }

    let index = state.tally.buffers_measured;
    state.frames.push(FrameRecord {
        index,
        damage_metadata_present: damage_present,
        reported_rectangles: rectangles.len(),
        rectangles_repeated_from_buffer: repeated,
        damage_rectangles: damage.rectangles().len(),
        damage_slots: slots,
        damage_union_area: union_area,
        damage_sum_area: sum_area,
        coarseness: union_area as f64 / screen_area as f64,
        rectangles: damage.rectangles().to_vec(),
        diff,
    });
    state.tally.buffers_measured += 1;
    state.tally.damage_union_area += union_area;
    state.tally.damage_sum_area += sum_area;
    if let Some(diff) = diff {
        state.tally.comparisons += 1;
        state.tally.diff.changed_tiles += diff.changed_tiles;
        state.tally.diff.changed_tiles_outside_damage += diff.changed_tiles_outside_damage;
        state.tally.diff.changed_tiles_partly_covered += diff.changed_tiles_partly_covered;
        state.tally.diff.changed_pixels += diff.changed_pixels;
        state.tally.diff.changed_pixels_outside_damage += diff.changed_pixels_outside_damage;
    }

    std::mem::swap(&mut state.previous, &mut state.current);
    state.have_previous = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4 bytes a pixel, 10 rows of 8 pixels, padded to 40 bytes a row: a
    /// stride wider than the picture, which is what makes the last row's
    /// padding a question.
    fn frame() -> Frame {
        Frame {
            size: Size::new(8, 10),
            bytes_per_pixel: 4,
            compared_bytes: 3,
        }
    }

    fn chunk(size: u64, stride: i32, corrupted: bool) -> Option<ChunkFacts> {
        Some(ChunkFacts {
            size,
            stride,
            corrupted,
        })
    }

    #[test]
    fn a_whole_frame_is_measured_and_a_byte_short_is_not() {
        let whole = frame().strided_byte_len(40) as u64;
        assert_eq!(whole, 9 * 40 + 32);
        assert_eq!(
            usable(chunk(whole, 40, false), frame()),
            Usable::Yes { stride: 40 }
        );
        assert_eq!(
            usable(chunk(whole - 1, 40, false), frame()),
            Usable::No(Skipped::Short)
        );
        // The padding after the final row is not the picture, so a chunk that
        // stops at the last pixel is whole and one that stops a row early is
        // not: the boundary sits between those two.
        assert_eq!(
            usable(chunk(10 * 40, 40, false), frame()),
            Usable::Yes { stride: 40 }
        );
        assert_eq!(
            usable(chunk(9 * 40, 40, false), frame()),
            Usable::No(Skipped::Short)
        );
    }

    #[test]
    fn a_corrupted_or_empty_chunk_is_cursor_only_however_big_it_is() {
        let whole = frame().strided_byte_len(40) as u64;
        assert_eq!(
            usable(chunk(whole, 40, true), frame()),
            Usable::No(Skipped::CursorOnly)
        );
        assert_eq!(
            usable(chunk(0, 40, false), frame()),
            Usable::No(Skipped::CursorOnly)
        );
        // A cursor-only chunk need not carry a usable stride, so the flag is
        // read before the stride and not after it.
        assert_eq!(
            usable(chunk(0, -1, false), frame()),
            Usable::No(Skipped::CursorOnly)
        );
    }

    #[test]
    fn a_buffer_with_no_data_block_is_skipped() {
        assert_eq!(usable(None, frame()), Usable::No(Skipped::WithoutData));
    }

    #[test]
    fn a_stride_that_is_not_a_byte_count_fails_the_run() {
        assert_eq!(
            usable(chunk(4096, -40, false), frame()),
            Usable::UnreadableStride
        );
    }

    #[test]
    fn every_skip_counts_its_buffer_and_clears_the_baseline() {
        for reason in [Skipped::WithoutData, Skipped::CursorOnly, Skipped::Short] {
            let mut state = Measure::new(CaptureRequest {
                node_id: 0,
                frames: 1,
                damage_slots: 1,
                buffers: None,
                timeout: Duration::from_secs(1),
                cursor_meta: false,
            });
            state.have_previous = true;
            state.skip(reason);
            assert!(!state.have_previous, "{reason:?} kept the baseline");
            let tally = &state.tally;
            let counted = match reason {
                Skipped::WithoutData => tally.buffers_without_data,
                Skipped::CursorOnly => tally.buffers_corrupted,
                Skipped::Short => tally.buffers_short,
            };
            assert_eq!(counted, 1, "{reason:?} was not counted");
            assert_eq!(
                tally.buffers_without_data + tally.buffers_corrupted + tally.buffers_short,
                1,
                "{reason:?} counted a buffer that was not skipped for that reason"
            );
            assert_eq!(tally.buffers_measured, 0, "{reason:?} measured a buffer");
        }
    }

    fn request(frames: usize, cursor_meta: bool) -> CaptureRequest {
        CaptureRequest {
            node_id: 0,
            frames,
            damage_slots: 1,
            buffers: None,
            timeout: Duration::from_secs(1),
            cursor_meta,
        }
    }

    fn update(id: u32, bitmap: bool) -> CursorRecord {
        CursorRecord {
            dequeued_index: 0,
            id,
            flags: 0,
            position: (0, 0),
            hotspot: (0, 0),
            bitmap_offset: 0,
            cursor_only_frame: false,
            bitmap: bitmap.then(|| CursorBitmap {
                format: "Bgra".to_string(),
                width: 1,
                height: 1,
                stride: 4,
                row_bytes: 4,
                data_len: 4,
                alpha_byte: Some(3),
                transparent_pixels: 0,
                translucent_pixels: 0,
                opaque_pixels: 1,
            }),
        }
    }

    #[test]
    fn a_counted_cursor_arrival_is_a_kept_cursor_arrival() {
        let mut state = Measure::new(request(3, true));
        // What the no-data-block path does: the buffer is skipped for having no
        // pixels after the update on it has been recorded, which is the one
        // ordering the arrival count and the rows agree under.
        state.tally.buffers_dequeued = 1;
        let index = state.record_cursor(update(7, true));
        state.skip(Skipped::WithoutData);
        state.cursors[index].cursor_only_frame = true;

        assert_eq!(state.tally.buffers_with_cursor_metadata, 1);
        assert_eq!(state.tally.cursor_updates, 1);
        assert_eq!(state.tally.cursor_bitmaps, 1);
        assert_eq!(
            state.tally.buffers_with_cursor_metadata as usize,
            state.cursors.len(),
            "an arrival was counted with no row behind it"
        );
        assert_eq!(state.cursors[index].dequeued_index, 0);
        assert!(state.cursors[index].cursor_only_frame);
        state
            .check_cursor_records()
            .expect("a recorded arrival to account for itself");
    }

    #[test]
    fn an_arrival_counted_without_a_record_fails_the_run() {
        let mut state = Measure::new(request(3, true));
        // What moving `record_cursor` behind an early return would leave: a
        // tally with no row behind it, which the report would publish as an
        // arrival nobody can look at.
        state.tally.buffers_with_cursor_metadata = 1;
        let error = state
            .check_cursor_records()
            .expect_err("a counted arrival with no record to be refused");
        assert!(
            error.to_string().contains("1 cursor updates were counted"),
            "the failure did not name the disagreement: {error}"
        );
    }

    #[test]
    fn an_empty_cursor_update_is_kept_without_being_counted_as_one() {
        let mut state = Measure::new(request(3, true));
        state.record_cursor(update(0, false));
        // Id zero is SPA's "no new cursor data", so it is an arrival and not an
        // update, and it still has to have a row.
        assert_eq!(state.tally.buffers_with_cursor_metadata, 1);
        assert_eq!(state.tally.cursor_updates, 0);
        assert_eq!(state.tally.cursor_bitmaps, 0);
        assert_eq!(state.cursors.len(), 1);
    }

    #[test]
    fn a_damage_run_finishes_on_measured_frames() {
        let mut state = Measure::new(request(3, false));
        state.tally.buffers_measured = 2;
        assert!(!state.done());
        state.tally.buffers_measured = 3;
        assert!(state.done());
    }

    #[test]
    fn a_cursor_run_finishes_on_images_and_not_on_painted_frames() {
        let mut state = Measure::new(request(3, true));
        // The condition the cursor question needs: a desktop repainting,
        // because that is what moving the pointer does. Painted frames past
        // `frames` must not end the run.
        state.tally.buffers_measured = 300;
        assert!(!state.done(), "painted frames ended a cursor run");
        state.tally.cursor_bitmaps = 2;
        assert!(!state.done(), "too few images ended a cursor run");
        state.tally.cursor_bitmaps = 3;
        assert!(state.done(), "three images did not end a cursor run");
    }

    #[test]
    fn a_cursor_run_stops_holding_records_at_the_ceiling() {
        let mut state = Measure::new(request(3, true));
        state.tally.buffers_measured = PAINTED_CEILING - 1;
        assert!(!state.done());
        state.tally.buffers_measured = PAINTED_CEILING;
        assert!(state.done(), "the record ceiling did not end the run");
    }

    #[test]
    fn the_buffers_pod_asks_for_one_memory_backed_block() {
        let bytes = buffers_pod(None).expect("a buffers pod");
        let value = pipewire::spa::pod::deserialize::PodDeserializer::deserialize_any_from(&bytes)
            .expect("a parsable pod")
            .1;
        let Value::Object(object) = value else {
            panic!("the buffers pod is not an object");
        };
        let blocks = object
            .properties
            .iter()
            .find(|property| property.key == spa_sys::SPA_PARAM_BUFFERS_blocks)
            .expect("a blocks property");
        assert_eq!(blocks.value, Value::Int(1));
        let data_type = object
            .properties
            .iter()
            .find(|property| property.key == spa_sys::SPA_PARAM_BUFFERS_dataType)
            .expect("a dataType property");
        let Value::Choice(ChoiceValue::Int(Choice(_, ChoiceEnum::Flags { default, .. }))) =
            &data_type.value
        else {
            panic!("dataType is not a flags choice");
        };
        assert_eq!(
            *default,
            (1 << spa_sys::SPA_DATA_MemFd) | (1 << spa_sys::SPA_DATA_MemPtr)
        );
    }

    #[test]
    fn a_fixed_buffer_count_replaces_the_range() {
        let bytes = buffers_pod(Some(1)).expect("a buffers pod");
        let value = pipewire::spa::pod::deserialize::PodDeserializer::deserialize_any_from(&bytes)
            .expect("a parsable pod")
            .1;
        let Value::Object(object) = value else {
            panic!("the buffers pod is not an object");
        };
        let buffers = object
            .properties
            .iter()
            .find(|property| property.key == spa_sys::SPA_PARAM_BUFFERS_buffers)
            .expect("a buffers property");
        assert_eq!(buffers.value, Value::Int(1));
    }

    #[test]
    fn every_pod_the_stream_sends_is_well_formed() {
        for (what, bytes) in [
            ("format", enum_format_pod().expect("a format pod")),
            ("buffers", buffers_pod(None).expect("a buffers pod")),
            ("header meta", header_meta_pod().expect("a header meta pod")),
            (
                "damage meta",
                damage_meta_pod(DAMAGE_SLOTS).expect("a damage meta pod"),
            ),
            (
                "cursor meta",
                cursor_meta_pod(CURSOR_BITMAP_SIDE).expect("a cursor meta pod"),
            ),
        ] {
            assert!(Pod::from_bytes(&bytes).is_some(), "{what} pod is malformed");
        }
    }

    #[test]
    fn the_formats_the_spike_accepts_are_four_bytes_a_pixel() {
        assert_eq!(pixel_layout(VideoFormat::BGRx), Some((4, 3)));
        assert_eq!(pixel_layout(VideoFormat::RGBx), Some((4, 3)));
        assert_eq!(pixel_layout(VideoFormat::BGRA), Some((4, 4)));
        assert_eq!(pixel_layout(VideoFormat::RGBA), Some((4, 4)));
        assert_eq!(pixel_layout(VideoFormat::RGB), None);
        assert_eq!(pixel_layout(VideoFormat::NV12), None);
    }

    #[test]
    fn alpha_is_located_only_in_the_four_byte_formats_with_an_alpha_channel() {
        assert_eq!(alpha_byte(VideoFormat::BGRA), Some(3));
        assert_eq!(alpha_byte(VideoFormat::RGBA), Some(3));
        assert_eq!(alpha_byte(VideoFormat::ARGB), Some(0));
        assert_eq!(alpha_byte(VideoFormat::ABGR), Some(0));
        assert_eq!(alpha_byte(VideoFormat::BGRx), None);
        assert_eq!(alpha_byte(VideoFormat::RGB), None);
    }
}
