//! The device transform itself: COM object, stream tables and the pass-through
//! state machine. See the crate documentation for the protocol.

use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU64, Ordering};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    E_FAIL, E_NOTIMPL, E_POINTER, E_UNEXPECTED, S_OK, WAIT_TIMEOUT,
};
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
use windows_core::{implement, Interface, OutRef, Ref, Result, GUID, HRESULT, IUnknown};

use definerc_core::black::{self, FrameLayout};
use definerc_core::config::{self, DelayPicker, Settings};
use definerc_core::log as dmlog;
use definerc_core::report;
use definerc_core::sys::{allocated_string, guid_string, hr_hex, mf_err, GUID_NULL};

use crate::pin::PinAttributes;


/// How long `SetOutputStreamState` waits for the DTM to apply the requested
/// input change before giving up with a timeout.
const SET_INPUT_TIMEOUT: Duration = Duration::from_secs(10);
const SET_INPUT_POLL: Duration = Duration::from_millis(2);
/// How often a running session re-reads settings.json and the kill switch.
const CONFIG_POLL: Duration = Duration::from_millis(500);
/// Output samples nobody collects are dropped beyond this count.
const MAX_QUEUED: usize = 8;
const MAX_STREAMS: u32 = 32;
const MAX_TYPES: u32 = 512;

static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

// One-shot warning flags, so a per-frame problem is logged once, not 30 times
// per second.
const WARN_CANNOT_BLACKEN: u32 = 1;
const WARN_PREFILLED_SAMPLE: u32 = 2;
const WARN_CANNOT_BLUR: u32 = 4;
const WARN_CANNOT_DOWNSCALE: u32 = 8;

// ---------------------------------------------------------------------------
// Stream tables
// ---------------------------------------------------------------------------

struct InPin {
    id: u32,
    /// Attribute object of the upstream output stream, shared with it.
    attrs: IMFAttributes,
    ks: Option<IKsControl>,
    category: GUID,
    frame_source_types: Option<u32>,
    types: Vec<IMFMediaType>,
    state: DeviceStreamState,
    media_type: Option<IMFMediaType>,
    layout: Option<FrameLayout>,
    pref_state: DeviceStreamState,
    pref_type: Option<IMFMediaType>,
    out: Option<usize>,
    /// Color stream (as opposed to IR / depth): only these are blacked out.
    color: bool,
    /// Status the DTM reported in `SetInputStreamState`.
    set_status: HRESULT,
    /// Bumped on every `SetInputStreamState`; used to wait for it.
    set_epoch: u64,
}

struct OutPin {
    id: u32,
    attrs: IMFAttributes,
    in_idx: usize,
    state: DeviceStreamState,
    media_type: Option<IMFMediaType>,
    queue: VecDeque<IMFSample>,
    first: bool,
    /// Last frame delivered while live, for the frozen-frame FPS limit.
    last_sample: Option<IMFSample>,
    last_update: Option<Instant>,
}

struct Session {
    active: bool,
    start: Option<Instant>,
    first_frame: Option<Instant>,
    live_reported: bool,
    /// Delay drawn for this capture session (fixed, or one random pick).
    delay_ms: u32,
}

/// Instant from which real frames may pass: the session's drawn `delay_ms`
/// after the later of "session started" and "first color frame arrived", so
/// the user always gets the full chosen delay even when the camera needs time
/// to warm up.
fn live_at(session: &Session) -> Option<Instant> {
    let base = match (session.start, session.first_frame) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        _ => None,
    };
    base.map(|b| b + Duration::from_millis(session.delay_ms as u64))
}

struct State {
    instance: u64,
    inited: bool,
    shutdown: bool,
    streaming: bool,
    link: Option<String>,
    upstream: Option<IMFDeviceTransform>,
    upstream_ks: Option<IKsControl>,
    inputs: Vec<InPin>,
    outputs: Vec<OutPin>,
    queue: Option<IMFMediaEventQueue>,
    transform_attrs: Option<IMFAttributes>,
    work_queue: u32,
    frames_in: u64,
    frames_out: u64,
    frames_black: u64,
    frames_dropped: u64,
    frames_blurred: u64,
    frames_pixelated: u64,
    frames_frozen: u64,
    warnings: u32,
    /// False while the kill-switch file exists: pass everything through.
    blackout_enabled: bool,
    settings: Settings,
    /// Source of one random delay per capture session.
    picker: DelayPicker,
    config_check: Option<Instant>,
    session: Session,
}

impl State {
    fn new(instance: u64, queue: IMFMediaEventQueue) -> Self {
        Self {
            instance,
            inited: false,
            shutdown: false,
            streaming: false,
            link: None,
            upstream: None,
            upstream_ks: None,
            inputs: Vec::new(),
            outputs: Vec::new(),
            queue: Some(queue),
            transform_attrs: None,
            work_queue: MFASYNC_CALLBACK_QUEUE_MULTITHREADED,
            frames_in: 0,
            frames_out: 0,
            frames_black: 0,
            frames_dropped: 0,
            frames_blurred: 0,
            frames_pixelated: 0,
            frames_frozen: 0,
            warnings: 0,
            blackout_enabled: true,
            settings: Settings::default(),
            picker: DelayPicker::from_now(),
            config_check: None,
            session: Session {
                active: false,
                start: None,
                first_frame: None,
                live_reported: false,
                delay_ms: Settings::default().delay_ms,
            },
        }
    }

    fn find_input(&self, id: u32) -> Option<usize> {
        self.inputs.iter().position(|p| p.id == id)
    }

    fn find_output(&self, id: u32) -> Option<usize> {
        self.outputs.iter().position(|p| p.id == id)
    }

    fn signal(&self, ty: u32, ext: &GUID, stream_id: Option<u32>) -> Result<()> {
        let Some(q) = self.queue.clone() else {
            return Err(mf_err(MF_E_SHUTDOWN));
        };
        unsafe {
            let ev = MFCreateMediaEvent(ty, ext, S_OK, None)?;
            if let Some(id) = stream_id {
                ev.SetUINT32(&MF_EVENT_MFT_INPUT_STREAM_ID, id)?;
            }
            q.QueueEvent(&ev)
        }
    }

    fn flush_all(&mut self) {
        for o in &mut self.outputs {
            o.queue.clear();
            o.last_sample = None;
            o.last_update = None;
        }
    }

    fn any_output_running(&self) -> bool {
        self.outputs.iter().any(|o| o.state == DeviceStreamState_Run)
    }

