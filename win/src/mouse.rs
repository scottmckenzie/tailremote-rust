// Moves the pointer and presses the mouse buttons for a viewer.

use crate::display::{find, place};
use crate::policy::{HeldButtons, Rect, to_virtual_desktop};
use protocol::input::{InputMessage, MoveOrder};
use protocol::media::InputSink;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    XBUTTON1, XBUTTON2,
};

/// How often to look for a display that is gone. The search takes some milliseconds.
const SEARCH_PAUSE: Duration = Duration::from_secs(1);

/// The mouse of one viewer, who sees one display. Dropping it lifts what it holds down.
pub struct Mouse {
    id: String,
    /// The display's `HMONITOR` as a number, because the pointer type stays on its thread.
    monitor: isize,
    searched: Instant,
    order: MoveOrder,
    held: HeldButtons,
}

impl Mouse {
    pub fn new(display_id: &str) -> Result<Self, String> {
        Ok(Self {
            id: display_id.into(),
            monitor: find(display_id)?.monitor.0 as isize,
            searched: Instant::now(),
            order: MoveOrder::default(),
            held: HeldButtons::default(),
        })
    }

    /// Where the display is now. None while it is gone.
    fn area(&mut self) -> Option<Rect> {
        let known = |monitor: isize, id: &str| {
            place(HMONITOR(monitor as *mut _))
                .and_then(|(found, area)| (found == id).then_some(area))
        };
        known(self.monitor, &self.id).or_else(|| {
            if self.searched.elapsed() < SEARCH_PAUSE {
                return None;
            }
            self.searched = Instant::now();
            self.monitor = find(&self.id).ok()?.monitor.0 as isize;
            known(self.monitor, &self.id)
        })
    }

    /// The event that moves the pointer there. None while the display is gone.
    fn movement(&mut self, x: u16, y: u16) -> Option<INPUT> {
        let (dx, dy) = to_virtual_desktop(x, y, self.area()?, desktop());
        let how = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        Some(event(how, 0, dx, dy))
    }

    fn button(&mut self, button: u8, down: bool, x: u16, y: u16) {
        let movement = self.movement(x, y);
        // Without its place a press would hit whatever is under the pointer. A release must
        // come through all the same.
        let press = (!down || movement.is_some()) && self.held.change(button, down);
        let events: Vec<INPUT> = movement
            .into_iter()
            .chain(press.then(|| button_event(button, down)))
            .collect();
        if !send(&events) && press {
            self.held.change(button, !down);
        }
    }
}

impl InputSink for Mouse {
    fn handle(&mut self, message: &InputMessage) {
        match *message {
            InputMessage::MouseMove { x, y, seq } => {
                if self.order.accept(seq) {
                    let movement = self.movement(x, y);
                    send(movement.as_slice());
                }
            }
            InputMessage::MouseButton {
                button,
                down,
                x,
                y,
                seq,
            } => {
                self.order.saw_button(seq);
                self.button(button, down, x, y);
            }
        }
    }

    fn release_all(&mut self) {
        for button in self.held.all() {
            if send(&[button_event(button, false)]) {
                self.held.change(button, false);
            }
        }
    }
}

