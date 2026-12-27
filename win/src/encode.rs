// H.264 and H.265 encoding with Media Foundation. Follows TailRemote's Encoder.cpp.
//
// Threads:
// - The caller's thread opens the encoder, submits frames and drops it.
// - The encoder thread ("encoder") takes the output and calls `on_frame`. Hardware encoders are
//   asynchronous: they send events, and this thread waits for those. The software encoder has no
//   events: this thread feeds it as well, so `submit` returns before the encoding is done.
// - Dropping shuts the encoder down on a helper thread ("encoder-stop"). When the driver has
//   stopped responding, both threads are left behind with everything they own.
//
// All of them are in the multithreaded COM apartment, see sys.rs.

use crate::convert::{create_texture, describe, even, staging_texture, texture_desc};
use crate::display::{has_video_support, multithread};
use crate::policy::{SampleClock, parameter_sets};
use crate::sys::{failed, finish_within, join_mta, raise_this_thread, wide};
use protocol::media::{EncodedFrame, VideoCodec, has_parameter_sets};
use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::E_UNEXPECTED;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_DEFAULT,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VT_I4, VT_UI4};
use windows::core::{GUID, Interface, PWSTR};

/// How long to wait for the driver to return from a call another thread made.
const BUSY_LIMIT: Duration = Duration::from_secs(2);
/// How long dropping waits for a running `on_frame`, and then for the driver.
const CALLBACK_LIMIT: Duration = Duration::from_secs(1);
const STOP_LIMIT: Duration = Duration::from_secs(2);
/// How long the helper thread that is left behind then still hopes for the driver.
const GIVE_UP_LIMIT: Duration = Duration::from_secs(30);
/// Input textures: made at the start, and at most.
const TEXTURES: (u32, u32) = (4, 16);
/// What the input textures are for. Upstream makes its own encoder textures with this flag and no
/// other (`createPoolTexture` in EncoderFrame.cpp).
const INPUT_BIND: u32 = D3D11_BIND_SHADER_RESOURCE.0 as u32;
/// Parameter sets stand in front of a keyframe, so only its beginning is searched for them.
const HEAD: usize = 4096;
/// Microsoft's H.264 encoder, which is part of Windows.
const SOFTWARE_H264: GUID = GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);

pub struct EncoderConfig {
    pub device: ID3D11Device,
    pub codec: VideoCodec,
    /// Use Windows' own H.264 encoder on the processor.
    pub software: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

/// What only the self-test changes, to learn more from one run. The default is what the program
/// uses.
#[derive(Clone, Copy, Default)]
pub(crate) struct Trial {
    /// A new input texture for every frame instead of the allocator's. Slow, but nothing can go
    /// wrong with using a texture again.
    pub fresh_textures: bool,
    /// The buffer size of a hardware encoder in bytes instead of in bits.
    pub buffer_in_bytes: bool,
}

/// Half a second of video, as the number an encoder is given for its buffer size. Upstream gives
/// hardware encoders bits. Microsoft's page for its own H.264 encoder says bytes; what drivers
/// make of it is for the self-test to show.
pub(crate) fn buffer_size(bitrate: u32, in_bytes: bool) -> u32 {
    (bitrate / if in_bytes { 16 } else { 2 }).max(1)
}

pub struct Encoder {
    /// None only while dropping.
    shared: Option<Arc<Shared>>,
    thread: Option<JoinHandle<()>>,
    context: ID3D11DeviceContext,
    /// Only for the software encoder: the texture the processor reads the picture from.
    staging: Option<ID3D11Texture2D>,
    name: String,
    width: u32,
    height: u32,
}

impl Encoder {
    /// `on_frame` is called on the encoder's thread, one frame at a time, and must return
    /// quickly. It is not called any more once the encoder has been dropped; should a call run
    /// for longer than a second, dropping does not wait for it to end.
    pub fn open(
        config: EncoderConfig,
        on_frame: Box<dyn Fn(EncodedFrame) + Send>,
    ) -> Result<Self, String> {
        Self::open_trial(config, Trial::default(), on_frame)
    }

    pub(crate) fn open_trial(
        config: EncoderConfig,
        trial: Trial,
        on_frame: Box<dyn Fn(EncodedFrame) + Send>,
    ) -> Result<Self, String> {
        let (width, height) = (config.width, config.height);
        if !even(width, height) {
            return Err(format!("video needs an even size, not {width}x{height}"));
        }
        if config.software && config.codec != VideoCodec::H264 {
            return Err("the software encoder only does H264".into());
        }
        if !config.software && !has_video_support(&config.device) {
            return Err(
                "this graphics card has no video support, so it cannot encode in hardware".into(),
            );
        }
        join_mta()?;
        start_media_foundation()?;
        multithread(&config.device)?;

        let (mft, name) = if config.software {
            find_software()?
        } else {
            find_hardware(&config.device, config.codec)?
        };
        let mut transform = Transform::new(mft)?;
        let output = match transform.prepare(&config, trial) {
            Ok(output) => output,
            Err(e) => {
                let mut error = format!("{name}: {e}");
                if !transform.profile.is_empty() {
                    error += &format!("; profile: {}", transform.profile);
                }
                // Often the reason why a later step failed.
                for refusal in transform.refused() {
                    error += &format!("; refused setting: {refusal}");
                }
                transform.stop_soon();
                return Err(error);
            }
        };

        let shared = Arc::new(Shared {
            asynchronous: transform.events.is_some(),
            transform,
            wanted_bitrate: AtomicU32::new(config.bitrate.max(1)),
            bitrate: AtomicU32::new(config.bitrate.max(1)),
            state: Mutex::new(State {
                clock: SampleClock::new(config.fps),
                credits: 0,
                waiting: None,
                error: None,
                stopping: false,
                calling_back: false,
                busy: false,
            }),
            changed: Condvar::new(),
        });
        let staging = config
            .software
            .then(|| staging_texture(&config.device, width, height))
            .transpose();
        // SAFETY: a plain call on a live interface.
        let context = unsafe { config.device.GetImmediateContext() }
            .map_err(|e| failed("GetImmediateContext", &e));
        let thread = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("encoder".into())
                .spawn(move || run(&shared, output, &*on_frame))
                .map_err(|e| format!("cannot start the encoder thread: {e}"))
        };
        match (staging, context, thread) {
            (Ok(staging), Ok(context), Ok(thread)) => Ok(Self {
                shared: Some(shared),
                thread: Some(thread),
                context,
                staging,
                name,
                width,
                height,
            }),
            (staging, context, thread) => {
                let error = staging.err().or(context.err());
                let (thread, no_thread) = match thread {
                    Ok(t) => (Some(t), None),
                    Err(e) => (None, Some(e)),
                };
                stop(shared, thread, None);
                Err(error.or(no_thread).unwrap_or_default())
            }
        }
    }

