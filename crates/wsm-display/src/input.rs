// PC set 1 make codes to USB keyboard usages. WM_KEY* carries E0 separately
// in bit 24. Preserve keypad, left/right modifier, and navigation distinctions.
fn usage(scan: u8, extended: bool) -> Option<u16> {
    if extended {
        return Some(match scan {
            0x1c => 88,
            0x1d => 228,
            0x35 => 84,
            0x37 => 70,
            0x38 => 230,
            0x47 => 74,
            0x48 => 82,
            0x49 => 75,
            0x4b => 80,
            0x4d => 79,
            0x4f => 77,
            0x50 => 81,
            0x51 => 78,
            0x52 => 73,
            0x53 => 76,
            0x5b => 227,
            0x5c => 231,
            0x5d => 101,
            _ => return None,
        });
    }
    let value = *[
        0, 41, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 45, 46, 42, 43, 20, 26, 8, 21, 23, 28, 24,
        12, 18, 19, 47, 48, 40, 224, 4, 22, 7, 9, 10, 11, 13, 14, 15, 51, 52, 53, 225, 49, 29, 27,
        6, 25, 5, 17, 16, 54, 55, 56, 229, 85, 226, 44, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67,
        83, 71, 95, 96, 97, 86, 92, 93, 94, 87, 89, 90, 91, 98, 99, 0, 0, 100, 68, 69,
    ]
    .get(scan as usize)?;
    (value != 0).then_some(value)
}

use std::collections::BTreeSet;
use windows::Win32::UI::{Controls::WM_MOUSELEAVE, WindowsAndMessaging::*};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Input {
    Pointer { x: f64, y: f64, buttons: u32 },
    Key { usage: u16, down: bool },
    Scroll { x: f64, y: f64 },
}

#[derive(Default)]
pub struct InputState {
    pressed: BTreeSet<u16>,
    pub(super) buttons: u32,
    point: Option<(f64, f64)>,
    pub(super) events: Vec<Input>,
}

impl InputState {
    /// Use the same physical scan codes, capture and release semantics for XAML
    /// and Win32. Coordinates are relative to the image, excluding black bars.
    pub fn translate(
        &mut self,
        msg: u32,
        w: usize,
        l: isize,
        width: i32,
        height: i32,
    ) -> impl Iterator<Item = Input> {
        self.message(msg, w, l, width, height);
        self.events.drain(..)
    }

    fn pointer(&mut self, x: f64, y: f64, buttons: u32) {
        if self.point == Some((x, y)) && self.buttons == buttons {
            return;
        }
        self.point = Some((x, y));
        self.buttons = buttons;
        self.events.push(Input::Pointer { x, y, buttons });
    }

    fn leave(&mut self) {
        if self.buttons != 0
            && let Some((x, y)) = self.point
        {
            self.pointer(x, y, 0);
        }
        self.point = None;
    }

    /// Return true when this message takes the pointer outside the client.
    pub(super) fn message(
        &mut self,
        msg: u32,
        w: usize,
        l: isize,
        width: i32,
        height: i32,
    ) -> bool {
        match msg {
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP
            | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                // With capture, Windows keeps sending signed client coordinates
                // outside the window. Never turn these into motion along an edge.
                let (x, y) = (l as i16 as i32, (l >> 16) as i16 as i32);
                if !(0..width).contains(&x) || !(0..height).contains(&y) {
                    self.leave();
                    return true;
                }
                // A button held across re-entry belongs to Windows until a new
                // press here. A move can still report a missed remote button-up.
                let mask = ((w & 3) | ((w >> 2) & 0x1c)) as u32;
                let held = self.buttons & mask;
                let extra = ((w >> 16) as u32 & 3) << 3;
                let buttons = match msg {
                    WM_LBUTTONDOWN => held | 1,
                    WM_RBUTTONDOWN => held | 2,
                    WM_MBUTTONDOWN => held | 4,
                    WM_XBUTTONDOWN => held | extra,
                    WM_LBUTTONUP => held & !1,
                    WM_RBUTTONUP => held & !2,
                    WM_MBUTTONUP => held & !4,
                    WM_XBUTTONUP => held & !extra,
                    _ => held,
                };
                let normalized = |value: i32, size: i32| value as f64 / (size - 1).max(1) as f64;
                self.pointer(normalized(x, width), normalized(y, height), buttons);
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let delta = (w >> 16) as i16 as f64 / WHEEL_DELTA as f64;
                let (x, y) = if msg == WM_MOUSEWHEEL {
                    (0., delta)
                } else {
                    (delta, 0.)
                };
                self.events.push(Input::Scroll { x, y });
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                if let Some(usage) = usage((l >> 16) as u8, l & (1 << 24) != 0) {
                    let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                    if down {
                        self.pressed.insert(usage);
                    } else if !self.pressed.remove(&usage) {
                        // A focus change may already have released this key.
                        return false;
                    }
                    self.events.push(Input::Key { usage, down });
                }
            }
            WM_MOUSELEAVE | WM_CANCELMODE => self.leave(),
            WM_CAPTURECHANGED if self.buttons != 0 => self.leave(),
            WM_KILLFOCUS | WM_CLOSE => {
                self.leave();
                for usage in std::mem::take(&mut self.pressed) {
                    self.events.push(Input::Key { usage, down: false });
                }
            }
            _ => {}
        }
        msg == WM_MOUSELEAVE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_codes_and_focus_loss() {
        assert_eq!(usage(0x1d, false), Some(224));
        assert_eq!(usage(0x1d, true), Some(228));
        assert_eq!(usage(0x1c, false), Some(40));
        assert_eq!(usage(0x1c, true), Some(88));
        assert_eq!(usage(0x48, true), Some(82));
        assert_eq!(usage(0x48, false), Some(96));
        assert_eq!(usage(0x5b, true), Some(227)); // Left Command
        assert_eq!(usage(0x5c, true), Some(231)); // Right Command
        assert_eq!(usage(0xff, false), None);
        let mut k = InputState::default();
        k.message(WM_KEYDOWN, 0, 0x1e << 16, 4, 5);
        k.message(WM_LBUTTONDOWN, 1, 4 << 16, 4, 5);
        k.message(WM_MOUSEHWHEEL, 0xffc4_0000, 0, 4, 5);
        k.message(WM_KILLFOCUS, 0, 0, 4, 5);
        k.message(WM_KEYUP, 0, 0x1e << 16, 4, 5);
        assert_eq!(
            k.events,
            [
                Input::Key {
                    usage: 4,
                    down: true
                },
                Input::Pointer {
                    x: 0.,
                    y: 1.,
                    buttons: 1
                },
                Input::Scroll { x: -0.5, y: 0. },
                Input::Pointer {
                    x: 0.,
                    y: 1.,
                    buttons: 0
                },
                Input::Key {
                    usage: 4,
                    down: false
                },
            ]
        );
    }