impl Drop for Mouse {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// All displays together. Asked anew each time, because it changes with them.
fn desktop() -> Rect {
    // SAFETY: plain calls without pointers.
    let [left, top, width, height] = [
        SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
        SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN,
    ]
    .map(|what| unsafe { GetSystemMetrics(what) });
    Rect {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

/// `button` is one of the five the protocol lets through.
fn button_event(button: u8, down: bool) -> INPUT {
    let (press, release, which) = match button {
        0 => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        1 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        2 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        3 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON1),
        _ => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON2),
    };
    event(if down { press } else { release }, which.into(), 0, 0)
}

fn event(what: MOUSE_EVENT_FLAGS, data: u32, dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: what,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Sends them in one go, so that nothing comes between a movement and its press. False when
/// Windows took none, as it does while it asks for administrator rights or a password.
fn send(events: &[INPUT]) -> bool {
    if events.is_empty() {
        return true;
    }
    // SAFETY: the slice is live, and the size is that of its elements, each a full mouse event.
    let taken = unsafe { SendInput(events, size_of::<INPUT>() as i32) };
    taken as usize == events.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::displays;
    use crate::patience::PATIENCE;
    use crate::testing::one_at_a_time;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VIRTUAL_KEY, VK_XBUTTON1, VK_XBUTTON2,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    fn pointer() -> (i32, i32) {
        let mut at = POINT::default();
        // SAFETY: the pointer is to a live local.
        unsafe { GetCursorPos(&mut at) }.expect("GetCursorPos");
        (at.x, at.y)
    }

    fn is_down(key: VIRTUAL_KEY) -> bool {
        // SAFETY: a plain call without pointers. The highest bit says that the key is down.
        unsafe { GetAsyncKeyState(key.0.into()) < 0 }
    }

    /// Windows takes events in at its own pace.
    fn wait_until<T: PartialEq + std::fmt::Debug>(want: T, now: impl Fn() -> T, what: &str) {
        let start = Instant::now();
        while now() != want {
            assert!(
                start.elapsed() < PATIENCE,
                "{what}: {:?} instead of {want:?}",
                now()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_pointer_reaches_corners_and_middle_of_every_display() {
        let _turn = one_at_a_time();
        let displays = displays();
        assert!(!displays.is_empty(), "this machine has no display");
        for display in displays {
            let id = &display.info.id;
            let mut mouse = Mouse::new(id).unwrap();
            let (_, area) = place(display.monitor).expect("just listed");
            let (right, bottom) = (area.right - 1, area.bottom - 1);
            let middle = |from: i32, to: i32| from + (f64::from(to - from) / 2.0 + 0.0001) as i32;
            let places = [
                ((0, 0), (area.left, area.top)),
                ((65535, 0), (right, area.top)),
                ((0, 65535), (area.left, bottom)),
                ((65535, 65535), (right, bottom)),
                (
                    (32768, 32768),
                    (middle(area.left, right), middle(area.top, bottom)),
                ),
            ];
            for (seq, ((x, y), (left, top))) in (1..).zip(places) {
                mouse.handle(&InputMessage::MouseMove { x, y, seq });
                // The middle of an even number of pixels lies between two of them.
                let near = || {
                    let (px, py) = pointer();
                    (px - left).abs() <= 1 && (py - top).abs() <= 1
                };
                let exact = || pointer() == (left, top);
                let reached = || if seq == 5 { near() } else { exact() };
                let what = format!("{id} {x},{y} is {left},{top}, the pointer is elsewhere");
                wait_until(true, reached, &what);
            }
            // A move that was overtaken by a newer one.
            mouse.handle(&InputMessage::MouseMove { x: 0, y: 0, seq: 4 });
            std::thread::sleep(Duration::from_millis(50));
            assert_ne!(pointer(), (area.left, area.top));
        }
    }

    #[test]
    fn buttons_are_pressed_in_place_and_all_released_at_the_end() {
        // Not the left button, which the tests of the flash window count.
        let _turn = one_at_a_time();
        let display = displays().into_iter().next().expect("a display");
        let (_, area) = place(display.monitor).expect("just listed");
        let mut mouse = Mouse::new(&display.info.id).unwrap();
        let button = |button, down, x, seq| InputMessage::MouseButton {
            button,
            down,
            x,
            y: 0,
            seq,
        };
        mouse.handle(&button(3, true, 65535, 1));
        wait_until(true, || is_down(VK_XBUTTON1), "X1 after the press");
        wait_until((area.right - 1, area.top), pointer, "place of the press");
        mouse.handle(&button(3, false, 0, 2));
        wait_until(false, || is_down(VK_XBUTTON1), "X1 after the release");
        wait_until((area.left, area.top), pointer, "place of the release");

        mouse.handle(&button(3, true, 0, 3));
        wait_until(true, || is_down(VK_XBUTTON1), "X1 after the second press");
        // Someone at the PC holds X2. The viewer's release is not for that press.
        assert!(send(&[button_event(4, true)]));
        wait_until(true, || is_down(VK_XBUTTON2), "X2 pressed at the PC");
        mouse.handle(&button(4, false, 0, 4));
        drop(mouse);
        wait_until(false, || is_down(VK_XBUTTON1), "X1 after the end");
        let still_down = is_down(VK_XBUTTON2);
        send(&[button_event(4, false)]);
        assert!(still_down, "X2 was not ours to release");
    }

    #[test]
    fn an_unknown_display_has_no_mouse() {
        let error = Mouse::new("DISPLAY99").err();
        assert_eq!(error.as_deref(), Some("DISPLAY99 is gone"));
    }
}