    fn shared(&self) -> &Shared {
        self.shared.as_deref().expect("only empty while dropping")
    }

    /// How many frames the encoder takes right now. Zero after an error.
    pub fn credits(&self) -> u32 {
        self.shared().lock().credits
    }

    /// Takes effect with the next submitted frame.
    pub fn set_bitrate(&self, bps: u32) {
        self.shared()
            .wanted_bitrate
            .store(bps.max(1), Ordering::Relaxed);
    }

    /// Hands a picture to the encoder. It is copied, so the texture may be reused at once; it
    /// must be NV12, of the encoder's size and from the encoder's device. Fails without a
    /// credit instead of waiting for one. When the encoder itself refuses the picture, `error`
    /// tells so from then on.
    pub fn submit(
        &self,
        nv12: &ID3D11Texture2D,
        captured_at: Instant,
        key: bool,
    ) -> Result<(), String> {
        let desc = describe(nv12);
        if (desc.Width, desc.Height, desc.Format) != (self.width, self.height, DXGI_FORMAT_NV12) {
            return Err(format!(
                "the encoder takes NV12 of {}x{}, not format {} of {}x{}",
                self.width, self.height, desc.Format.0, desc.Width, desc.Height
            ));
        }
        {
            let mut state = self.shared().lock();
            if let Some(error) = &state.error {
                return Err(error.clone());
            }
            if state.credits == 0 {
                return Err("the encoder takes no frame now".into());
            }
            state.credits -= 1;
        }
        let sample = match &self.staging {
            Some(staging) => self.copy_to_memory(nv12, staging),
            None => self.copy_to_texture(nv12),
        }
        // The encoder still waits for the frame it asked for.
        .inspect_err(|_| self.shared().add_credit())?;
        let (time, duration) = self.shared().lock().clock.stamp(captured_at);
        // SAFETY: plain calls on a sample that only this thread uses so far.
        unsafe { sample.SetSampleTime(time) }.map_err(|e| failed("SetSampleTime", &e))?;
        // SAFETY: as above.
        unsafe { sample.SetSampleDuration(duration) }
            .map_err(|e| failed("SetSampleDuration", &e))?;
        if self.shared().asynchronous {
            self.shared().feed(&sample, key).inspect_err(|e| {
                let mut state = self.shared().lock();
                state.credits = 0;
                state.error.get_or_insert_with(|| e.clone());
            })
        } else {
            self.shared().lock().waiting = Some(Input { sample, key });
            self.shared().changed.notify_all();
            Ok(())
        }
    }

    /// The name the encoder's maker gave it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Why the encoder stopped working. It has to be replaced then.
    pub fn error(&self) -> Option<String> {
        self.shared().lock().error.clone()
    }

    /// The settings the driver refused, for the self-test.
    pub(crate) fn refused(&self) -> Vec<String> {
        self.shared().transform.refused()
    }

    /// Which profile the encoder accepted and why it refused others, for the self-test.
    pub(crate) fn profile(&self) -> &str {
        &self.shared().transform.profile
    }

    /// The buffer size the driver says it uses, for the self-test.
    pub(crate) fn reported_buffer_size(&self) -> Result<u32, String> {
        let _turn = self.shared().working_turn()?;
        let settings = self.shared().transform.settings.as_ref();
        let settings = settings.ok_or("the encoder has no settings")?;
        // SAFETY: the pointer is to a constant; the result owns what it holds.
        let value = unsafe { settings.GetValue(&CODECAPI_AVEncCommonBufferSize) }
            .map_err(|e| failed("GetValue", &e))?;
        if !matches!(value.vt(), VT_UI4 | VT_I4) {
            return Err(format!("GetValue gave type {}", value.vt().0));
        }
        // SAFETY: both types are 32 bits in the same place of the union.
        Ok(unsafe { value.Anonymous.Anonymous.Anonymous.ulVal })
    }