    /// Start or end the capture session and tell the tray application.
    fn update_session(&mut self) {
        if self.shutdown {
            return;
        }
        let active = self.streaming && self.any_output_running();
        if active && !self.session.active {
            // Settings and the escape hatch are reloaded at every session
            // start, and also periodically while streaming. The delay is drawn
            // once per session so a long capture never re-rolls it.
            self.settings = config::load();
            let delay_ms = self.picker.delay_ms(&self.settings);
            self.session = Session {
                active: true,
                start: Some(Instant::now()),
                first_frame: None,
                live_reported: false,
                delay_ms,
            };
            self.config_check = Some(Instant::now() + CONFIG_POLL);
            self.blackout_enabled = !kill_switch_on();
            self.frames_in = 0;
            self.frames_out = 0;
            self.frames_black = 0;
            self.frames_dropped = 0;
            self.frames_blurred = 0;
            self.frames_pixelated = 0;
            self.frames_frozen = 0;
            for o in &mut self.outputs {
                o.last_sample = None;
                o.last_update = None;
            }
            if self.blackout_enabled {
                report::session_start(self.instance);
            } else {
                // Nothing is withheld, so the indicator must not warn: the
                // session is live from its first moment.
                self.session.live_reported = true;
                report::session_live(self.instance, 0);
            }
            let delay_info = if self.settings.delay_random {
                format!(
                    "delay={}ms (random {}..{}ms)",
                    delay_ms, self.settings.delay_min_ms, self.settings.delay_max_ms
                )
            } else {
                format!("delay={}ms (fixed)", delay_ms)
            };
            dmlog::log(format!(
                "#{} session start: {} ({} blur={}% max_fps={} downscale={}x)",
                self.instance,
                if self.blackout_enabled { "blackout begins" } else { "kill switch active, passing through" },
                delay_info, self.settings.blur_pct, self.settings.max_fps, self.settings.downscale
            ));
        } else if !active && self.session.active {
            self.session.active = false;
            self.config_check = None;
            report::session_end(self.instance);
            dmlog::log(format!(
                "#{} session end: frames in={} out={} black={} dropped={} blurred={} pixelated={} frozen={}",
                self.instance, self.frames_in, self.frames_out, self.frames_black,
                self.frames_dropped, self.frames_blurred, self.frames_pixelated, self.frames_frozen
            ));
        }
    }

    fn warn(&mut self, flag: u32) -> bool {
        if self.warnings & flag != 0 {
            return false;
        }
        self.warnings |= flag;
        true
    }
}

fn out_states(st: &State) -> Vec<(u32, DeviceStreamState)> {
    st.outputs.iter().map(|o| (o.id, o.state)).collect()
}

fn in_states(st: &State) -> Vec<(u32, DeviceStreamState)> {
    st.inputs.iter().map(|p| (p.id, p.state)).collect()
}

fn check(st: &State) -> Result<()> {
    if st.shutdown {
        return Err(mf_err(MF_E_SHUTDOWN));
    }
    Ok(())
}

/// Run a COM entry point so that a panic can never escape into the host
/// process (it would tear down the camera for every program).
pub(crate) fn guarded<T>(what: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(_) => {
            dmlog::log(format!("PANIC caught in {what}: returning E_FAIL"));
            Err(E_FAIL.into())
        }
    }
}

/// The kill switch is a file next to the log: `%ProgramData%\DefinerC\dmft.off`.
fn kill_switch_on() -> bool {
    std::env::var_os("ProgramData")
        .map(|base| PathBuf::from(base).join("DefinerC").join("dmft.off"))
        .or_else(|| {
            std::env::var_os("DEFINERC_DMFT_LOG")
                .map(PathBuf::from)
                .and_then(|p| p.parent().map(|d| d.join("dmft.off")))
        })
        .is_some_and(|p| p.exists())
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// Initialization
// ---------------------------------------------------------------------------

/// Puts uncompressed, editable formats ahead of compressed ones and hides
/// compressed types (MJPG and friends) whenever an editable type exists at the
/// same frame size. Sorting alone is not enough: the Windows Camera app picks
/// MJPG at 720p even when YUY2 is listed first, and compressed samples cannot
/// be blackened, blurred or frozen in place. Compressed types are kept only at
/// resolutions with no editable alternative, so unusual cameras still work.
fn prefer_uncompressed(types: &mut Vec<IMFMediaType>) {
    let editable_sizes: HashSet<(u32, u32)> = types
        .iter()
        .filter_map(|mt| black::layout_of(mt).map(|l| (l.width, l.height)))
        .collect();
    let before = types.len();
    types.retain(|mt| {
        if black::layout_of(mt).is_some() {
            return true;
        }
        let size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
        !editable_sizes.contains(&((size >> 32) as u32, size as u32))
    });
    let hidden = before - types.len();
    if hidden > 0 {
        dmlog::log(format!("hidden {hidden} compressed media types with editable counterparts"));
    }
    types.sort_by_key(|mt| !black::layout_of(mt).is_some());
}

fn describe_type(mt: &IMFMediaType) -> String {
    let sub = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }
        .map(|g| guid_string(&g))
        .unwrap_or_default();
    let size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
    format!("{} {}x{}", sub, size >> 32, size as u32)
}

fn log_attributes(attrs: &IMFAttributes) {
    let count = match unsafe { attrs.GetCount() } {
        Ok(c) => c,
        Err(_) => return,
    };
    for i in 0..count.min(64) {
        let mut key = GUID_NULL;
        let mut pv = PROPVARIANT::default();
        if unsafe { attrs.GetItemByIndex(i, &mut key, Some(&mut pv)) }.is_ok() {
            let vt = unsafe { pv.Anonymous.Anonymous.vt.0 };
            dmlog::log(format!("  attr[{i}] {} vt={vt}", guid_string(&key)));
            unsafe {
                let _ = PropVariantClear(&mut pv);
            }
        }
    }
}

fn initialize(st: &mut State, attrs: &IMFAttributes) -> Result<()> {
    if st.shutdown {
        return Err(mf_err(MF_E_SHUTDOWN));
    }
    if st.inited {
        return Err(E_UNEXPECTED.into());
    }
    dmlog::log(format!("#{} InitializeTransform", st.instance));
    log_attributes(attrs);

    let upstream: IUnknown = unsafe { attrs.GetUnknown(&MF_DEVICEMFT_CONNECTED_FILTER_KSCONTROL)? };
    let transform: IMFDeviceTransform = upstream.cast()?;
    let upstream_ks: IKsControl = upstream.cast()?;
    let link = allocated_string(attrs, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK);

    let (mut n_in, mut n_out) = (0u32, 0u32);
    unsafe { transform.GetStreamCount(&mut n_in, &mut n_out)? };
    if n_out > MAX_STREAMS {
        dmlog::log(format!(
            "#{} refusing upstream with {} output streams",
            st.instance, n_out
        ));
        return Err(E_UNEXPECTED.into());
    }
    let mut in_ids = vec![0u32; n_in.max(1) as usize];
    let mut out_ids = vec![0u32; n_out.max(1) as usize];
    match unsafe { transform.GetStreamIDs(n_in, in_ids.as_mut_ptr(), n_out, out_ids.as_mut_ptr()) } {
        Ok(()) => {}
        Err(e) => {
            dmlog::log(format!(
                "#{} upstream GetStreamIDs failed ({}), assuming 0..{}",
                st.instance,
                hr_hex(e.code()),
                n_out
            ));
            for (k, id) in out_ids.iter_mut().enumerate() {
                *id = k as u32;
            }
        }
    }
    dmlog::log(format!(
        "#{} upstream: {} output stream(s), link={:?}, inputs={:?} outputs={:?}",
        st.instance, n_out, st.link, &in_ids[..(n_in.max(1) as usize)], &out_ids[..(n_out.max(1) as usize)]
    ));

    let not_color = MFFrameSourceTypes_Infrared.0 as u32 | MFFrameSourceTypes_Depth.0 as u32;
    let mut inputs: Vec<InPin> = Vec::new();
    for k in 0..n_out as usize {
        let id = out_ids[k];
        let sattrs = unsafe { transform.GetOutputStreamAttributes(id)? };
        let category = unsafe { sattrs.GetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY) }
            .unwrap_or(GUID_NULL);
        let frame_source_types = unsafe {
            sattrs.GetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES)
        }
        .ok();
        let color = frame_source_types.is_none_or(|t| t & not_color == 0);
        let ks = sattrs.cast::<IKsControl>().ok();

        let mut types: Vec<IMFMediaType> = Vec::new();
        for i in 0..MAX_TYPES {
            match unsafe { transform.GetOutputAvailableType(id, i) } {
                Ok(mt) => types.push(mt),
                Err(e) => {
                    if e.code() != MF_E_NO_MORE_TYPES {
                        dmlog::log(format!(
                            "#{} upstream type enumeration on stream {id} stopped: {}",
                            st.instance,
                            hr_hex(e.code())
                        ));
                    }
                    break;
                }
            }
        }
        dmlog::log(format!(
            "#{} input stream id={id} category={} frame_source_types={:?} color={color} types={} ks={}",
            st.instance,
            guid_string(&category),
            frame_source_types,
            types.len(),
            ks.is_some()
        ));
        if color {
            prefer_uncompressed(&mut types);
        }
        for (i, mt) in types.iter().enumerate().take(16) {
            dmlog::log(format!("    type[{i}] {}", describe_type(mt)));
        }
        inputs.push(InPin {
            id,
            attrs: sattrs,
            ks,
            category,
            frame_source_types,
            types,
            state: DeviceStreamState_Stop,
            media_type: None,
            layout: None,
            pref_state: DeviceStreamState_Stop,
            pref_type: None,
            out: None,
            color,
            set_status: S_OK,
            set_epoch: 0,
        });
    }

    let mut outputs: Vec<OutPin> = Vec::new();
    for idx in 0..inputs.len() {
        // A stream without media types cannot be exposed; it keeps its input
        // (the counts must match the upstream) but gets no output.
        if inputs[idx].types.is_empty() {
            dmlog::log(format!(
                "#{} input stream {} has no media types: no output created",
                st.instance, inputs[idx].id
            ));
            continue;
        }
        // Keep the upstream stream ID so the DTM's input/output IDs line up.
        let id = inputs[idx].id;
        let attrs = PinAttributes::create(
            inputs[idx].ks.clone(),
            id,
            inputs[idx].category,
            inputs[idx].frame_source_types,
        )?;
        inputs[idx].out = Some(outputs.len());
        outputs.push(OutPin {
            id,
            attrs,
            in_idx: idx,
            state: DeviceStreamState_Stop,
            media_type: None,
            queue: VecDeque::new(),
            first: false,
            last_sample: None,
            last_update: None,
        });
    }

    st.upstream = Some(transform);
    st.upstream_ks = Some(upstream_ks);
    st.link = link;
    st.inputs = inputs;
    st.outputs = outputs;
    st.inited = true;
    dmlog::log(format!(
        "#{} initialized: {} input stream(s), {} output stream(s)",
        st.instance,
        st.inputs.len(),
        st.outputs.len()
    ));
    Ok(())
}

