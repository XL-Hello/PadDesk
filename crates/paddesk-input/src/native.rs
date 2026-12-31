use std::collections::BTreeSet;

use paddesk_display::RectI32;
use paddesk_protocol::{KeyEvent, MouseEvent, TouchFrame, TouchPoint, MAX_TOUCH_CONTACTS};
use windows::Win32::{
    Foundation::POINT,
    UI::{
        Controls::*,
        Input::{KeyboardAndMouse::*, Pointer::*},
        WindowsAndMessaging::*,
    },
};

use crate::{map_normalized_to_sendinput_abs, map_normalized_to_virtual_desktop, state::Contacts};

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("invalid input transition or display coordinates")]
    Invalid,
    #[error("SendInput did not accept the event")]
    Rejected,
    #[error(transparent)]
    Windows(#[from] windows::core::Error),
}

pub struct TouchInjector {
    device: HSYNTHETICPOINTERDEVICE,
    bounds: RectI32,
    contacts: Contacts,
}

impl TouchInjector {
    pub fn new(bounds: RectI32) -> Result<Self, InputError> {
        // SAFETY: PT_TOUCH supports ten contacts and the returned device is owned by Self.
        let device = unsafe {
            CreateSyntheticPointerDevice(
                PT_TOUCH,
                MAX_TOUCH_CONTACTS as u32,
                POINTER_FEEDBACK_DEFAULT,
            )?
        };
        Ok(Self {
            device,
            bounds,
            contacts: Contacts::default(),
        })
    }

    pub fn inject(&mut self, frame: &TouchFrame) -> Result<(), InputError> {
        let contacts = self
            .contacts
            .stage(frame.points())
            .ok_or(InputError::Invalid)?;
        self.submit(contacts)
    }

    pub fn release_all_active(&mut self) -> Result<(), InputError> {
        self.submit(self.contacts.canceled())
    }

    fn submit(&mut self, contacts: Contacts) -> Result<(), InputError> {
        let mut frame = [POINTER_TYPE_INFO::default(); MAX_TOUCH_CONTACTS];
        let mut len = 0;
        for (id, point) in contacts.events() {
            let (x, y) = map_normalized_to_virtual_desktop(point.x_norm, point.y_norm, self.bounds)
                .ok_or(InputError::Invalid)?;
            let down = POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT;
            let flags = match point.action {
                TouchPoint::DOWN => down | POINTER_FLAG_DOWN,
                TouchPoint::UPDATE => down | POINTER_FLAG_UPDATE,
                TouchPoint::UP => POINTER_FLAG_UP,
                TouchPoint::CANCELED => POINTER_FLAG_UP | POINTER_FLAG_CANCELED,
                _ => return Err(InputError::Invalid),
            };
            let mut info = POINTER_TOUCH_INFO {
                pointerInfo: POINTER_INFO {
                    pointerType: PT_TOUCH,
                    pointerId: id,
                    pointerFlags: flags,
                    ptPixelLocation: POINT { x, y },
                    ..Default::default()
                },
                ..Default::default()
            };
            if point.contact_w != 0 && point.contact_h != 0 {
                let half_w = i32::from(point.contact_w) / 2;
                let half_h = i32::from(point.contact_h) / 2;
                info.touchMask = TOUCH_MASK_CONTACTAREA;
                info.rcContact.left = x.saturating_sub(half_w);
                info.rcContact.right = x.saturating_add(half_w.max(1));
                info.rcContact.top = y.saturating_sub(half_h);
                info.rcContact.bottom = y.saturating_add(half_h.max(1));
            }
            frame[len] = POINTER_TYPE_INFO {
                r#type: PT_TOUCH,
                Anonymous: POINTER_TYPE_INFO_0 { touchInfo: info },
            };
            len += 1;
        }
        if len != 0 {
            // SAFETY: this live touch device is used only on its owner thread. The slice
            // holds initialized touch variants, including every active contact.
            unsafe { InjectSyntheticPointerInput(self.device, &frame[..len])? };
        }
        self.contacts.commit(contacts);
        Ok(())
    }
}

impl Drop for TouchInjector {
    fn drop(&mut self) {
        let _ = self.release_all_active();
        // SAFETY: only this owner destroys the synthetic device, on its input thread.
        unsafe { DestroySyntheticPointerDevice(self.device) };
    }
}