    /// A sample with a texture of its own that nothing uses again.
    fn fresh_sample(&self) -> Result<IMFSample, String> {
        // SAFETY: a plain call on a live interface; the result owns its reference.
        let device = unsafe { self.context.GetDevice() }.map_err(|e| failed("GetDevice", &e))?;
        let desc = texture_desc(self.width, self.height, DXGI_FORMAT_NV12, INPUT_BIND);
        let texture = create_texture(&device, &desc)?;
        // SAFETY: the id is that of the texture's type, and it has only subresource 0. The buffer
        // takes its own reference.
        let buffer =
            unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, 0, false) }
                .map_err(|e| failed("MFCreateDXGISurfaceBuffer", &e))?;
        // SAFETY: a plain call; the result owns its reference.
        let sample = unsafe { MFCreateSample() }.map_err(|e| failed("MFCreateSample", &e))?;
        // SAFETY: a plain call on live interfaces; the sample takes its own reference.
        unsafe { sample.AddBuffer(&buffer) }.map_err(|e| failed("AddBuffer", &e))?;
        Ok(sample)
    }

    /// Copies the picture into a texture for the encoder.
    fn copy_to_texture(&self, nv12: &ID3D11Texture2D) -> Result<IMFSample, String> {
        let sample = match &self.shared().transform.allocator {
            Some(allocator) => {
                // SAFETY: a plain call on an initialised allocator. It fails when all textures
                // are in use instead of waiting for one.
                unsafe { allocator.AllocateSample() }.map_err(|e| failed("AllocateSample", &e))?
            }
            None => self.fresh_sample()?,
        };
        // SAFETY: a plain call on a live interface; both kinds of sample have one buffer.
        let buffer =
            unsafe { sample.GetBufferByIndex(0) }.map_err(|e| failed("GetBufferByIndex", &e))?;
        let dxgi: IMFDXGIBuffer = buffer.cast().map_err(|e| failed("IMFDXGIBuffer", &e))?;
        let mut raw = null_mut();
        // SAFETY: the interface id is that of the type made from the pointer below, and `raw` is
        // a live local.
        unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }
            .map_err(|e| failed("GetResource", &e))?;
        if raw.is_null() {
            return Err("GetResource gave no texture".into());
        }
        // SAFETY: GetResource succeeded, so `raw` is an ID3D11Texture2D with a reference that is
        // now ours.
        let texture = unsafe { ID3D11Texture2D::from_raw(raw) };
        // SAFETY: a plain call on a live interface.
        let index =
            unsafe { dxgi.GetSubresourceIndex() }.map_err(|e| failed("GetSubresourceIndex", &e))?;
        // SAFETY: both textures belong to this context's device: the allocator got it through
        // the device manager, and a fresh texture is made on it. In Direct3D 11 one NV12
        // subresource holds both planes, and no box means the whole picture, which has the size
        // checked in `submit`.
        unsafe {
            self.context
                .CopySubresourceRegion(&texture, index, 0, 0, 0, nv12, 0, None);
        }
        // Some encoders look at the length, which is zero in a fresh buffer.
        if let Ok(plane) = buffer.cast::<IMF2DBuffer>() {
            // SAFETY: plain calls on live interfaces of the same buffer.
            unsafe {
                if let Ok(length) = plane.GetContiguousLength() {
                    let _ = buffer.SetCurrentLength(length);
                }
            }
        }
        Ok(sample)
    }

    /// Copies the picture to ordinary memory, for the software encoder.
    fn copy_to_memory(
        &self,
        nv12: &ID3D11Texture2D,
        staging: &ID3D11Texture2D,
    ) -> Result<IMFSample, String> {
        let (row, rows) = (self.width as usize, self.height as usize * 3 / 2);
        let length = (row * rows) as u32;
        // SAFETY: plain calls; the results own their references.
        let sample = unsafe { MFCreateSample() }.map_err(|e| failed("MFCreateSample", &e))?;
        // SAFETY: as above.
        let buffer = unsafe { MFCreateMemoryBuffer(length) }
            .map_err(|e| failed("MFCreateMemoryBuffer", &e))?;

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures belong to this context's device and have the same size, format
        // and single level.
        unsafe { self.context.CopyResource(staging, nv12) };
        // SAFETY: a staging texture made for reading, with one subresource; `mapped` is a live
        // local. It waits for the copy above.
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|e| failed("Map", &e))?;
        let mut target = null_mut();
        // SAFETY: `target` is a live local.
        let locked = unsafe { buffer.Lock(&mut target, None, None) };
        if locked.is_ok() {
            let source = mapped.pData.cast::<u8>().cast_const();
            for y in 0..rows {
                // SAFETY: mapped NV12 is height * 3 / 2 rows of RowPitch bytes, chroma straight
                // after luma, and RowPitch is at least the width. The buffer was made for
                // exactly `rows` rows of `row` bytes. The two never overlap.
                unsafe {
                    source
                        .add(y * mapped.RowPitch as usize)
                        .copy_to_nonoverlapping(target.add(y * row), row);
                }
            }
            // SAFETY: balances the Lock above; `target` is not used any more.
            let _ = unsafe { buffer.Unlock() };
        }
        // SAFETY: balances the Map above; `mapped` is not used any more.
        unsafe { self.context.Unmap(staging, 0) };
        locked.map_err(|e| failed("IMFMediaBuffer.Lock", &e))?;
        // SAFETY: the buffer is `length` bytes long.
        unsafe { buffer.SetCurrentLength(length) }.map_err(|e| failed("SetCurrentLength", &e))?;
        // SAFETY: a plain call on live interfaces; the sample takes its own reference.
        unsafe { sample.AddBuffer(&buffer) }.map_err(|e| failed("AddBuffer", &e))?;
        Ok(sample)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.take() {
            stop(shared, self.thread.take(), Some(self.context.clone()));
        }
    }
}

/// Ends the encoder. Returns after about three seconds at the latest. The caller gives up its
/// reference, so that the final release of the encoder happens on the helper thread too.
fn stop(shared: Arc<Shared>, thread: Option<JoinHandle<()>>, context: Option<ID3D11DeviceContext>) {
    {
        let mut state = shared.lock();
        state.stopping = true;
        state.credits = 0;
        state.waiting = None;
        shared.changed.notify_all();
        // No callback starts from now on. One that is running gets time to end.
        let _ = shared
            .changed
            .wait_timeout_while(state, CALLBACK_LIMIT, |s| s.calling_back);
    }
    finish_within(STOP_LIMIT, "encoder-stop", move || {
        // When the driver never returns from a call, it must not get another one. Everything
        // stays as it is then.
        let Ok(turn) = shared.turn(GIVE_UP_LIMIT) else {
            return;
        };
        shared.transform.shut_down();
        drop(turn);
        // The shutdown wakes the encoder thread. If it does not, only this helper waits here.
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        if let Some(allocator) = &shared.transform.allocator {
            // SAFETY: a plain call; the encoder has let go of its samples.
            let _ = unsafe { allocator.UninitializeSampleAllocator() };
        }
        if let Some(context) = context {
            // Direct3D frees textures only when it sends commands to the card.
            // SAFETY: a plain call on a live interface.
            unsafe { context.Flush() };
        }
    });
}

/// What the caller's thread and the encoder's thread both use.
struct Shared {
    transform: Transform,
    asynchronous: bool,
    wanted_bitrate: AtomicU32,
    /// What the encoder was last told. Only changed while holding a `Turn`.
    bitrate: AtomicU32,
    state: Mutex<State>,
    /// Notified after every change of the state that something can wait for.
    changed: Condvar,
}

struct State {
    clock: SampleClock,
    credits: u32,
    /// The next picture for the software encoder.
    waiting: Option<Input>,
    error: Option<String>,
    stopping: bool,
    calling_back: bool,
    /// Some thread is inside a call to the encoder.
    busy: bool,
}

struct Input {
    sample: IMFSample,
    key: bool,
}