// ---------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------

fn enqueue(st: &mut State, out_idx: usize, sample: IMFSample) {
    let out = &mut st.outputs[out_idx];
    if out.queue.len() >= MAX_QUEUED {
        out.queue.pop_front();
    }
    out.queue.push_back(sample);
}

fn process_input(st: &mut State, stream: u32, psample: Ref<IMFSample>) -> Result<()> {
    if st.shutdown {
        return Err(mf_err(MF_E_SHUTDOWN));
    }
    let raw = psample.as_ref().map(|s| Interface::as_raw(s)).unwrap_or(std::ptr::null_mut());
    if raw.is_null() {
        return Err(E_POINTER.into());
    }
    // SAFETY: the DTM hands us the sample without keeping a reference; this
    // takes over that reference so the sample is released exactly once.
    let sample = unsafe { IMFSample::from_raw(raw) };

    if !st.streaming {
        return Ok(());
    }
    let Some(in_idx) = st.find_input(stream) else {
        return Err(mf_err(MF_E_INVALIDSTREAMNUMBER));
    };
    let Some(out_idx) = st.inputs[in_idx].out else {
        return Ok(());
    };
    if st.inputs[in_idx].state != DeviceStreamState_Run || st.outputs[out_idx].state != DeviceStreamState_Run
    {
        return Ok(());
    }

    st.frames_in += 1;
    let now = Instant::now();
    // Slider changes and the pause switch take effect on a running session
    // without requiring the application to reopen the camera.
    if st.config_check.is_none_or(|t| now >= t) {
        let previous = st.settings;
        st.settings = config::load();
        st.blackout_enabled = !kill_switch_on();
        // Slider edits take effect on a running blackout, but a live session
        // never goes back to black.
        if st.settings != previous && st.session.active && !st.session.live_reported {
            st.session.delay_ms = st.picker.delay_ms(&st.settings);
            dmlog::log(format!(
                "#{} delay updated: {}ms (random={} {}..{}ms)",
                st.instance,
                st.session.delay_ms,
                st.settings.delay_random,
                st.settings.delay_min_ms,
                st.settings.delay_max_ms
            ));
        }
        st.config_check = Some(now + CONFIG_POLL);
    }
    let color = st.inputs[in_idx].color;
    let layout = st.inputs[in_idx].layout;
    let black = {
        let session = &mut st.session;
        // IR / depth frames must not start the blackout clock or report the
        // camera as live while the color stream is still blacked out.
        if session.active && color && session.first_frame.is_none() {
            session.first_frame = Some(now);
        }
        session.active && color && st.blackout_enabled && live_at(session).is_some_and(|t| now < t)
    };

    if black {
        let deliver = match layout.as_ref() {
            // In place: the sample keeps its buffer type and metadata.
            Some(layout) => match black::blacken_sample(&sample, layout) {
                Ok(true) => {
                    st.frames_black += 1;
                    true
                }
                Ok(false) => false,
                Err(e) => {
                    if st.warn(WARN_CANNOT_BLACKEN) {
                        dmlog::log(format!(
                            "#{} cannot blacken {} frames ({}): dropping frames during blackout",
                            st.instance,
                            layout.format.name(),
                            hr_hex(e.code())
                        ));
                    }
                    false
                }
            },
            None => {
                if st.warn(WARN_CANNOT_BLACKEN) {
                    let sub = st.inputs[in_idx]
                        .media_type
                        .as_ref()
                        .map(describe_type)
                        .unwrap_or_else(|| "unknown".into());
                    dmlog::log(format!(
                        "#{} cannot blacken frames of type {sub}: dropping frames during blackout",
                        st.instance
                    ));
                }
                false
            }
        };
        if !deliver {
            st.frames_dropped += 1;
            return Ok(());
        }
        st.outputs[out_idx].last_sample = None;
        st.outputs[out_idx].last_update = None;
        enqueue(st, out_idx, sample);
    } else {
        // First real color frame of the session: report the camera as live.
        if color && st.session.active && !st.session.live_reported {
            st.session.live_reported = true;
            report::session_live(st.instance, 0);
            dmlog::log(format!(
                "#{} session live: real frames pass through (in={} black={})",
                st.instance, st.frames_in, st.frames_black
            ));
        }

        let mut chosen = sample;
        let mut frozen = false;
        if color && st.settings.max_fps > 0 {
            let interval = Duration::from_secs_f64(1.0 / st.settings.max_fps as f64);
            let out = &mut st.outputs[out_idx];
            let repeat = match (out.last_sample.as_ref(), out.last_update) {
                (Some(last), Some(at)) if now.duration_since(at) < interval => {
                    let frozen = last.clone();
                    // Keep the downstream clock continuous with the frame that
                    // arrived now, and never mark a repeated frame as a
                    // discontinuity.
                    unsafe {
                        if let Ok(ts) = chosen.GetSampleTime() {
                            let _ = frozen.SetSampleTime(ts);
                        }
                        let _ = frozen.SetUINT32(&MFSampleExtension_Discontinuity, 0);
                    }
                    Some(frozen)
                }
                _ => None,
            };
            if let Some(frame) = repeat {
                st.frames_frozen += 1;
                chosen = frame;
                frozen = true;
            } else {
                out.last_sample = Some(chosen.clone());
                out.last_update = Some(now);
            }
        } else {
            let out = &mut st.outputs[out_idx];
            out.last_sample = None;
            out.last_update = None;
        }
        // Reduce resolution first, then blur: the block averaging destroys fine
        // detail outright, and blurring afterwards softens the block edges.
        // Only frames that update the picture are touched: a frozen frame was
        // already processed when it was first delivered.
        if !frozen && color && st.settings.downscale > 1 {
            let pixelated = match layout.as_ref() {
                Some(layout) => match black::downscale_sample(&chosen, layout, st.settings.downscale) {
                    Ok(true) => true,
                    Ok(false) => false,
                    Err(_) => false,
                },
                None => false,
            };
            if pixelated {
                st.frames_pixelated += 1;
            } else if st.warn(WARN_CANNOT_DOWNSCALE) {
                dmlog::log(format!(
                    "#{} cannot downscale {} frames; passing them through",
                    st.instance,
                    layout.map(|l| l.format.name()).unwrap_or("unknown")
                ));
            }
        }
        if !frozen && color && st.settings.blur_pct > 0 {
            let blurred = match layout.as_ref() {
                Some(layout) => match black::blur_sample(&chosen, layout, st.settings.blur_pct) {
                    Ok(true) => true,
                    Ok(false) => false,
                    Err(_) => false,
                },
                None => false,
            };
            if blurred {
                st.frames_blurred += 1;
            } else if st.warn(WARN_CANNOT_BLUR) {
                dmlog::log(format!(
                    "#{} cannot blur {} frames; passing them through",
                    st.instance,
                    layout.map(|l| l.format.name()).unwrap_or("unknown")
                ));
            }
        }
        enqueue(st, out_idx, chosen);
    }

    if st.frames_in % 300 == 1 {
        dmlog::log(format!(
            "#{} streaming: frames in={} out={} black={} dropped={} blurred={} pixelated={} frozen={}",
            st.instance, st.frames_in, st.frames_out, st.frames_black,
            st.frames_dropped, st.frames_blurred, st.frames_pixelated, st.frames_frozen
        ));
    }
    if dmlog::is_verbose() {
        dmlog::verbose(&format!(
            "#{} ProcessInput stream={stream} ({} queued)",
            st.instance,
            st.outputs[out_idx].queue.len()
        ));
    }
    st.signal(METransformHaveOutput.0 as u32, &GUID_NULL, None)
}

