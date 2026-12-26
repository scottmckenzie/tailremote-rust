// Desktop duplication. Does not draw the mouse pointer.
//
// Threads: everything runs on the caller's thread, except that dropping releases the duplication
// on a helper thread, see `drop`.

use super::{Capture, Captured, STOP_LIMIT};
use crate::clock;
use crate::convert::{create_texture, describe, texture_desc};
use crate::display::Display;
use crate::sys::{device_lost, failed, finish_within};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RedrawWindow,
};
use windows::core::Interface;

/// How long the first picture may take by itself, and the pause between two calls of `nudge`.
const FIRST_WAIT: Duration = Duration::from_millis(50);
const NUDGE_PAUSE: Duration = Duration::from_millis(500);

pub struct Dxgi {
    /// None only while dropping.
    duplication: Option<IDXGIOutputDuplication>,
    context: ID3D11DeviceContext,
    /// Our copy of the desktop. Windows' own picture is only valid until it gets it back.
    copy: ID3D11Texture2D,
    /// Windows has not got its picture back yet, see `release`.
    held: bool,
    width: u32,
    height: u32,
    /// None until the first frame has come.
    first: Option<First>,
    /// Screen updates that Windows counted, see `updates`.
    updates: u64,
    /// When to ask the windows to draw. None once there was a picture.
    nudge_at: Option<Instant>,
}

/// What Windows said about the first frame after `DuplicateOutput`, for the self-test.
#[derive(Clone, Copy)]
pub(crate) struct First {
    pub present_time_zero: bool,
    pub accumulated_frames: u32,
}

impl Dxgi {
    /// `device` must be one from `create_device` on the display's adapter.
    pub fn open(display: &Display, device: &ID3D11Device) -> Result<Self, String> {
        // SAFETY: a plain call on a live interface; the struct is returned by value.
        let desc =
            unsafe { display.output.GetDesc() }.map_err(|e| failed("IDXGIOutput.GetDesc", &e))?;
        // Windows gives the picture of a rotated display unrotated.
        if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
            && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
        {
            return Err("desktop duplication does not support a rotated display".into());
        }
        // SAFETY: a plain call on live interfaces; the result owns its reference.
        let duplication = unsafe { display.output.DuplicateOutput(device) }
            .map_err(|e| failed("DuplicateOutput", &e))?;
        // SAFETY: a plain call on a live interface; the struct is returned by value.
        let mode = unsafe { duplication.GetDesc() }.ModeDesc;
        // SAFETY: a plain call on a live interface.
        let context = unsafe { device.GetImmediateContext() }
            .map_err(|e| failed("GetImmediateContext", &e))?;
        let copy = create_texture(
            device,
            &texture_desc(
                mode.Width,
                mode.Height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ),
        )?;
        Ok(Self {
            duplication: Some(duplication),
            context,
            copy,
            held: false,
            width: mode.Width,
            height: mode.Height,
            first: None,
            updates: 0,
            nudge_at: Some(Instant::now() + FIRST_WAIT),
        })
    }

    pub(crate) fn first(&self) -> Option<First> {
        self.first
    }

    /// How many updates of the screen Windows put into the frames so far. With more of them than
    /// frames, some had several: Windows puts together what comes while nobody waits for a
    /// frame. GitHub's machines, which have no graphics card, gave two updates in each frame
    /// even to a program that waited all the time.
    pub(crate) fn updates(&self) -> u64 {
        self.updates
    }

    /// Gives Windows its picture back. Microsoft's advice for `ReleaseFrame` is to do that just
    /// before asking for the next one: from then on Windows copies every update of the screen
    /// for us, also those that nobody will see.
    fn release(&mut self) {
        if let Some(duplication) = self.duplication.as_ref().filter(|_| self.held) {
            // SAFETY: balances the successful AcquireNextFrame in `next`. A lost duplication
            // shows up again in the next one.
            let _ = unsafe { duplication.ReleaseFrame() };
        }
        self.held = false;
    }

    /// Windows only has a picture to give once something is drawn, and on a desktop that stands
    /// still nothing is. So the desktop and the windows get the message to draw themselves again.
    fn nudge(&mut self) {
        if self.nudge_at.is_none_or(|at| Instant::now() < at) {
            return;
        }
        self.nudge_at = Some(Instant::now() + NUDGE_PAUSE);
        // SAFETY: a plain call without pointers; no window means the desktop. When it fails,
        // the wait for the first picture ends without one, which the caller handles.
        let _ = unsafe {
            RedrawWindow(
                None,
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
            )
        };
    }

    /// Copies the desktop. False when its size is no longer the one we opened with.
    fn copy(&self, desktop: Option<IDXGIResource>) -> Result<bool, String> {
        let desktop: ID3D11Texture2D = desktop
            .ok_or("AcquireNextFrame gave no picture")?
            .cast()
            .map_err(|e| failed("ID3D11Texture2D", &e))?;
        let desc = describe(&desktop);
        if (desc.Width, desc.Height) != (self.width, self.height) {
            return Ok(false);
        }
        // DuplicateOutput always gives this format, but CopyResource would fail silently.
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(format!(
                "desktop duplication gave pixel format {}",
                desc.Format.0
            ));
        }
        // SAFETY: both textures belong to this context's device and have the same size, format
        // and single level.
        unsafe { self.context.CopyResource(&self.copy, &desktop) };
        Ok(true)
    }
}