// SAFETY: a sample that `submit` has filled and hands to the encoder thread, which is the only one
// to use it from then on. Media Foundation objects may be used from any thread of the
// multithreaded apartment, see `Transform`.
unsafe impl Send for Input {}

/// The right to call the encoder. One thread has it at a time.
struct Turn<'a>(&'a Shared);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.lock().busy = false;
        self.0.changed.notify_all();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing that can panic runs while the lock is held, so the state is never half changed.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until no other thread is inside a call to the encoder.
    fn turn(&self, limit: Duration) -> Result<Turn<'_>, String> {
        let (mut state, _) = self
            .changed
            .wait_timeout_while(self.lock(), limit, |s| s.busy)
            .unwrap_or_else(PoisonError::into_inner);
        if state.busy {
            return Err("the video driver has stopped responding".into());
        }
        state.busy = true;
        Ok(Turn(self))
    }

    /// The turn for everything but the shutdown, after which the encoder must not be called.
    fn working_turn(&self) -> Result<Turn<'_>, String> {
        let turn = self.turn(BUSY_LIMIT)?;
        if self.stopping() {
            return Err("the encoder is closing".into());
        }
        Ok(turn)
    }

    /// Gives one sample to the encoder.
    fn feed(&self, sample: &IMFSample, key: bool) -> Result<(), String> {
        let _turn = self.working_turn()?;
        let transform = &self.transform;
        let bitrate = self.wanted_bitrate.load(Ordering::Relaxed);
        if self.bitrate.swap(bitrate, Ordering::Relaxed) != bitrate {
            transform.set_bitrate(bitrate);
        }
        if key {
            transform.set("keyframe", &CODECAPI_AVEncVideoForceKeyFrame, 1u32);
        }
        // SAFETY: the sample is complete and the encoder has asked for one; it takes its own
        // reference.
        unsafe { transform.mft.ProcessInput(transform.input_id, sample, 0) }
            .map_err(|e| failed("ProcessInput", &e))
    }

    fn deliver(&self, frame: EncodedFrame, on_frame: &dyn Fn(EncodedFrame)) {
        {
            let mut state = self.lock();
            if state.stopping {
                return;
            }
            state.calling_back = true;
        }
        on_frame(frame);
        self.lock().calling_back = false;
        self.changed.notify_all();
    }

    fn stopping(&self) -> bool {
        self.lock().stopping
    }

    fn add_credit(&self) {
        let mut state = self.lock();
        if !state.stopping && state.error.is_none() {
            state.credits += 1;
        }
    }
}

/// The encoder thread.
fn run(shared: &Shared, mut output: Output, on_frame: &dyn Fn(EncodedFrame)) {
    /// Whatever ends the thread, a panic in `on_frame` included, nobody may go on waiting for it.
    struct Ended<'a>(&'a Shared);
    impl Drop for Ended<'_> {
        fn drop(&mut self) {
            let mut state = self.0.lock();
            state.credits = 0;
            state.calling_back = false;
            if !state.stopping && state.error.is_none() {
                state.error = Some("the encoder thread ended".into());
            }
            drop(state);
            self.0.changed.notify_all();
        }
    }
    let _ended = Ended(shared);
    raise_this_thread();
    let result = match &shared.transform.events {
        Some(events) => follow_events(shared, events, &mut output, on_frame),
        None => feed_and_drain(shared, &mut output, on_frame),
    };
    if let Err(e) = result {
        shared.lock().error.get_or_insert(e);
    }
}

/// For encoders that say themselves when they want input and when they have output.
fn follow_events(
    shared: &Shared,
    events: &IMFMediaEventGenerator,
    output: &mut Output,
    on_frame: &dyn Fn(EncodedFrame),
) -> Result<(), String> {
    loop {
        // SAFETY: a plain call on a live interface. It blocks until there is an event or until
        // `shut_down` closes the event queue, which `stop` always does.
        let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NONE) } {
            Ok(event) => event,
            Err(_) if shared.stopping() => return Ok(()),
            Err(e) => return Err(failed("GetEvent", &e)),
        };
        // SAFETY: a plain call on a live interface.
        let kind = unsafe { event.GetType() }.map_err(|e| failed("IMFMediaEvent.GetType", &e))?;
        let kind = MF_EVENT_TYPE(kind as i32);
        if kind == METransformNeedInput {
            shared.add_credit();
        } else if kind == METransformHaveOutput {
            if shared.stopping() {
                continue;
            }
            if let Some(frame) = output.take(shared)? {
                shared.deliver(frame, on_frame);
            }
        } else if kind == MEError {
            // SAFETY: a plain call on a live interface.
            let status =
                unsafe { event.GetStatus() }.map_err(|e| failed("IMFMediaEvent.GetStatus", &e))?;
            return Err(failed("the encoder", &status.into()));
        }
    }
}

/// For encoders that work inside the calls: one picture in, everything out.
fn feed_and_drain(
    shared: &Shared,
    output: &mut Output,
    on_frame: &dyn Fn(EncodedFrame),
) -> Result<(), String> {
    loop {
        shared.add_credit();
        let input = {
            // Ends with the next picture or with `stop`.
            let mut state = shared
                .changed
                .wait_while(shared.lock(), |s| s.waiting.is_none() && !s.stopping)
                .unwrap_or_else(PoisonError::into_inner);
            match state.waiting.take() {
                Some(input) if !state.stopping => input,
                _ => return Ok(()),
            }
        };
        shared.feed(&input.sample, input.key)?;
        while let Some(frame) = output.take(shared)? {
            shared.deliver(frame, on_frame);
        }
    }
}

/// The encoder thread's side of the output.
struct Output {
    codec: VideoCodec,
    provides_samples: bool,
    size: u32,
    /// The parameter sets of the latest keyframe that had some.
    sets: Vec<u8>,
    /// The type changed, so one announced output may turn out not to be there.
    type_changed: bool,
}

impl Output {
    fn new(transform: &Transform, codec: VideoCodec) -> Result<Self, String> {
        let mut output = Self {
            codec,
            provides_samples: false,
            size: 0,
            sets: Vec::new(),
            type_changed: false,
        };
        output.refresh(transform)?;
        Ok(output)
    }