fn process_output(
    st: &mut State,
    buffers: *mut MFT_OUTPUT_DATA_BUFFER,
    count: u32,
    status: *mut u32,
) -> Result<()> {
    if st.shutdown {
        return Err(mf_err(MF_E_SHUTDOWN));
    }
    if status.is_null() || (count != 0 && buffers.is_null()) {
        return Err(E_POINTER.into());
    }
    unsafe { *status = 0 };
    for i in 0..count as usize {
        // SAFETY: the caller guarantees `count` valid MFT_OUTPUT_DATA_BUFFERs.
        let buf = unsafe { &mut *buffers.add(i) };
        let Some(oi) = st.find_output(buf.dwStreamID) else {
            buf.dwStatus = MF_E_INVALIDSTREAMNUMBER.0 as u32;
            continue;
        };
        if st.outputs[oi].state != DeviceStreamState_Run {
            buf.dwStatus = MF_E_INVALID_STREAM_STATE.0 as u32;
            continue;
        }
        let Some(sample) = st.outputs[oi].queue.pop_front() else {
            buf.dwStatus = MF_E_TRANSFORM_NEED_MORE_INPUT.0 as u32;
            continue;
        };
        unsafe {
            if sample.GetSampleTime().is_err() {
                let _ = sample.SetSampleTime(MFGetSystemTime());
            }
        }
        if st.outputs[oi].first {
            st.outputs[oi].first = false;
            unsafe {
                let _ = sample.SetUINT32(&MFSampleExtension_Discontinuity, 1);
            }
        }
        if !buf.pSample.is_none() && st.warn(WARN_PREFILLED_SAMPLE) {
            dmlog::log(format!(
                "#{} ProcessOutput received a pre-filled sample: releasing it",
                st.instance
            ));
        }
        buf.dwStatus = 0;
        // Release the caller's pre-filled sample (if any) before handing over
        // our single reference without AddRef.
        unsafe {
            drop(std::mem::replace(&mut *buf.pSample, None));
            std::ptr::write(
                std::ptr::addr_of_mut!(buf.pSample),
                ManuallyDrop::new(Some(sample)),
            );
        }
        st.frames_out += 1;
    }
    Ok(())
}

fn process_message(st: &mut State, msg: MFT_MESSAGE_TYPE, param: usize) -> Result<()> {
    let name = if msg == MFT_MESSAGE_COMMAND_FLUSH {
        "COMMAND_FLUSH"
    } else if msg == MFT_MESSAGE_COMMAND_DRAIN {
        "COMMAND_DRAIN"
    } else if msg == MFT_MESSAGE_SET_D3D_MANAGER {
        "SET_D3D_MANAGER"
    } else if msg == MFT_MESSAGE_NOTIFY_BEGIN_STREAMING {
        "NOTIFY_BEGIN_STREAMING"
    } else if msg == MFT_MESSAGE_NOTIFY_END_STREAMING {
        "NOTIFY_END_STREAMING"
    } else if msg == MFT_MESSAGE_NOTIFY_END_OF_STREAM {
        "NOTIFY_END_OF_STREAM"
    } else if msg == MFT_MESSAGE_NOTIFY_START_OF_STREAM {
        "NOTIFY_START_OF_STREAM"
    } else if msg == MFT_MESSAGE_COMMAND_MARKER {
        "COMMAND_MARKER"
    } else {
        dmlog::log(format!("#{} message {:#x} param {param:#x}", st.instance, msg.0 as u32));
        return Ok(());
    };
    dmlog::log(format!(
        "#{} message {name} param {param:#x} (streaming={} in={:?} out={:?})",
        st.instance,
        st.streaming,
        in_states(st),
        out_states(st)
    ));
    if msg == MFT_MESSAGE_COMMAND_FLUSH {
        st.flush_all();
    } else if msg == MFT_MESSAGE_NOTIFY_BEGIN_STREAMING {
        st.streaming = true;
    } else if msg == MFT_MESSAGE_NOTIFY_END_STREAMING || msg == MFT_MESSAGE_NOTIFY_END_OF_STREAM {
        st.streaming = false;
        st.flush_all();
    }
    st.update_session();
    Ok(())
}

// ---------------------------------------------------------------------------
// Stream state changes
// ---------------------------------------------------------------------------

fn types_equal(a: &IMFMediaType, b: &IMFMediaType) -> bool {
    unsafe { a.IsEqual(b) }.map(|flags| flags == 0).unwrap_or(false)
}

/// Find the listed type matching `mt` on major type, subtype and format data.
fn match_type(types: &[IMFMediaType], mt: &IMFMediaType) -> Option<IMFMediaType> {
    let required = MF_MEDIATYPE_EQUAL_MAJOR_TYPES
        | MF_MEDIATYPE_EQUAL_FORMAT_TYPES
        | MF_MEDIATYPE_EQUAL_FORMAT_DATA;
    types.iter().find(|t| {
        unsafe { t.IsEqual(mt) }
            .map(|flags| flags & required == required)
            .unwrap_or(false)
    }).cloned()
}

