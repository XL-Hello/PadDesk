use paddesk_display::RectI32;

#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::*;

pub fn map_normalized_to_virtual_desktop(x: u16, y: u16, bounds: RectI32) -> Option<(i32, i32)> {
    fn pixel(value: u16, start: i32, length: i32) -> Option<i32> {
        let span = i64::from(length.checked_sub(1)?);
        if span < 0 {
            return None;
        }
        (i64::from(start) + (i64::from(value) * span + 32767) / 65535)
            .try_into()
            .ok()
    }
    Some((
        pixel(x, bounds.left, bounds.width)?,
        pixel(y, bounds.top, bounds.height)?,
    ))
}

pub fn map_normalized_to_sendinput_abs(
    x: u16,
    y: u16,
    bounds: RectI32,
    desktop: RectI32,
) -> Option<(i32, i32)> {
    fn absolute(pixel: i32, start: i32, length: i32) -> Option<i32> {
        let offset = i64::from(pixel) - i64::from(start);
        let length = i64::from(length);
        if !(0..length).contains(&offset) {
            return None;
        }
        // SendInput uses 65,536 bins and truncates to the pixel. Choose the center.
        Some((((2 * offset + 1) * 32768) / length) as i32)
    }
    let (x, y) = map_normalized_to_virtual_desktop(x, y, bounds)?;
    Some((
        absolute(x, desktop.left, desktop.width)?,
        absolute(y, desktop.top, desktop.height)?,
    ))
}

#[cfg(any(windows, test))]
mod state {
    use paddesk_protocol::{TouchPoint, MAX_TOUCH_CONTACTS};

    #[derive(Clone, Default)]
    pub struct Contacts([Option<TouchPoint>; MAX_TOUCH_CONTACTS]);

    impl Contacts {
        pub fn stage(&self, points: &[TouchPoint]) -> Option<Self> {
            let mut frame = self.clone();
            for contact in frame.0.iter_mut().flatten() {
                contact.action = TouchPoint::UPDATE;
            }
            let mut seen = [false; 256];
            for &point in points {
                let seen = &mut seen[point.pointer_id as usize];
                if std::mem::replace(seen, true) {
                    return None;
                }
                let existing = frame
                    .0
                    .iter()
                    .position(|p| p.is_some_and(|p| p.pointer_id == point.pointer_id));
                let slot = match (point.action, existing) {
                    (TouchPoint::DOWN, None) => frame.0.iter().position(Option::is_none)?,
                    (TouchPoint::UPDATE | TouchPoint::UP | TouchPoint::CANCELED, Some(slot)) => {
                        slot
                    }
                    _ => return None,
                };
                frame.0[slot] = Some(point);
            }
            Some(frame)
        }

        pub fn canceled(&self) -> Self {
            let mut frame = self.clone();
            for contact in frame.0.iter_mut().flatten() {
                contact.action = TouchPoint::CANCELED;
            }
            frame
        }

        pub fn events(&self) -> impl Iterator<Item = (u32, TouchPoint)> + '_ {
            self.0
                .iter()
                .enumerate()
                .filter_map(|(i, slot)| slot.map(|p| ((i + 1) as u32, p)))
        }

        pub fn commit(&mut self, mut frame: Self) {
            for slot in &mut frame.0 {
                if slot.is_some_and(|point| {
                    matches!(point.action, TouchPoint::UP | TouchPoint::CANCELED)
                }) {
                    *slot = None;
                }
            }
            *self = frame;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paddesk_protocol::TouchPoint;

    #[test]
    fn maps_endpoints_across_negative_and_positive_monitors() {
        let desktop = RectI32 {
            left: -1920,
            top: -1200,
            width: 3840,
            height: 2400,
        };
        for bounds in [
            RectI32 {
                left: -1920,
                top: -1200,
                width: 1920,
                height: 1200,
            },
            RectI32 {
                left: 0,
                top: 0,
                width: 1920,
                height: 1200,
            },
        ] {
            assert_eq!(
                map_normalized_to_virtual_desktop(0, 0, bounds),
                Some((bounds.left, bounds.top))
            );
            let last = (bounds.left + 1919, bounds.top + 1199);
            assert_eq!(
                map_normalized_to_virtual_desktop(65535, 65535, bounds),
                Some(last)
            );
            let (x, y) = map_normalized_to_sendinput_abs(65535, 65535, bounds, desktop).unwrap();
            assert_eq!((x * 3840 / 65536 - 1920, y * 2400 / 65536 - 1200), last);
        }
    }

    #[test]
    fn active_contacts_survive_partial_frames_and_are_all_canceled() {
        let mut contacts = state::Contacts::default();
        let a = TouchPoint {
            pointer_id: 250,
            ..TouchPoint::default()
        };
        let b = TouchPoint { pointer_id: 0, ..a };
        contacts.commit(contacts.stage(&[a, b]).unwrap());
        let up = TouchPoint {
            action: TouchPoint::UP,
            ..a
        };
        let frame = contacts.stage(&[up]).unwrap();
        assert_eq!(
            frame
                .events()
                .map(|(slot, p)| (slot, p.action))
                .collect::<Vec<_>>(),
            [(1, TouchPoint::UP), (2, TouchPoint::UPDATE)]
        );
        contacts.commit(frame);
        let frame = contacts.canceled();
        assert_eq!(
            frame
                .events()
                .map(|(slot, p)| (slot, p.action))
                .collect::<Vec<_>>(),
            [(2, TouchPoint::CANCELED)]
        );
        contacts.commit(frame);
        assert_eq!(contacts.events().count(), 0);
    }
}