    /// Asks again who provides the output samples. Needed after every change of the type.
    fn refresh(&mut self, transform: &Transform) -> Result<(), String> {
        // SAFETY: a plain call on a live interface; the struct is returned by value.
        let info = unsafe { transform.mft.GetOutputStreamInfo(transform.output_id) }
            .map_err(|e| failed("GetOutputStreamInfo", &e))?;
        let provides =
            MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
        self.provides_samples = info.dwFlags & provides as u32 != 0;
        // Some encoders give a size that is too small for a large keyframe.
        self.size = info.cbSize.max(1024 * 1024);
        Ok(())
    }

    /// Takes one frame out of the encoder. None when it has none.
    fn take(&mut self, shared: &Shared) -> Result<Option<EncodedFrame>, String> {
        let transform = &shared.transform;
        let (sample, encoded_at) = {
            let _turn = shared.working_turn()?;
            match self.process(transform)? {
                Some(sample) => (sample, Instant::now()),
                None => return Ok(None),
            }
        };
        // SAFETY: a plain call on a live interface. Without a time any input matches.
        let time = unsafe { sample.GetSampleTime() }.unwrap_or(-1);
        let captured_at = shared.lock().clock.take(time).unwrap_or(encoded_at);
        // SAFETY: a plain call on a live interface. The attribute is missing on ordinary frames.
        let key = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
        let mut data = read(&sample)?;
        if key {
            data = self.with_parameter_sets(shared, data)?;
        }
        Ok(Some(EncodedFrame {
            codec: self.codec,
            data,
            key,
            captured_at,
            encoded_at,
        }))
    }