fn set_output_state(
    mft: &DeviceMft,
    id: u32,
    mt: Option<&IMFMediaType>,
    requested: DeviceStreamState,
    flags: u32,
) -> Result<()> {
    let (in_idx, epoch) = {
        let mut st = lock(&mft.state);
        check(&st)?;
        let oi = st.find_output(id).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
        let ii = st.outputs[oi].in_idx;
        let full = match mt {
            Some(t) => Some(match_type(&st.inputs[ii].types, t).ok_or_else(|| mf_err(MF_E_INVALIDMEDIATYPE))?),
            None => None,
        };
        let old_out = st.outputs[oi].state;
        // The sample's transition table: from "disabled" nothing changes.
        let new_out = if old_out == DeviceStreamState_Disabled {
            DeviceStreamState_Disabled
        } else {
            requested
        };
        let types_differ = match (&full, &st.inputs[ii].media_type) {
            (Some(a), Some(b)) => !types_equal(a, b),
            _ => true,
        };
        dmlog::log(format!(
            "#{} SetOutputStreamState id={id} type={} state={:?} flags={flags:#x} (out was {:?}, in {:?})",
            st.instance,
            mt.map(describe_type).unwrap_or_else(|| "-".into()),
            requested.0,
            old_out.0,
            st.inputs[ii].state.0
        ));
        if new_out == old_out && !types_differ {
            dmlog::log(format!("#{} nothing to change for output {id}", st.instance));
            return Ok(());
        }
        st.inputs[ii].state = DeviceStreamState_Disabled;
        st.outputs[oi].state = DeviceStreamState_Disabled;
        st.outputs[oi].queue.clear();
        st.inputs[ii].pref_type = full;
        st.inputs[ii].pref_state = new_out;
        st.inputs[ii].set_status = S_OK;
        let in_id = st.inputs[ii].id;
        st.signal(
            METransformInputStreamStateChanged.0 as u32,
            &GUID_NULL,
            Some(in_id),
        )?;
        (ii, st.inputs[ii].set_epoch)
    };

    // The DTM applies the change from another thread through
    // SetInputStreamState; poll for it without holding the state lock.
    let deadline = Instant::now() + SET_INPUT_TIMEOUT;
    loop {
        {
            let st = lock(&mft.state);
            if st.shutdown || st.inputs.get(in_idx).map_or(true, |p| p.set_epoch != epoch) {
                break;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(SET_INPUT_POLL);
    }

    let mut st = lock(&mft.state);
    check(&st)?;
    let ii = st.outputs[st.find_output(id).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?].in_idx;
    if st.inputs[ii].set_epoch == epoch {
        dmlog::log(format!(
            "#{} timed out waiting for SetInputStreamState on stream {}",
            st.instance, st.inputs[ii].id
        ));
        return Err(HRESULT::from_win32(WAIT_TIMEOUT.0).into());
    }
    let status = st.inputs[ii].set_status;
    if status.is_err() {
        dmlog::log(format!(
            "#{} DTM failed to set input stream {} to {:?}: {}",
            st.instance,
            st.inputs[ii].id,
            st.inputs[ii].state.0,
            hr_hex(status)
        ));
        return Err(status.into());
    }
    let oi = st.find_output(id).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
    if mt.is_some() {
        st.outputs[oi].media_type = mt.cloned();
    }
    st.outputs[oi].state = requested;
    st.outputs[oi].first = true;
    dmlog::log(format!(
        "#{} output {id} now {:?} (type {}), input {} {:?} {}",
        st.instance,
        requested.0,
        st.outputs[oi].media_type.as_ref().map(describe_type).unwrap_or_else(|| "-".into()),
        st.inputs[ii].id,
        st.inputs[ii].state.0,
        st.inputs[ii].media_type.as_ref().map(describe_type).unwrap_or_else(|| "-".into())
    ));
    // Tell the pipeline the stream (re)appeared with its new type.
    st.signal(MEUnknown.0 as u32, &MEDeviceStreamCreated, Some(id))?;
    st.update_session();
    Ok(())
}

fn set_input_state(
    mft: &DeviceMft,
    id: u32,
    mt: Option<&IMFMediaType>,
    value: DeviceStreamState,
    flags: u32,
) -> Result<()> {
    let mut st = lock(&mft.state);
    check(&st)?;
    let ii = st.find_input(id).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
    let instance = st.instance;
    let pin = &mut st.inputs[ii];
    pin.media_type = mt.cloned();
    pin.layout = pin.media_type.as_ref().and_then(black::layout_of);
    pin.state = value;
    pin.pref_type = None;
    pin.set_status = HRESULT(flags as i32);
    pin.set_epoch += 1;
    dmlog::log(format!(
        "#{instance} SetInputStreamState id={id} type={} state={:?} status={} -> layout={:?}",
        mt.map(describe_type).unwrap_or_else(|| "-".into()),
        value.0,
        hr_hex(pin.set_status),
        pin.layout.map(|l| (l.format.name(), l.width, l.height))
    ));
    st.update_session();
    Ok(())
}

fn shutdown(mft: &DeviceMft) -> Result<()> {
    let mut st = lock(&mft.state);
    if st.shutdown {
        return Ok(());
    }
    st.shutdown = true;
    if st.session.active {
        st.session.active = false;
        report::session_end(st.instance);
    }
    st.flush_all();
    if let Some(q) = st.queue.take() {
        unsafe {
            let _ = q.Shutdown();
        }
    }
    dmlog::log(format!(
        "#{} shutdown (frames in={} out={} black={} dropped={} blurred={} frozen={})",
        st.instance, st.frames_in, st.frames_out, st.frames_black,
        st.frames_dropped, st.frames_blurred, st.frames_frozen
    ));
    st.upstream = None;
    st.upstream_ks = None;
    st.inputs.clear();
    st.outputs.clear();
    Ok(())
}

// ---------------------------------------------------------------------------
// COM object
// ---------------------------------------------------------------------------

#[implement(
    IMFDeviceTransform,
    IMFTransform,
    IMFMediaEventGenerator,
    IMFShutdown,
    IMFRealTimeClientEx,
    IKsControl,
    IMFSampleAllocatorControl
)]
pub struct DeviceMft {
    state: Mutex<State>,
}

pub fn create() -> Result<IUnknown> {
    let queue = unsafe { MFCreateEventQueue()? };
    let instance = NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed);
    dmlog::log(format!("#{instance} construct"));
    Ok(DeviceMft {
        state: Mutex::new(State::new(instance, queue)),
    }
    .into())
}

impl DeviceMft {
    fn event_queue(&self) -> Result<IMFMediaEventQueue> {
        let st = lock(&self.state);
        check(&st)?;
        st.queue.clone().ok_or_else(|| mf_err(MF_E_SHUTDOWN))
    }

    fn upstream_ks(&self) -> Result<IKsControl> {
        let st = lock(&self.state);
        check(&st)?;
        st.upstream_ks.clone().ok_or_else(|| E_NOTIMPL.into())
    }
}

// ---------------------------------------------------------------------------
// IMFDeviceTransform
// ---------------------------------------------------------------------------