const BUTTONS: [(MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS, u32); 5] = [
    (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
    (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
    (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
    (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON1 as u32),
    (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON2 as u32),
];

pub struct MouseKeyboardInjector {
    bounds: RectI32,
    keys: BTreeSet<(u16, bool)>,
    buttons: u8,
}

impl MouseKeyboardInjector {
    pub fn new(bounds: RectI32) -> Self {
        Self {
            bounds,
            keys: BTreeSet::new(),
            buttons: 0,
        }
    }

    pub fn mouse(&mut self, event: MouseEvent) -> Result<(), InputError> {
        let (x, y, flags) = match event.mode {
            MouseEvent::ABS => {
                // SAFETY: these metric queries take no pointers and return virtual screen
                // coordinates in the input thread's DPI-awareness context.
                let desktop = unsafe {
                    RectI32 {
                        left: GetSystemMetrics(SM_XVIRTUALSCREEN),
                        top: GetSystemMetrics(SM_YVIRTUALSCREEN),
                        width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
                        height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
                    }
                };
                let (x, y) = map_normalized_to_sendinput_abs(
                    event.x as u16,
                    event.y as u16,
                    self.bounds,
                    desktop,
                )
                .ok_or(InputError::Invalid)?;
                (
                    x,
                    y,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                )
            }
            MouseEvent::REL => (i32::from(event.x), i32::from(event.y), MOUSEEVENTF_MOVE),
            _ => return Err(InputError::Invalid),
        };
        mouse(x, y, flags, 0)?;
        for (index, &(down, up, data)) in BUTTONS.iter().enumerate() {
            let bit = 1 << index;
            if (self.buttons ^ event.buttons) & bit != 0 {
                mouse(0, 0, if event.buttons & bit != 0 { down } else { up }, data)?;
                self.buttons ^= bit;
            }
        }
        for (delta, flag) in [
            (event.wheel_v, MOUSEEVENTF_WHEEL),
            (event.wheel_h, MOUSEEVENTF_HWHEEL),
        ] {
            if delta != 0 {
                mouse(0, 0, flag, i32::from(delta) as u32)?;
            }
        }
        Ok(())
    }

    pub fn key(&mut self, event: KeyEvent) -> Result<(), InputError> {
        let key = (event.scancode, event.flags & KeyEvent::EXTENDED != 0);
        let down = event.flags & KeyEvent::DOWN != 0;
        keyboard(key, down)?;
        if down {
            self.keys.insert(key);
        } else {
            self.keys.remove(&key);
        }
        Ok(())
    }

    pub fn release_all_active(&mut self) -> Result<(), InputError> {
        self.release(
            |key| keyboard(key, false),
            |flags, data| mouse(0, 0, flags, data),
        )
    }

    fn release(
        &mut self,
        mut release_key: impl FnMut((u16, bool)) -> Result<(), InputError>,
        mut release_button: impl FnMut(MOUSE_EVENT_FLAGS, u32) -> Result<(), InputError>,
    ) -> Result<(), InputError> {
        let mut result = Ok(());
        self.keys.retain(|&key| match release_key(key) {
            Ok(()) => false,
            Err(err) => {
                result = Err(err);
                true
            }
        });
        for (index, &(_, up, data)) in BUTTONS.iter().enumerate() {
            let bit = 1 << index;
            if self.buttons & bit != 0 {
                match release_button(up, data) {
                    Ok(()) => self.buttons &= !bit,
                    Err(err) => result = Err(err),
                }
            }
        }
        result
    }
}

impl Drop for MouseKeyboardInjector {
    fn drop(&mut self) {
        let _ = self.release_all_active();
    }
}

fn mouse(x: i32, y: i32, flags: MOUSE_EVENT_FLAGS, data: u32) -> Result<(), InputError> {
    send(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: x,
                dy: y,
                mouseData: data,
                dwFlags: flags,
                ..Default::default()
            },
        },
    })
}

fn keyboard((scan, extended): (u16, bool), down: bool) -> Result<(), InputError> {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    send(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    })
}

fn send(input: INPUT) -> Result<(), InputError> {
    // SAFETY: the array is live for the synchronous call and INPUT selects its initialized variant.
    let count = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if count == 1 {
        Ok(())
    } else {
        let error = windows::core::Error::from_thread();
        if error.code().is_ok() {
            Err(InputError::Rejected)
        } else {
            Err(error.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnect_releases_all_keys_and_buttons_and_retries_failed_events() {
        let mut injector = MouseKeyboardInjector::new(RectI32 {
            left: -640,
            top: 0,
            width: 640,
            height: 400,
        });
        injector.keys = [(0x1e, false), (0x1d, true)].into();
        injector.buttons = 0b01001;
        let mut buttons = Vec::new();
        assert!(injector
            .release(
                |(_, extended)| if extended {
                    Err(InputError::Rejected)
                } else {
                    Ok(())
                },
                |flags, data| {
                    buttons.push((flags, data));
                    if flags == MOUSEEVENTF_XUP {
                        Err(InputError::Rejected)
                    } else {
                        Ok(())
                    }
                },
            )
            .is_err());
        assert_eq!(
            buttons,
            [(MOUSEEVENTF_LEFTUP, 0), (MOUSEEVENTF_XUP, XBUTTON1 as u32)]
        );
        assert_eq!(injector.buttons, 0b01000);
        assert_eq!(injector.keys, [(0x1d, true)].into());
        injector
            .release(
                |key| {
                    assert_eq!(key, (0x1d, true));
                    Ok(())
                },
                |flags, data| {
                    assert_eq!((flags, data), (MOUSEEVENTF_XUP, XBUTTON1 as u32));
                    Ok(())
                },
            )
            .unwrap();
        assert!(injector.keys.is_empty());
        assert_eq!(injector.buttons, 0);
    }
}