    /// The caller holds the turn.
    fn process(&mut self, transform: &Transform) -> Result<Option<IMFSample>, String> {
        let mut changed = false;
        loop {
            let ours = if self.provides_samples {
                None
            } else {
                Some(empty_sample(self.size)?)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: transform.output_id,
                pSample: ManuallyDrop::new(ours),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            // SAFETY: one buffer for the encoder's one output stream. It has a sample exactly
            // when the encoder does not bring its own.
            let result = unsafe { transform.mft.ProcessOutput(0, &mut buffers, &mut status) };
            let [buffer] = buffers;
            // Both references are ours now, whether we or the encoder put them there.
            drop(ManuallyDrop::into_inner(buffer.pEvents));
            let sample = ManuallyDrop::into_inner(buffer.pSample);
            let error = match result {
                Ok(()) => return Ok(sample),
                Err(e) => e,
            };
            match error.code() {
                MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                MF_E_TRANSFORM_STREAM_CHANGE if !changed => {
                    changed = true;
                    self.type_changed = true;
                    // SAFETY: a plain call on a live interface; the result owns its reference.
                    let new =
                        unsafe { transform.mft.GetOutputAvailableType(transform.output_id, 0) }
                            .map_err(|e| failed("GetOutputAvailableType", &e))?;
                    // SAFETY: the type is the one the encoder just offered.
                    unsafe { transform.mft.SetOutputType(transform.output_id, &new, 0) }
                        .map_err(|e| failed("SetOutputType after a change", &e))?;
                    self.refresh(transform)?;
                }
                // An asynchronous encoder may announce the output again after the change. Then
                // either the try right now or the one after the next event comes too often.
                E_UNEXPECTED if self.type_changed => {
                    self.type_changed = false;
                    return Ok(None);
                }
                _ => return Err(failed("ProcessOutput", &error)),
            }
        }
    }

    /// Puts the parameter sets in front of a keyframe that came without them.
    fn with_parameter_sets(&mut self, shared: &Shared, data: Vec<u8>) -> Result<Vec<u8>, String> {
        let head = &data[..data.len().min(HEAD)];
        if has_parameter_sets(self.codec, head) {
            self.sets = parameter_sets(self.codec, head);
            return Ok(data);
        }
        let from_type = {
            let _turn = shared.working_turn()?;
            shared.transform.sequence_header().unwrap_or_default()
        };
        let sets = [&from_type, &self.sets]
            .into_iter()
            .find(|s| has_parameter_sets(self.codec, s));
        Ok(match sets {
            Some(sets) => [sets, data.as_slice()].concat(),
            // Nothing to add. The self-test reports such a keyframe.
            None => data,
        })
    }
}

fn empty_sample(size: u32) -> Result<IMFSample, String> {
    // SAFETY: plain calls; the results own their references.
    let sample = unsafe { MFCreateSample() }.map_err(|e| failed("MFCreateSample", &e))?;
    // SAFETY: as above.
    let buffer =
        unsafe { MFCreateMemoryBuffer(size) }.map_err(|e| failed("MFCreateMemoryBuffer", &e))?;
    // SAFETY: a plain call on live interfaces; the sample takes its own reference.
    unsafe { sample.AddBuffer(&buffer) }.map_err(|e| failed("AddBuffer", &e))?;
    Ok(sample)
}

fn read(sample: &IMFSample) -> Result<Vec<u8>, String> {
    // SAFETY: a plain call on a live interface; the result owns its reference.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|e| failed("ConvertToContiguousBuffer", &e))?;
    let (mut start, mut length) = (null_mut(), 0);
    // SAFETY: both pointers are to live locals.
    unsafe { buffer.Lock(&mut start, None, Some(&mut length)) }
        .map_err(|e| failed("IMFMediaBuffer.Lock", &e))?;
    let data = if start.is_null() {
        Vec::new()
    } else {
        // SAFETY: while the buffer is locked, `start` points at `length` readable bytes. They
        // are copied before the Unlock.
        unsafe { std::slice::from_raw_parts(start, length as usize) }.to_vec()
    };
    // SAFETY: balances the Lock above.
    let _ = unsafe { buffer.Unlock() };
    Ok(data)
}

/// The Media Foundation encoder with everything that belongs to it.
struct Transform {
    mft: IMFTransform,
    /// Only for asynchronous encoders, together with `shutdown`.
    events: Option<IMFMediaEventGenerator>,
    shutdown: Option<IMFShutdown>,
    settings: Option<ICodecAPI>,
    /// Only for hardware encoders.
    manager: Option<IMFDXGIDeviceManager>,
    /// Only for hardware encoders. None in a trial with fresh textures.
    allocator: Option<IMFVideoSampleAllocatorEx>,
    input_id: u32,
    output_id: u32,
    profile: String,
    /// Name and error of each setting that was refused.
    refused: Mutex<Vec<(&'static str, String)>>,
}

// SAFETY: "All Media Foundation components must be thread-safe" and transforms must live in the
// multithreaded apartment ("Media Foundation and COM"), where any thread may use an interface
// pointer without marshalling. All threads of this program are in that apartment: `join_mta` puts
// them there, `open` checks the caller's, and nothing here ever joins another one.
unsafe impl Send for Transform {}
// SAFETY: as above. On top of that, calls to the encoder itself are made one at a time while
// holding a `Turn`; only GetEvent, which exists to wait beside other calls, runs next to them.
unsafe impl Sync for Transform {}

impl Transform {
    fn new(mft: IMFTransform) -> Result<Self, String> {
        // SAFETY: a plain call on a live interface. An encoder without attributes is synchronous.
        let attributes = unsafe { mft.GetAttributes() }.ok();
        let asynchronous = attributes
            .as_ref()
            // SAFETY: a plain call on a live interface. A missing attribute is an error.
            .is_some_and(|a| unsafe { a.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0);
        let (mut events, mut shutdown) = (None, None);
        if let Some(attributes) = attributes.filter(|_| asynchronous) {
            // Tells the encoder that we follow its events; every call fails without it.
            // SAFETY: a plain call on a live interface.
            unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
                .map_err(|e| failed("MF_TRANSFORM_ASYNC_UNLOCK", &e))?;
            events = Some(
                mft.cast()
                    .map_err(|e| failed("IMFMediaEventGenerator", &e))?,
            );
            shutdown = Some(mft.cast().map_err(|e| failed("IMFShutdown", &e))?);
        }
        let (mut input_id, mut output_id) = (0, 0);
        let (mut inputs, mut outputs) = (0, 0);
        // SAFETY: both pointers are to live locals.
        if unsafe { mft.GetStreamCount(&mut inputs, &mut outputs) }.is_ok()
            && inputs > 0
            && outputs > 0
        {
            let mut input_ids = vec![0; inputs as usize];
            let mut output_ids = vec![0; outputs as usize];
            // SAFETY: both arrays have the length the encoder just gave. It is an error when the
            // ids are simply 0, 1 and so on.
            if unsafe { mft.GetStreamIDs(&mut input_ids, &mut output_ids) }.is_ok() {
                (input_id, output_id) = (input_ids[0], output_ids[0]);
            }
        }
        Ok(Self {
            settings: mft.cast().ok(),
            mft,
            events,
            shutdown,
            manager: None,
            allocator: None,
            input_id,
            output_id,
            profile: String::new(),
            refused: Mutex::default(),
        })
    }

    /// Everything between finding the encoder and its first event.
    fn prepare(&mut self, config: &EncoderConfig, trial: Trial) -> Result<Output, String> {
        if !config.software {
            self.attach_device(&config.device)?;
        }
        let fps = config.fps.max(1);
        let bitrate = config.bitrate.max(1);
        let keyframe_interval = match config.codec {
            VideoCodec::H265 => fps.saturating_mul(240).min(7200),
            VideoCodec::H264 => fps.saturating_mul(4),
        };
        let cbr = eAVEncCommonRateControlMode_CBR.0 as u32;
        self.set("rate control", &CODECAPI_AVEncCommonRateControlMode, cbr);
        self.set(
            "buffer size",
            &CODECAPI_AVEncCommonBufferSize,
            buffer_size(bitrate, config.software || trial.buffer_in_bytes),
        );
        self.set_bitrate(bitrate);
        self.set("low latency", &CODECAPI_AVLowLatencyMode, true);
        self.set("B-frames", &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32);
        self.set(
            "keyframe interval",
            &CODECAPI_AVEncMPVGOPSize,
            keyframe_interval,
        );
        self.set("speed", &CODECAPI_AVEncCommonQualityVsSpeed, 50u32);

        self.set_types(config, trial, fps, bitrate)?;

        // Setting the types makes some encoders forget these.
        self.set("rate control", &CODECAPI_AVEncCommonRateControlMode, cbr);
        self.set("low latency", &CODECAPI_AVLowLatencyMode, true);
        self.set_bitrate(bitrate);

        let output = Output::new(self, config.codec)?;
        self.message("BEGIN_STREAMING", MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        self.message("START_OF_STREAM", MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Ok(output)
    }

    /// Lets a hardware encoder read textures of our device.
    fn attach_device(&mut self, device: &ID3D11Device) -> Result<(), String> {
        let (mut token, mut manager) = (0, None);
        // SAFETY: both pointers are to live locals; `manager` receives an owned reference.
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
            .map_err(|e| failed("MFCreateDXGIDeviceManager", &e))?;
        let manager = manager.ok_or("MFCreateDXGIDeviceManager gave no manager")?;
        // SAFETY: the token is the one that came with this manager.
        unsafe { manager.ResetDevice(device, token) }.map_err(|e| failed("ResetDevice", &e))?;
        self.message(
            "SET_D3D_MANAGER",
            MFT_MESSAGE_SET_D3D_MANAGER,
            // The encoder takes its own reference; ours lives in `self`.
            manager.as_raw() as usize,
        )?;
        self.manager = Some(manager);
        Ok(())
    }

    /// The output type has to come first: it decides which input types are allowed.
    fn set_types(
        &mut self,
        config: &EncoderConfig,
        trial: Trial,
        fps: u32,
        bitrate: u32,
    ) -> Result<(), String> {
        let (subtype, profiles) = match config.codec {
            VideoCodec::H264 => (
                MFVideoFormat_H264,
                [
                    ("High", eAVEncH264VProfile_High.0),
                    ("Main", eAVEncH264VProfile_Main.0),
                    ("Constrained Baseline", eAVEncH264VProfile_ConstrainedBase.0),
                ]
                .as_slice(),
            ),
            VideoCodec::H265 => (
                MFVideoFormat_HEVC,
                [("Main", eAVEncH265VProfile_Main_420_8.0)].as_slice(),
            ),
        };
        let output = video_type(config, fps, &subtype)?;
        // SAFETY: a plain call on a live interface.
        unsafe { output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate) }
            .map_err(|e| failed("MF_MT_AVG_BITRATE", &e))?;
        let try_profile = |profile: Option<i32>| {
            // SAFETY: plain calls on live interfaces; the encoder copies what it needs from the
            // type.
            unsafe {
                match profile {
                    Some(p) => output.SetUINT32(&MF_MT_MPEG2_PROFILE, p as u32)?,
                    None => output.DeleteItem(&MF_MT_MPEG2_PROFILE)?,
                }
                self.mft.SetOutputType(self.output_id, &output, 0)
            }
        };
        // At the end without a profile, so the encoder can choose.
        let profiles = profiles.iter().map(|(name, p)| (*name, Some(*p)));
        let mut accepted = None;
        let mut errors = Vec::new();
        for (name, profile) in profiles.chain([("the encoder's own choice", None)]) {
            match try_profile(profile) {
                Ok(()) => {
                    accepted = Some(name);
                    break;
                }
                Err(e) => errors.push(format!("{name}: {}", failed("SetOutputType", &e))),
            }
        }
        let errors = errors.join("; ");
        self.profile = match accepted {
            Some(name) if errors.is_empty() => name.into(),
            Some(name) => format!("{name} (refused {errors})"),
            None => return Err(format!("the encoder accepts no profile: {errors}")),
        };

        let input = video_type(config, fps, &MFVideoFormat_NV12)?;
        // SAFETY: a plain call on live interfaces.
        unsafe { self.mft.SetInputType(self.input_id, &input, 0) }
            .map_err(|e| failed("SetInputType", &e))?;
        if let Some(manager) = self.manager.as_ref().filter(|_| !trial.fresh_textures) {
            self.allocator = Some(allocator(manager, &input)?);
        }
        Ok(())
    }

    fn set_bitrate(&self, bps: u32) {
        self.set("mean bitrate", &CODECAPI_AVEncCommonMeanBitRate, bps);
        self.set("maximum bitrate", &CODECAPI_AVEncCommonMaxBitRate, bps);
    }

    /// Changes one setting. Drivers differ in what they support, so a refusal is only noted.
    fn set(&self, name: &'static str, setting: &GUID, value: impl Into<VARIANT>) {
        let value = value.into();
        let error = match &self.settings {
            // SAFETY: both pointers are to live values; the encoder copies the value.
            Some(api) => unsafe { api.SetValue(setting, &value) }
                .err()
                .map(|e| failed("SetValue", &e)),
            None => Some("the encoder has no settings".into()),
        };
        let mut refused = self.refused.lock().unwrap_or_else(PoisonError::into_inner);
        // Only the latest attempt counts.
        refused.retain(|(n, _)| *n != name);
        if let Some(error) = error {
            refused.push((name, error));
        }
    }

    fn refused(&self) -> Vec<String> {
        let refused = self.refused.lock().unwrap_or_else(PoisonError::into_inner);
        refused.iter().map(|(n, e)| format!("{n}: {e}")).collect()
    }

    fn message(&self, name: &str, kind: MFT_MESSAGE_TYPE, value: usize) -> Result<(), String> {
        // SAFETY: `value` is 0, or a pointer to a live device manager for SET_D3D_MANAGER.
        unsafe { self.mft.ProcessMessage(kind, value) }
            .map_err(|e| failed(&format!("ProcessMessage {name}"), &e))
    }

    /// The parameter sets, when the encoder gives them only through the type.
    fn sequence_header(&self) -> Option<Vec<u8>> {
        // SAFETY: plain calls on live interfaces; the buffer has the length just asked for.
        unsafe {
            let current = self.mft.GetOutputCurrentType(self.output_id).ok()?;
            let size = current.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
            let mut header = vec![0; size as usize];
            current
                .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)
                .ok()?;
            Some(header)
        }
    }

    /// The last calls to the encoder. Errors no longer matter.
    fn shut_down(&self) {
        let _ = self.message("END_OF_STREAM", MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        let _ = self.message("FLUSH", MFT_MESSAGE_COMMAND_FLUSH, 0);
        let _ = self.message("END_STREAMING", MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        if self.manager.is_some() {
            let _ = self.message("SET_D3D_MANAGER", MFT_MESSAGE_SET_D3D_MANAGER, 0);
        }
        if let Some(shutdown) = &self.shutdown {
            // Closes the event queue, which ends a waiting GetEvent.
            // SAFETY: a plain call on a live interface.
            let _ = unsafe { shutdown.Shutdown() };
        }
    }

    /// Shuts down an encoder that never got as far as having a thread.
    fn stop_soon(self) {
        finish_within(STOP_LIMIT, "encoder-stop", move || self.shut_down());
    }
}

/// What the input and the output type have in common.
fn video_type(config: &EncoderConfig, fps: u32, subtype: &GUID) -> Result<IMFMediaType, String> {
    let pair = |high: u32, low: u32| u64::from(high) << 32 | u64::from(low);
    // SAFETY: plain calls; the type is new and only used here.
    unsafe {
        let kind = MFCreateMediaType().map_err(|e| failed("MFCreateMediaType", &e))?;
        let fill = || {
            kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            kind.SetUINT64(&MF_MT_FRAME_SIZE, pair(config.width, config.height))?;
            kind.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
            kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
            kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            kind.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            kind.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            kind.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            kind.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
        };
        fill().map_err(|e: windows::core::Error| failed("filling the media type", &e))?;
        Ok(kind)
    }
}

/// A supply of NV12 textures that come back by themselves once the encoder has read them.
fn allocator(
    manager: &IMFDXGIDeviceManager,
    input: &IMFMediaType,
) -> Result<IMFVideoSampleAllocatorEx, String> {
    let mut raw = null_mut();
    // SAFETY: the interface id is that of the type made from the pointer below, and `raw` is a
    // live local.
    unsafe { MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw) }
        .map_err(|e| failed("MFCreateVideoSampleAllocatorEx", &e))?;
    if raw.is_null() {
        return Err("MFCreateVideoSampleAllocatorEx gave no allocator".into());
    }
    // SAFETY: the call succeeded, so `raw` is that interface with a reference that is now ours.
    let allocator = unsafe { IMFVideoSampleAllocatorEx::from_raw(raw) };
    // SAFETY: a plain call on live interfaces. It has to come before the initialisation.
    unsafe { allocator.SetDirectXManager(manager) }.map_err(|e| failed("SetDirectXManager", &e))?;
    let attributes = new_attributes(3)?;
    let values = [
        (&MF_SA_BUFFERS_PER_SAMPLE, 1),
        (&MF_SA_D3D11_USAGE, D3D11_USAGE_DEFAULT.0 as u32),
        (&MF_SA_D3D11_BINDFLAGS, INPUT_BIND),
    ];
    for (key, value) in values {
        // SAFETY: a plain call on a live interface.
        unsafe { attributes.SetUINT32(key, value) }.map_err(|e| failed("SetUINT32", &e))?;
    }
    let (initial, maximum) = TEXTURES;
    // SAFETY: a plain call on live interfaces; the type is complete NV12.
    unsafe { allocator.InitializeSampleAllocatorEx(initial, maximum, &attributes, input) }
        .map_err(|e| failed("InitializeSampleAllocatorEx", &e))?;
    Ok(allocator)
}

fn new_attributes(count: u32) -> Result<IMFAttributes, String> {
    let mut attributes = None;
    // SAFETY: the pointer is to a live local that receives an owned reference.
    unsafe { MFCreateAttributes(&mut attributes, count) }
        .map_err(|e| failed("MFCreateAttributes", &e))?;
    attributes.ok_or("MFCreateAttributes gave no attributes".into())
}

/// Once for the whole program. Never undone, because a thread that was left behind may still be
/// inside Media Foundation.
fn start_media_foundation() -> Result<(), String> {
    static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
    STARTED
        .get_or_init(|| {
            // SAFETY: a plain call with constants.
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|e| failed("MFStartup", &e))
        })
        .clone()
}

/// The hardware encoder of the card the device is on.
fn find_hardware(
    device: &ID3D11Device,
    codec: VideoCodec,
) -> Result<(IMFTransform, String), String> {
    let dxgi: IDXGIDevice = device.cast().map_err(|e| failed("IDXGIDevice", &e))?;
    // SAFETY: plain calls on live interfaces.
    let luid = unsafe { dxgi.GetAdapter().and_then(|a| a.GetDesc()) }
        .map_err(|e| failed("IDXGIAdapter.GetDesc", &e))?
        .AdapterLuid;
    // A LUID in memory: the low part, then the high part.
    let mut id = [0; 8];
    id[..4].copy_from_slice(&luid.LowPart.to_ne_bytes());
    id[4..].copy_from_slice(&luid.HighPart.to_ne_bytes());
    let attributes = new_attributes(1)?;
    // SAFETY: a plain call on a live interface; the bytes are copied.
    unsafe { attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &id) }
        .map_err(|e| failed("MFT_ENUM_ADAPTER_LUID", &e))?;

    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = output_info(codec);
    let (mut list, mut count) = (null_mut(), 0);
    // SAFETY: all pointers are to live locals; `list` receives an array that `activate_first`
    // frees.
    unsafe {
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &attributes,
            &mut list,
            &mut count,
        )
    }
    .map_err(|e| failed("MFTEnum2", &e))?;
    // SAFETY: straight from a successful enumeration.
    unsafe { activate_first(list, count) }?.ok_or(format!(
        "this graphics card has no {} encoder",
        codec.as_str()
    ))
}

fn find_software() -> Result<(IMFTransform, String), String> {
    let output = output_info(VideoCodec::H264);
    let (mut list, mut count) = (null_mut(), 0);
    // SAFETY: as in `find_hardware`.
    let found = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            &mut list,
            &mut count,
        )
    };
    if found.is_ok() {
        // SAFETY: straight from a successful enumeration.
        if let Ok(Some(encoder)) = unsafe { activate_first(list, count) } {
            return Ok(encoder);
        }
    }
    // SAFETY: the class id is a constant and the thread is in an apartment, see `open`.
    let mft = unsafe { CoCreateInstance(&SOFTWARE_H264, None, CLSCTX_INPROC_SERVER) }
        .map_err(|e| failed("CoCreateInstance of the software encoder", &e))?;
    Ok((mft, "H264 Encoder MFT".into()))
}