impl IMFDeviceTransform_Impl for DeviceMft_Impl {
    fn InitializeTransform(&self, pattributes: Ref<IMFAttributes>) -> Result<()> {
        guarded("InitializeTransform", || {
            let attrs = pattributes.as_ref().ok_or_else(|| mf_err(E_POINTER))?;
            let mut st = lock(&self.state);
            initialize(&mut st, attrs)
        })
    }

    fn GetInputAvailableType(&self, dwinputstreamid: u32, dwtypeindex: u32) -> Result<IMFMediaType> {
        guarded("GetInputAvailableType", || {
            let st = lock(&self.state);
            check(&st)?;
            let i = st.find_input(dwinputstreamid).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
            st.inputs[i]
                .types
                .get(dwtypeindex as usize)
                .cloned()
                .ok_or_else(|| mf_err(MF_E_NO_MORE_TYPES))
        })
    }

    fn GetInputCurrentType(&self, dwinputstreamid: u32) -> Result<IMFMediaType> {
        guarded("GetInputCurrentType", || {
            let st = lock(&self.state);
            check(&st)?;
            let i = st.find_input(dwinputstreamid).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
            st.inputs[i].media_type.clone().ok_or_else(|| mf_err(MF_E_TRANSFORM_TYPE_NOT_SET))
        })
    }

    fn GetInputStreamAttributes(&self, dwinputstreamid: u32) -> Result<IMFAttributes> {
        guarded("GetInputStreamAttributes", || {
            let st = lock(&self.state);
            check(&st)?;
            let i = st.find_input(dwinputstreamid).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
            Ok(st.inputs[i].attrs.clone())
        })
    }

    fn GetOutputAvailableType(&self, dwoutputstreamid: u32, dwtypeindex: u32) -> Result<IMFMediaType> {
        guarded("GetOutputAvailableType", || {
            let st = lock(&self.state);
            check(&st)?;
            let o = st.find_output(dwoutputstreamid).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
            let i = st.outputs[o].in_idx;
            st.inputs[i]
                .types
                .get(dwtypeindex as usize)
                .cloned()
                .ok_or_else(|| mf_err(MF_E_NO_MORE_TYPES))
        })
    }

    fn GetOutputCurrentType(&self, dwoutputstreamid: u32) -> Result<IMFMediaType> {
        guarded("GetOutputCurrentType", || {
            let st = lock(&self.state);
            check(&st)?;
            let o = st.find_output(dwoutputstreamid).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
            st.outputs[o].media_type.clone().ok_or_else(|| mf_err(MF_E_TRANSFORM_TYPE_NOT_SET))
        })
    }

    fn GetOutputStreamAttributes(&self, dwoutputstreamid: u32) -> Result<IMFAttributes> {
        guarded("GetOutputStreamAttributes", || {
            let st = lock(&self.state);
            check(&st)?;
            let o = st.find_output(dwoutputstreamid).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
            Ok(st.outputs[o].attrs.clone())
        })
    }

    fn GetStreamCount(&self, pcinputstreams: *mut u32, pcoutputstreams: *mut u32) -> Result<()> {
        guarded("GetStreamCount", || {
            if pcinputstreams.is_null() || pcoutputstreams.is_null() {
                return Err(E_POINTER.into());
            }
            let st = lock(&self.state);
            check(&st)?;
            unsafe {
                *pcinputstreams = st.inputs.len() as u32;
                *pcoutputstreams = st.outputs.len() as u32;
            }
            Ok(())
        })
    }

    fn GetStreamIDs(
        &self,
        dwinputidarraysize: u32,
        pdwinputstreamids: *mut u32,
        dwoutputidarraysize: u32,
        pdwoutputstreamids: *mut u32,
    ) -> Result<()> {
        guarded("GetStreamIDs", || {
            let st = lock(&self.state);
            check(&st)?;
            let (n_in, n_out) = (st.inputs.len() as u32, st.outputs.len() as u32);
            // A caller may skip either axis by passing (0, NULL) for that array
            // (DTM does exactly this for the input IDs); only a non-null array
            // that is too small is a real buffer error.
            let in_size = if dwinputidarraysize == 0 && pdwinputstreamids.is_null() {
                n_in
            } else {
                dwinputidarraysize
            };
            let out_size = if dwoutputidarraysize == 0 && pdwoutputstreamids.is_null() {
                n_out
            } else {
                dwoutputidarraysize
            };
            if in_size < n_in || out_size < n_out {
                dmlog::log(format!(
                    "GetStreamIDs: BUFFERTOOSMALL need={n_in}/{n_out} got={dwinputidarraysize}/{dwoutputidarraysize} in_null={} out_null={}",
                    pdwinputstreamids.is_null(), pdwoutputstreamids.is_null()
                ));
                return Err(mf_err(MF_E_BUFFERTOOSMALL));
            }
            unsafe {
                for k in 0..dwinputidarraysize.min(n_in) as usize {
                    if pdwinputstreamids.is_null() {
                        return Err(E_POINTER.into());
                    }
                    *pdwinputstreamids.add(k) = st.inputs[k].id;
                }
                for k in 0..dwoutputidarraysize.min(n_out) as usize {
                    if pdwoutputstreamids.is_null() {
                        return Err(E_POINTER.into());
                    }
                    *pdwoutputstreamids.add(k) = st.outputs[k].id;
                }
            }
            Ok(())
        })
    }

    fn ProcessEvent(&self, dwinputstreamid: u32, pevent: Ref<IMFMediaEvent>) -> Result<()> {
        guarded("ProcessEvent", || {
            let ty = pevent.as_ref().and_then(|e| unsafe { e.GetType() }.ok());
            dmlog::log(format!("ProcessEvent stream={dwinputstreamid} type={ty:?}"));
            Ok(())
        })
    }

    fn ProcessInput(
        &self,
        dwinputstreamid: u32,
        psample: Ref<IMFSample>,
        dwflags: u32,
    ) -> Result<()> {
        guarded("ProcessInput", || {
            let mut st = lock(&self.state);
            if dwflags != 0 && st.frames_in == 0 {
                dmlog::log(format!("ProcessInput flags={dwflags:#x}"));
            }
            process_input(&mut st, dwinputstreamid, psample)
        })
    }

    fn ProcessMessage(&self, emessage: MFT_MESSAGE_TYPE, ulparam: usize) -> Result<()> {
        guarded("ProcessMessage", || {
            let mut st = lock(&self.state);
            check(&st)?;
            process_message(&mut st, emessage, ulparam)
        })
    }

    fn ProcessOutput(
        &self,
        dwflags: u32,
        coutputbuffercount: u32,
        poutputsample: *mut MFT_OUTPUT_DATA_BUFFER,
        pdwstatus: *mut u32,
    ) -> Result<()> {
        guarded("ProcessOutput", || {
            let mut st = lock(&self.state);
            if dwflags != 0 && st.frames_out == 0 {
                dmlog::log(format!("ProcessOutput flags={dwflags:#x} count={coutputbuffercount}"));
            }
            process_output(&mut st, poutputsample, coutputbuffercount, pdwstatus)
        })
    }

    fn SetInputStreamState(
        &self,
        dwstreamid: u32,
        pmediatype: Ref<IMFMediaType>,
        value: DeviceStreamState,
        dwflags: u32,
    ) -> Result<()> {
        guarded("SetInputStreamState", || {
            set_input_state(self, dwstreamid, pmediatype.as_ref(), value, dwflags)
        })
    }

    fn GetInputStreamState(&self, dwstreamid: u32) -> Result<DeviceStreamState> {
        guarded("GetInputStreamState", || {
            let st = lock(&self.state);
            check(&st)?;
            let i = st.find_input(dwstreamid).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
            Ok(st.inputs[i].state)
        })
    }

