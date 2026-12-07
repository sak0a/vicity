//! Sony map gestures, adapted from Mert Bak's larpcity/larp#2490
//! (ea397c6, GPL-3.0-or-later). Coordinates are in touch sensor units.
use super::hid::Sony;

#[derive(Clone, Copy)]
enum Contact {
    Finger(u8, f32, f32),
    Pair([u8; 2], f32),
}

#[derive(Default)]
pub(super) struct Tracker {
    anchor: Option<Contact>,
    blocked: bool,
    captured: bool,
    motion: [f32; 3],
}

impl Tracker {
    pub(super) fn suppress(&mut self) {
        self.anchor = None;
        self.blocked = true;
        self.motion = [0.; 3];
    }

    pub(super) fn set_captured(&mut self, captured: bool) {
        if captured != self.captured {
            self.suppress();
            self.captured = captured;
        }
    }

    pub(super) fn take(&mut self) -> [f32; 3] {
        std::mem::take(&mut self.motion)
    }

    pub(super) fn report(&mut self, sony: Sony, bt: bool, r: &[u8]) {
        if self.captured {
            return;
        }
        let (points, frames, click, height) = match (sony, bt, r.first()) {
            (Sony::DualSense, false, Some(1)) if r.len() >= 64 => (33, 1, 10, 1080),
            (Sony::DualSense, true, Some(0x31)) if r.len() >= 78 => (34, 1, 11, 1080),
            (Sony::DualShock4, false, Some(1)) if r.len() >= 43 && r[33] <= 3 => {
                (35, r[33], 7, 943)
            }
            (Sony::DualShock4, true, Some(0x11)) if r.len() >= 45 && r[35] <= 4 => {
                (37, r[35], 9, 943)
            }
            _ => return,
        };
        if r.len() < points + usize::from(frames.saturating_sub(1)) * 9 + 8 {
            return;
        }
        if r[click] & 2 != 0 {
            self.suppress();
            return;
        }
        if frames == 0 {
            self.lift();
        }
        for i in 0..usize::from(frames) {
            let at = points + 9 * i;
            let point = |p: &[u8]| {
                let x = u16::from(p[1]) | (u16::from(p[2] & 15) << 8);
                let y = u16::from(p[2] >> 4) | (u16::from(p[3]) << 4);
                (p[0] & 128 == 0).then_some((p[0], x, y))
            };
            let pair = [point(&r[at..at + 4]), point(&r[at + 4..at + 8])];
            if pair
                .iter()
                .flatten()
                .any(|&(_, x, y)| x >= 1920 || y >= height)
            {
                self.suppress();
                continue;
            }
            let contact = match pair {
                [None, None] => {
                    self.lift();
                    continue;
                }
                _ if self.blocked => continue,
                [Some((id, x, y)), None] | [None, Some((id, x, y))] => {
                    Contact::Finger(id, f32::from(x), f32::from(y))
                }
                [Some((a, x, y)), Some((b, s, t))] if a != b => Contact::Pair(
                    [a.min(b), a.max(b)],
                    (f32::from(x) - f32::from(s)).hypot(f32::from(y) - f32::from(t)),
                ),
                _ => {
                    self.suppress();
                    continue;
                }
            };
            match (self.anchor, contact) {
                (Some(Contact::Finger(i, x, y)), Contact::Finger(j, s, t)) if i == j => {
                    let (dx, dy) = (s - x, t - y);
                    if dx.hypot(dy) < 20. {
                        continue;
                    }
                    self.motion[0] += dx / 1920.;
                    self.motion[1] += dy / f32::from(height);
                }
                (Some(Contact::Pair(ids, a)), Contact::Pair(next, b)) if ids == next => {
                    if (b - a).abs() < 45. {
                        continue;
                    }
                    self.motion[2] += (b - a) / 1920.;
                }
                _ => {}
            }
            self.anchor = Some(contact);
        }
    }