impl Capture for Dxgi {
    fn next(&mut self, wait: Duration) -> Result<Captured, String> {
        self.release();
        let duplication = self.duplication.as_ref().ok_or("already closed")?;
        // Capped so that no value can mean "for ever".
        let wait = wait.min(Duration::from_secs(10)).as_millis() as u32;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop = None;
        // SAFETY: both pointers are to live locals; `desktop` receives an owned reference.
        match unsafe { duplication.AcquireNextFrame(wait, &mut info, &mut desktop) } {
            Ok(()) => self.held = true,
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                self.nudge();
                return Ok(Captured::Nothing);
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || device_lost(&e) => {
                return Ok(Captured::Recreate);
            }
            Err(e) => return Err(failed("AcquireNextFrame", &e)),
        }
        let time = info.LastPresentTime;
        // Zero means that the picture did not change, only the mouse pointer. In the first frame
        // it means that there is no picture yet: that one can be black. Upstream does not look
        // at the time and takes every frame.
        let no_picture = time == 0;
        self.updates += u64::from(info.AccumulatedFrames);
        self.first.get_or_insert(First {
            present_time_zero: no_picture,
            accumulated_frames: info.AccumulatedFrames,
        });
        if no_picture {
            self.nudge();
            return Ok(Captured::Nothing);
        }
        if !self.copy(desktop)? {
            return Ok(Captured::Recreate);
        }
        self.nudge_at = None;
        Ok(Captured::Frame {
            texture: self.copy.clone(),
            captured_at: clock::from_qpc(time),
        })
    }

    /// Does nothing: duplication leaves the pointer out and this stage does not draw it.
    fn set_cursor(&mut self, _show: bool) {}

    fn name(&self) -> &'static str {
        "dxgi"
    }
}

/// Carries the duplication to the thread that releases it.
struct Last(IDXGIOutputDuplication);

// SAFETY: the only thing the other thread does with it is the final Release, and no other thread
// uses the interface any more. Microsoft lists AddRef, Release and QueryInterface as the DXGI
// calls that are safe on any thread ("Introduction to Multithreading in Direct3D 11").
unsafe impl Send for Last {}

impl Last {
    // A method, so that the closure takes the whole value and not just the field.
    fn release(self) {
        drop(self.0);
    }
}

impl Drop for Dxgi {
    fn drop(&mut self) {
        self.release();
        if let Some(duplication) = self.duplication.take() {
            let last = Last(duplication);
            finish_within(STOP_LIMIT, "dxgi-stop", move || last.release());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::{create_device, displays};
    use crate::patience::PATIENCE;
    use crate::policy::percentile;
    use crate::selftest::Animation;
    use crate::testing::{is_wine, one_at_a_time, say, skipped};

    /// Not much of a test but a measurement. On GitHub's machines Windows puts two updates into
    /// each frame. This tells whether that depends on when it gets its picture back and when it
    /// is asked for the next one.
    #[test]
    fn duplication_gives_frames_whenever_it_is_asked() {
        if is_wine() {
            skipped(
                "duplication_gives_frames_whenever_it_is_asked",
                "Wine has no screen capture",
            );
            return;
        }
        let _turn = one_at_a_time();
        let display = displays().into_iter().next().expect("a display");
        let device = create_device(&display.adapter).unwrap();
        let _window = Animation::start(display.info.id.clone()).unwrap();
        for (what, at_once, pause) in [
            ("given back before the next one", false, 0),
            ("given back at once", true, 0),
            ("given back at once, asked 5 ms later", true, 5),
            ("given back at once, asked 10 ms later", true, 10),
        ] {
            let begin = Instant::now();
            // Windows may not be done with the one from before.
            let mut dxgi = loop {
                match Dxgi::open(&display, &device) {
                    Ok(dxgi) => break dxgi,
                    Err(e) => assert!(begin.elapsed() < PATIENCE, "{e}"),
                }
                std::thread::sleep(Duration::from_millis(100));
            };
            let mut ages = Vec::new();
            let begin = Instant::now();
            while begin.elapsed() < Duration::from_millis(1500) {
                match dxgi.next(Duration::from_millis(100)).unwrap() {
                    Captured::Frame { captured_at, .. } => ages.push(captured_at.elapsed()),
                    Captured::Nothing => continue,
                    Captured::Recreate => panic!("the display changed"),
                }
                if at_once {
                    dxgi.release();
                }
                std::thread::sleep(Duration::from_millis(pause));
            }
            let updates = dxgi.updates();
            drop(dxgi);
            assert!(!ages.is_empty(), "{what}: no frame");
            say(&format!(
                "duplication, {what}: {} frames with {updates} updates in 1.5 s, age p50 {:.1} ms",
                ages.len(),
                percentile(&ages, 50).unwrap_or_default().as_secs_f64() * 1000.0,
            ));
        }
    }
}