    fn SetOutputStreamState(
        &self,
        dwstreamid: u32,
        pmediatype: Ref<IMFMediaType>,
        value: DeviceStreamState,
        dwflags: u32,
    ) -> Result<()> {
        guarded("SetOutputStreamState", || {
            set_output_state(self, dwstreamid, pmediatype.as_ref(), value, dwflags)
        })
    }

    fn GetOutputStreamState(&self, dwstreamid: u32) -> Result<DeviceStreamState> {
        guarded("GetOutputStreamState", || {
            let st = lock(&self.state);
            check(&st)?;
            let o = st.find_output(dwstreamid).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
            Ok(st.outputs[o].state)
        })
    }

    fn GetInputStreamPreferredState(
        &self,
        dwstreamid: u32,
        value: *mut DeviceStreamState,
        ppmediatype: OutRef<IMFMediaType>,
    ) -> Result<()> {
        guarded("GetInputStreamPreferredState", || {
            let st = lock(&self.state);
            check(&st)?;
            let i = st.find_input(dwstreamid).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
            if !value.is_null() {
                unsafe { *value = st.inputs[i].pref_state };
            }
            ppmediatype.write(st.inputs[i].pref_type.clone())?;
            dmlog::log(format!(
                "#{} GetInputStreamPreferredState id={dwstreamid} -> state={:?} type={}",
                st.instance,
                st.inputs[i].pref_state.0,
                st.inputs[i]
                    .pref_type
                    .as_ref()
                    .map(describe_type)
                    .unwrap_or_else(|| "-".into())
            ));
            Ok(())
        })
    }

    fn FlushInputStream(&self, dwstreamindex: u32, dwflags: u32) -> Result<()> {
        guarded("FlushInputStream", || {
            let mut st = lock(&self.state);
            check(&st)?;
            dmlog::log(format!("FlushInputStream id={dwstreamindex} flags={dwflags:#x}"));
            if let Some(out) = st.find_input(dwstreamindex).and_then(|i| st.inputs[i].out) {
                st.outputs[out].queue.clear();
            }
            Ok(())
        })
    }