    #[test]
    fn releasing_the_keyboard_clears_command_and_its_chord() {
        let mut state = InputState::default();
        for (scan, usage) in [(0x15b, 227), (0x15c, 231)] {
            state.message(WM_KEYDOWN, 0, scan << 16, 0, 0);
            state.message(WM_KEYDOWN, 0, 0x2e << 16, 0, 0);
            state.events.clear();
            state.message(WM_KILLFOCUS, 0, 0, 0, 0);
            state.message(WM_KEYUP, 0, scan << 16, 0, 0);
            assert_eq!(
                std::mem::take(&mut state.events),
                [
                    Input::Key {
                        usage: 6,
                        down: false
                    },
                    Input::Key { usage, down: false },
                ]
            );
        }
    }

    #[test]
    fn leaving_releases_once_at_last_client_position_and_reentry_is_a_move() {
        for outside in [5 << 16, 0xffff_0000, 4, 0xffff] {
            let mut k = InputState::default();
            let last = (4 << 16) | 3;
            k.message(WM_LBUTTONDOWN, 1, last, 4, 5);
            k.message(WM_MOUSEMOVE, 1, outside, 4, 5);
            k.message(WM_CAPTURECHANGED, 0, 0, 4, 5);
            k.message(WM_MOUSELEAVE, 0, 0, 4, 5);
            k.message(WM_MOUSEMOVE, 1, outside, 4, 5);
            k.message(WM_MOUSEMOVE, 1, last, 4, 5);
            k.message(WM_LBUTTONUP, 0, last, 4, 5);
            assert_eq!(
                k.events,
                [1, 0, 0].map(|buttons| Input::Pointer {
                    x: 1.,
                    y: 1.,
                    buttons
                })
            );
        }
    }

    #[test]
    fn leaving_a_drag_does_not_release_the_keyboard() {
        let mut k = InputState::default();
        k.message(WM_KEYDOWN, 0, 0x1e << 16, 1, 1);
        k.message(WM_RBUTTONDOWN, 2, 0, 1, 1);
        assert!(k.message(WM_MOUSELEAVE, 0, 0, 1, 1));
        assert_eq!(k.buttons, 0);
        assert!(k.pressed.contains(&4));
        k.message(WM_LBUTTONDOWN, 1, 0, 1, 1);
        k.message(WM_LBUTTONUP, 1, 0, 1, 1);
        assert_eq!(k.buttons, 0);
    }

    #[test]
    fn repeated_remote_moves_preserve_button_transitions() {
        let mut k = InputState::default();
        for (msg, w) in [
            (WM_MOUSEMOVE, 0),
            (WM_MOUSEMOVE, 0),
            (WM_LBUTTONDOWN, 1),
            (WM_MBUTTONDOWN, 0x11),
            (WM_XBUTTONDOWN, 0x10031),
            (WM_XBUTTONDOWN, 0x20071),
            (WM_MOUSEMOVE, 0x71),
            (WM_MOUSEMOVE, 0),
            (WM_MOUSEMOVE, 0),
        ] {
            k.message(msg, w, 0, 1, 1);
        }
        assert_eq!(
            k.events,
            [0, 1, 5, 13, 29, 0].map(|buttons| Input::Pointer {
                x: 0.,
                y: 0.,
                buttons
            })
        );
    }
}