    fn lift(&mut self) {
        self.blocked = false;
        self.anchor = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn contact(id: u8, x: u16, y: u16) -> [u8; 4] {
        [
            id,
            x as u8,
            ((x >> 8) as u8) | ((y as u8) << 4),
            (y >> 4) as u8,
        ]
    }
    const UP: [u8; 4] = [128, 0, 0, 0];
    #[test]
    fn touchpad_map_reports_preserve_contact_identity() {
        for (sony, bt, id, len, at, count) in [
            (Sony::DualSense, false, 1, 64, 33, None),
            (Sony::DualSense, true, 0x31, 78, 34, None),
            (Sony::DualShock4, false, 1, 64, 35, Some(33)),
            (Sony::DualShock4, true, 0x11, 78, 37, Some(35)),
        ] {
            let mut r = vec![0; len];
            r[0] = id;
            if let Some(i) = count {
                r[i] = 1;
            }
            let mut t = Tracker::default();
            let mut step = |a: [u8; 4], b: [u8; 4]| {
                r[at..at + 4].copy_from_slice(&a);
                r[at + 4..at + 8].copy_from_slice(&b);
                t.report(sony, bt, &r);
                t.take()
            };
            assert_eq!(step(contact(1, 600, 300), UP), [0.; 3]);
            assert_eq!(step(contact(1, 610, 300), UP), [0.; 3]);
            assert!(step(UP, contact(1, 700, 400))[0] > 0.);
            assert_eq!(step(contact(2, 1200, 400), UP), [0.; 3]);
            assert_eq!(step(contact(1, 700, 400), contact(2, 1200, 400)), [0.; 3]);
            assert!(step(contact(2, 1400, 400), contact(1, 700, 400))[2] > 0.);
            assert!(step(contact(2, 1050, 400), contact(1, 700, 400))[2] < 0.);
            assert_eq!(step(UP, UP), [0.; 3]);
            assert_eq!(step(contact(1, 50, 50), UP), [0.; 3]);
        }
    }

    #[test]
    fn touchpad_capture_discards_pending_motion_and_requires_lift_on_return() {
        let mut t = Tracker::default();
        let mut r = [0; 78];
        r[0] = 0x31;
        r[38..42].copy_from_slice(&UP);
        let sample = |t: &mut Tracker, r: &mut [u8], point: [u8; 4]| {
            r[34..38].copy_from_slice(&point);
            t.report(Sony::DualSense, true, r);
        };
        sample(&mut t, &mut r, contact(4, 400, 60));
        sample(&mut t, &mut r, contact(4, 600, 60));
        t.set_captured(true);
        assert_eq!(t.take(), [0.; 3]);
        sample(&mut t, &mut r, UP);
        sample(&mut t, &mut r, contact(4, 800, 60));
        t.set_captured(false);
        sample(&mut t, &mut r, contact(4, 900, 60));
        sample(&mut t, &mut r, contact(4, 1200, 60));
        assert_eq!(t.take(), [0.; 3]);
        sample(&mut t, &mut r, UP);
        sample(&mut t, &mut r, contact(4, 400, 60));
        // A short BT button report carries no contact sample.
        t.report(Sony::DualSense, true, &[1; 10]);
        sample(&mut t, &mut r, contact(4, 600, 60));
        assert!(t.take()[0] > 0.);
    }

    #[test]
    fn touchpad_ds4_history_click_and_reconnect() {
        let mut r = [0; 64];
        r[0] = 1;
        r[33] = 2;
        r[35..39].copy_from_slice(&contact(3, 100, 800));
        r[39..43].copy_from_slice(&UP);
        r[44..48].copy_from_slice(&contact(3, 400, 800));
        r[48..52].copy_from_slice(&UP);
        let mut tracker = Tracker::default();
        tracker.report(Sony::DualShock4, false, &r);
        assert!(tracker.take()[0] > 0.);
        r[7] = 2;
        tracker.report(Sony::DualShock4, false, &r);
        assert_eq!(tracker.take(), [0.; 3]);
        assert_ne!(
            super::super::hid::sony_report(Sony::DualShock4, &r)
                .unwrap()
                .buttons
                & super::super::VIEW,
            0
        );
        r[7] = 0;
        tracker.report(Sony::DualShock4, false, &r);
        assert_eq!(tracker.take(), [0.; 3]);
        // A re-opened device owns a new tracker. Reusing the previous
        // contact ID in its first report must not create a displacement.
        let mut reopened = Tracker::default();
        r[33] = 1;
        reopened.report(Sony::DualShock4, false, &r);
        assert_eq!(reopened.take(), [0.; 3]);
        r[33] = 3;
        reopened.report(Sony::DualShock4, false, &r[..50]);
        assert_eq!(reopened.take(), [0.; 3]);
    }

    #[test]
    fn touchpad_ds4_zero_count_lifts_and_short_bt_cannot_pan() {
        for (bt, id, at) in [(false, 1, 33usize), (true, 0x11, 35)] {
            let mut t = Tracker::default();
            let mut r = [0; 78];
            r[0] = id;
            r[at] = 1;
            r[at + 2..at + 6].copy_from_slice(&contact(5, 400, 400));
            r[at + 6..at + 10].copy_from_slice(&UP);
            t.report(Sony::DualShock4, bt, &r);
            r[at] = 0;
            t.report(Sony::DualShock4, bt, &r);
            r[at] = 1;
            r[at + 2..at + 6].copy_from_slice(&contact(5, 1600, 400));
            t.report(Sony::DualShock4, bt, &r);
            assert_eq!(t.take(), [0.; 3]);
            t.report(Sony::DualShock4, true, &[1; 10]);
            assert_eq!(t.take(), [0.; 3]);
        }
    }
}