    fn FlushOutputStream(&self, dwstreamindex: u32, dwflags: u32) -> Result<()> {
        guarded("FlushOutputStream", || {
            let mut st = lock(&self.state);
            check(&st)?;
            dmlog::log(format!("FlushOutputStream id={dwstreamindex} flags={dwflags:#x}"));
            let o = st.find_output(dwstreamindex).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
            st.outputs[o].queue.clear();
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// IMFTransform (separate interface, mostly redirecting to the device
// transform methods; the rest is unsupported as in Microsoft's sample)
// ---------------------------------------------------------------------------

impl IMFTransform_Impl for DeviceMft_Impl {
    fn GetStreamLimits(
        &self,
        pdwinputminimum: *mut u32,
        pdwinputmaximum: *mut u32,
        pdwoutputminimum: *mut u32,
        pdwoutputmaximum: *mut u32,
    ) -> Result<()> {
        let st = lock(&self.state);
        check(&st)?;
        if pdwinputminimum.is_null()
            || pdwinputmaximum.is_null()
            || pdwoutputminimum.is_null()
            || pdwoutputmaximum.is_null()
        {
            return Err(E_POINTER.into());
        }
        unsafe {
            *pdwinputminimum = st.inputs.len() as u32;
            *pdwinputmaximum = st.inputs.len() as u32;
            *pdwoutputminimum = st.outputs.len() as u32;
            *pdwoutputmaximum = st.outputs.len() as u32;
        }
        Ok(())
    }

    fn GetStreamCount(&self, pcinputstreams: *mut u32, pcoutputstreams: *mut u32) -> Result<()> {
        IMFDeviceTransform_Impl::GetStreamCount(self, pcinputstreams, pcoutputstreams)
    }

    fn GetStreamIDs(
        &self,
        dwinputidarraysize: u32,
        pdwinputids: *mut u32,
        dwoutputidarraysize: u32,
        pdwoutputids: *mut u32,
    ) -> Result<()> {
        IMFDeviceTransform_Impl::GetStreamIDs(
            self,
            dwinputidarraysize,
            pdwinputids,
            dwoutputidarraysize,
            pdwoutputids,
        )
    }

    fn GetInputStreamInfo(&self, dwinputstreamid: u32, pstreaminfo: *mut MFT_INPUT_STREAM_INFO) -> Result<()> {
        let _ = (dwinputstreamid, pstreaminfo);
        Err(E_NOTIMPL.into())
    }

    fn GetOutputStreamInfo(&self, dwoutputstreamid: u32) -> Result<MFT_OUTPUT_STREAM_INFO> {
        let _ = dwoutputstreamid;
        Err(E_NOTIMPL.into())
    }

    fn GetAttributes(&self) -> Result<IMFAttributes> {
        guarded("GetAttributes", || {
            let mut st = lock(&self.state);
            check(&st)?;
            // A plain, empty store: the pipeline only uses it for sync between
            // components, which a pass-through does not need.
            let mut store: Option<IMFAttributes> = None;
            unsafe { MFCreateAttributes(&mut store, 1)? };
            let store = store.ok_or_else(|| mf_err(E_FAIL))?;
            if let Some(existing) = st.transform_attrs.clone() {
                return Ok(existing);
            }
            st.transform_attrs = Some(store.clone());
            Ok(store)
        })
    }

    fn GetInputStreamAttributes(&self, dwinputstreamid: u32) -> Result<IMFAttributes> {
        IMFDeviceTransform_Impl::GetInputStreamAttributes(self, dwinputstreamid)
    }

    fn GetOutputStreamAttributes(&self, dwoutputstreamid: u32) -> Result<IMFAttributes> {
        IMFDeviceTransform_Impl::GetOutputStreamAttributes(self, dwoutputstreamid)
    }

    fn DeleteInputStream(&self, dwstreamid: u32) -> Result<()> {
        let _ = dwstreamid;
        Err(E_NOTIMPL.into())
    }

    fn AddInputStreams(&self, cstreams: u32, adwstreamids: *const u32) -> Result<()> {
        let _ = (cstreams, adwstreamids);
        Err(E_NOTIMPL.into())
    }

    fn GetInputAvailableType(&self, dwinputstreamid: u32, dwtypeindex: u32) -> Result<IMFMediaType> {
        IMFDeviceTransform_Impl::GetInputAvailableType(self, dwinputstreamid, dwtypeindex)
    }

    fn GetOutputAvailableType(&self, dwoutputstreamid: u32, dwtypeindex: u32) -> Result<IMFMediaType> {
        IMFDeviceTransform_Impl::GetOutputAvailableType(self, dwoutputstreamid, dwtypeindex)
    }

    fn SetInputType(
        &self,
        dwinputstreamid: u32,
        ptype: Ref<IMFMediaType>,
        dwflags: u32,
    ) -> Result<()> {
        let _ = (dwinputstreamid, ptype, dwflags);
        Err(E_NOTIMPL.into())
    }

    fn SetOutputType(
        &self,
        dwoutputstreamid: u32,
        ptype: Ref<IMFMediaType>,
        dwflags: u32,
    ) -> Result<()> {
        let _ = (dwoutputstreamid, ptype, dwflags);
        Err(E_NOTIMPL.into())
    }

    fn GetInputCurrentType(&self, dwinputstreamid: u32) -> Result<IMFMediaType> {
        IMFDeviceTransform_Impl::GetInputCurrentType(self, dwinputstreamid)
    }

    fn GetOutputCurrentType(&self, dwoutputstreamid: u32) -> Result<IMFMediaType> {
        IMFDeviceTransform_Impl::GetOutputCurrentType(self, dwoutputstreamid)
    }

    fn GetInputStatus(&self, dwinputstreamid: u32) -> Result<u32> {
        let _ = dwinputstreamid;
        Err(E_NOTIMPL.into())
    }

    fn GetOutputStatus(&self) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }

    fn SetOutputBounds(&self, hnslowerbound: i64, hnsupperbound: i64) -> Result<()> {
        let _ = (hnslowerbound, hnsupperbound);
        Err(E_NOTIMPL.into())
    }

    fn ProcessEvent(&self, dwinputstreamid: u32, pevent: Ref<IMFMediaEvent>) -> Result<()> {
        IMFDeviceTransform_Impl::ProcessEvent(self, dwinputstreamid, pevent)
    }

    fn ProcessMessage(&self, emessage: MFT_MESSAGE_TYPE, ulparam: usize) -> Result<()> {
        IMFDeviceTransform_Impl::ProcessMessage(self, emessage, ulparam)
    }

    fn ProcessInput(
        &self,
        dwinputstreamid: u32,
        psample: Ref<IMFSample>,
        dwflags: u32,
    ) -> Result<()> {
        IMFDeviceTransform_Impl::ProcessInput(self, dwinputstreamid, psample, dwflags)
    }

    fn ProcessOutput(
        &self,
        dwflags: u32,
        coutputbuffercount: u32,
        poutputsamples: *mut MFT_OUTPUT_DATA_BUFFER,
        pdwstatus: *mut u32,
    ) -> Result<()> {
        IMFDeviceTransform_Impl::ProcessOutput(
            self,
            dwflags,
            coutputbuffercount,
            poutputsamples,
            pdwstatus,
        )
    }
}

// ---------------------------------------------------------------------------
// Event generator, shutdown, real-time client, allocator control
// ---------------------------------------------------------------------------

impl IMFMediaEventGenerator_Impl for DeviceMft_Impl {
    fn GetEvent(&self, dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        guarded("GetEvent", || {
            let q = self.event_queue()?;
            unsafe { q.GetEvent(dwflags.0 as u32) }
        })
    }

    fn BeginGetEvent(
        &self,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> Result<()> {
        guarded("BeginGetEvent", || {
            let q = self.event_queue()?;
            unsafe {
                let vt = Interface::vtable(&q);
                let raw = Interface::as_raw(&q);
                let cb = pcallback
                    .as_ref()
                    .map(|p| Interface::as_raw(p))
                    .unwrap_or(std::ptr::null_mut());
                let state = punkstate
                    .as_ref()
                    .map(|p| Interface::as_raw(p))
                    .unwrap_or(std::ptr::null_mut());
                (vt.BeginGetEvent)(raw, cb, state).ok()
            }
        })
    }

    fn EndGetEvent(&self, presult: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        guarded("EndGetEvent", || {
            let q = self.event_queue()?;
            unsafe { q.EndGetEvent(presult.ok()?) }
        })
    }

    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> Result<()> {
        guarded("QueueEvent", || {
            let q = self.event_queue()?;
            let ext = if guidextendedtype.is_null() {
                GUID_NULL
            } else {
                unsafe { *guidextendedtype }
            };
            unsafe { q.QueueEventParamVar(met, &ext, hrstatus, pvvalue) }
        })
    }
}

impl IMFShutdown_Impl for DeviceMft_Impl {
    fn Shutdown(&self) -> Result<()> {
        guarded("Shutdown", || shutdown(self))
    }

    fn GetShutdownStatus(&self) -> Result<MFSHUTDOWN_STATUS> {
        guarded("GetShutdownStatus", || {
            let st = lock(&self.state);
            Ok(if st.shutdown {
                MFSHUTDOWN_COMPLETED
            } else {
                MFSHUTDOWN_INITIATED
            })
        })
    }
}

impl IMFRealTimeClientEx_Impl for DeviceMft_Impl {
    fn RegisterThreadsEx(
        &self,
        pdwtaskindex: *mut u32,
        wszclassname: &windows_core::PCWSTR,
        lbasepriority: i32,
    ) -> Result<()> {
        dmlog::log(format!(
            "RegisterThreadsEx class={:?} priority={lbasepriority}",
            unsafe { wszclassname.to_string() }
        ));
        // The transform has no threads of its own to register.
        if !pdwtaskindex.is_null() {
            unsafe { *pdwtaskindex = 0 };
        }
        Ok(())
    }

    fn UnregisterThreads(&self) -> Result<()> {
        Ok(())
    }

    fn SetWorkQueueEx(&self, dwmultithreadedworkqueueid: u32, lworkitembasepriority: i32) -> Result<()> {
        guarded("SetWorkQueueEx", || {
            let mut st = lock(&self.state);
            st.work_queue = dwmultithreadedworkqueueid;
            dmlog::log(format!(
                "#{} SetWorkQueueEx queue={dwmultithreadedworkqueueid} priority={lworkitembasepriority}",
                st.instance
            ));
            Ok(())
        })
    }
}

impl IKsControl_Impl for DeviceMft_Impl {
    fn KsProperty(
        &self,
        property: *const KSIDENTIFIER,
        propertylength: u32,
        propertydata: *mut c_void,
        datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        guarded("KsProperty", || {
            let ks = self.upstream_ks()?;
            unsafe { ks.KsProperty(property, propertylength, propertydata, datalength, bytesreturned) }
        })
    }

    fn KsMethod(
        &self,
        method: *const KSIDENTIFIER,
        methodlength: u32,
        methoddata: *mut c_void,
        datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        guarded("KsMethod", || {
            let ks = self.upstream_ks()?;
            unsafe { ks.KsMethod(method, methodlength, methoddata, datalength, bytesreturned) }
        })
    }

    fn KsEvent(
        &self,
        event: *const KSIDENTIFIER,
        eventlength: u32,
        eventdata: *mut c_void,
        datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        guarded("KsEvent", || {
            let ks = self.upstream_ks()?;
            unsafe { ks.KsEvent(event, eventlength, eventdata, datalength, bytesreturned) }
        })
    }
}

impl IMFSampleAllocatorControl_Impl for DeviceMft_Impl {
    fn SetDefaultAllocator(&self, dwoutputstreamid: u32, _pallocator: Ref<IUnknown>) -> Result<()> {
        dmlog::log(format!("SetDefaultAllocator stream={dwoutputstreamid} (ignored: samples are passed through)"));
        Ok(())
    }

    fn GetAllocatorUsage(
        &self,
        dwoutputstreamid: u32,
        pdwinputstreamid: *mut u32,
        peusage: *mut MFSampleAllocatorUsage,
    ) -> Result<()> {
        guarded("GetAllocatorUsage", || {
            let st = lock(&self.state);
            check(&st)?;
            if peusage.is_null() {
                return Err(E_POINTER.into());
            }
            let o = st.find_output(dwoutputstreamid).ok_or_else(|| mf_err(MF_E_INVALIDSTREAMNUMBER))?;
            if pdwinputstreamid.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe {
                *peusage = MFSampleAllocatorUsage_DoesNotAllocate;
                *pdwinputstreamid = st.inputs[st.outputs[o].in_idx].id;
            }
            Ok(())
        })
    }
}
