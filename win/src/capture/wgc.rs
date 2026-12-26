// Windows Graphics Capture. Follows TailRemote's GraphicsCapture.h.
//
// Threads: `next` runs on the caller's thread. Windows calls the frame handler on a thread of its
// own; the handler only raises a flag. Dropping stops everything on a helper thread, see `drop`.

use super::{Capture, Captured, STOP_LIMIT};
use crate::clock;
use crate::display::Display;
use crate::sys::{device_lost, failed, finish_within, join_mta};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{Error, Interface, factory};

/// One is with us, one is being filled, and one is ready.
const BUFFERS: i32 = 3;
/// 1 ms in units of 100 ns. Windows 11 may otherwise limit a capture to 60 frames a second.
const MIN_UPDATE_INTERVAL: TimeSpan = TimeSpan { Duration: 10_000 };

pub struct Wgc {
    device: ID3D11Device,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    handler: Option<i64>,
    arrived: Arc<Arrived>,
    size: SizeInt32,
    /// The frame whose texture the caller has. Closing it gives its buffer back to Windows.
    current: Option<Direct3D11CaptureFrame>,
    refused: Vec<String>,
}

/// Raised by Windows when a frame is ready.
#[derive(Default)]
struct Arrived {
    flag: Mutex<bool>,
    changed: Condvar,
}

impl Arrived {
    fn raise(&self) {
        *self.flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_one();
    }

    fn clear(&self) {
        *self.flag.lock().unwrap_or_else(PoisonError::into_inner) = false;
    }

    /// False when `limit` passed first.
    fn wait(&self, limit: Duration) -> bool {
        let flag = self.flag.lock().unwrap_or_else(PoisonError::into_inner);
        let (flag, _) = self
            .changed
            .wait_timeout_while(flag, limit, |raised| !*raised)
            .unwrap_or_else(PoisonError::into_inner);
        *flag
    }
}

impl Wgc {
    /// `device` must be one from `create_device` on the display's adapter.
    pub fn open(
        display: &Display,
        device: &ID3D11Device,
        show_cursor: bool,
    ) -> Result<Self, String> {
        join_mta()?;
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| failed("GraphicsCaptureItem factory", &e))?;
        // SAFETY: a plain call on a live interface; a monitor that is gone is an error.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(display.monitor) }
            .map_err(|e| failed("CreateForMonitor", &e))?;
        let size = item
            .Size()
            .map_err(|e| failed("GraphicsCaptureItem.Size", &e))?;