fn output_info(codec: VideoCodec) -> MFT_REGISTER_TYPE_INFO {
    MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::H265 => MFVideoFormat_HEVC,
        },
    }
}

/// Starts the first encoder of an enumeration that can be started and frees the list. None when
/// the list is empty.
///
/// # Safety
/// `list` and `count` must be the results of a successful MFTEnumEx or MFTEnum2, used only once.
unsafe fn activate_first(
    list: *mut Option<IMFActivate>,
    count: u32,
) -> Result<Option<(IMFTransform, String)>, String> {
    if list.is_null() {
        return Ok(None);
    }
    let found: Vec<Option<IMFActivate>> = (0..count as usize)
        // SAFETY: the list has `count` elements, each with a reference that is now ours.
        .map(|i| unsafe { list.add(i).read() })
        .collect();
    // SAFETY: the enumeration allocated the list for us to free; its elements were moved out.
    unsafe { CoTaskMemFree(Some(list.cast_const().cast())) };
    let mut result = Ok(None);
    for activate in found.into_iter().flatten() {
        // SAFETY: a plain call on a live interface; the result owns its reference.
        match unsafe { activate.ActivateObject::<IMFTransform>() } {
            Ok(mft) => return Ok(Some((mft, friendly_name(&activate)))),
            Err(e) => result = Err(failed("ActivateObject", &e)),
        }
    }
    result
}

fn friendly_name(activate: &IMFActivate) -> String {
    let (mut text, mut length) = (PWSTR::null(), 0);
    // SAFETY: both pointers are to live locals.
    let found = unsafe {
        activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut length)
    };
    if found.is_err() || text.is_null() {
        return "unnamed encoder".into();
    }
    // SAFETY: the call succeeded, so `text` has `length` characters. They are copied before the
    // string, which was allocated for us, is freed.
    unsafe {
        let name = wide(std::slice::from_raw_parts(text.0, length as usize));
        CoTaskMemFree(Some(text.0.cast_const().cast()));
        name
    }
}