        let dxgi: IDXGIDevice = device.cast().map_err(|e| failed("IDXGIDevice", &e))?;
        // SAFETY: a plain call with a live interface; the result owns its reference.
        let winrt = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .map_err(|e| failed("CreateDirect3D11DeviceFromDXGIDevice", &e))?;
        let winrt: IDirect3DDevice = winrt.cast().map_err(|e| failed("IDirect3DDevice", &e))?;

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            BUFFERS,
            size,
        )
        .map_err(|e| failed("CreateFreeThreaded", &e))?;
        let session = pool.CreateCaptureSession(&item).map_err(|e| {
            let _ = pool.Close();
            failed("CreateCaptureSession", &e)
        })?;
        // From here on `drop` cleans up when something fails.
        let mut capture = Self {
            device: device.clone(),
            pool,
            session,
            handler: None,
            arrived: Arc::default(),
            size,
            current: None,
            refused: Vec::new(),
        };

        // Older Windows versions lack one or more of these; capture works without them.
        let session = &capture.session;
        let options = [
            (
                "SetMinUpdateInterval",
                session.SetMinUpdateInterval(MIN_UPDATE_INTERVAL),
            ),
            ("SetIsBorderRequired", session.SetIsBorderRequired(false)),
            (
                "SetIsCursorCaptureEnabled",
                session.SetIsCursorCaptureEnabled(show_cursor),
            ),
        ];
        for (call, result) in options {
            if let Err(e) = result {
                capture.refused.push(failed(call, &e));
            }
        }

        let arrived = capture.arrived.clone();
        let handler = TypedEventHandler::new(move |_, _| {
            arrived.raise();
            Ok(())
        });
        let handler = capture
            .pool
            .FrameArrived(&handler)
            .map_err(|e| failed("FrameArrived", &e))?;
        capture.handler = Some(handler);
        capture
            .session
            .StartCapture()
            .map_err(|e| failed("StartCapture", &e))?;
        Ok(capture)
    }

    /// The optional settings this Windows refused, for the self-test.
    pub(crate) fn refused(&self) -> &[String] {
        &self.refused
    }

    /// Takes everything out of the pool and keeps the newest frame.
    fn newest(&self) -> Result<Option<Direct3D11CaptureFrame>, Error> {
        let mut newest: Option<Direct3D11CaptureFrame> = None;
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => {
                    if let Some(older) = newest.replace(frame) {
                        let _ = older.Close();
                    }
                }
                // An empty pool gives no frame and no error code either.
                Err(e) if e.code().is_ok() => return Ok(newest),
                Err(e) => {
                    if let Some(frame) = newest {
                        let _ = frame.Close();
                    }
                    return Err(e);
                }
            }
        }
    }

    fn deliver(&mut self, frame: Direct3D11CaptureFrame) -> Result<Captured, String> {
        // Only now: the caller may still use the older one while there is no newer one.
        if let Some(older) = self.current.take() {
            let _ = older.Close();
        }
        // Kept first, so that it is closed whatever happens below.
        let frame = self.current.insert(frame);
        let size = frame.ContentSize().map_err(|e| failed("ContentSize", &e))?;
        if size != self.size {
            return Ok(Captured::Recreate);
        }
        let time = frame
            .SystemRelativeTime()
            .map_err(|e| failed("SystemRelativeTime", &e))?;
        let surface = frame.Surface().map_err(|e| failed("Surface", &e))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|e| failed("IDirect3DDxgiInterfaceAccess", &e))?;
        // SAFETY: a plain call on a live interface; the result owns its reference.
        let texture: ID3D11Texture2D =
            unsafe { access.GetInterface() }.map_err(|e| failed("GetInterface", &e))?;
        Ok(Captured::Frame {
            texture,
            captured_at: clock::from_system_relative(time.Duration),
        })
    }
}

impl Capture for Wgc {
    fn next(&mut self, wait: Duration) -> Result<Captured, String> {
        let deadline = Instant::now() + wait;
        loop {
            // Cleared before looking: a frame that arrives after the look raises it again.
            self.arrived.clear();
            match self.newest() {
                Ok(Some(frame)) => return self.deliver(frame),
                Ok(None) => {}
                Err(e) if device_lost(&e) => return Ok(Captured::Recreate),
                Err(e) => return Err(failed("TryGetNextFrame", &e)),
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if !self.arrived.wait(left) {
                break;
            }
        }
        // With a lost device the frames just stop, without an error.
        // SAFETY: a plain call on a live interface.
        if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
            return Ok(Captured::Recreate);
        }
        Ok(Captured::Nothing)
    }

    fn set_cursor(&mut self, show: bool) {
        // Older Windows versions always draw it.
        let _ = self.session.SetIsCursorCaptureEnabled(show);
    }

    fn name(&self) -> &'static str {
        "wgc"
    }
}

impl Drop for Wgc {
    fn drop(&mut self) {
        // These calls go to the desktop compositor. On a helper thread they cannot hold up the
        // caller; the objects are agile, so any thread may use them.
        let (pool, session) = (self.pool.clone(), self.session.clone());
        let (handler, current) = (self.handler.take(), self.current.take());
        finish_within(STOP_LIMIT, "wgc-stop", move || {
            if let Some(handler) = handler {
                let _ = pool.RemoveFrameArrived(handler);
            }
            if let Some(frame) = current {
                let _ = frame.Close();
            }
            let _ = session.Close();
            let _ = pool.Close();
        });
    }
}
