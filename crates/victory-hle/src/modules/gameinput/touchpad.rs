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
    engaged: bool,
    blocked: bool,
    captured: bool,
    known_all_up: bool,
    motion: [f32; 3],
}

impl Tracker {
    pub(super) fn suppress(&mut self) {
        self.anchor = None;
        self.engaged = false;
        self.blocked = !self.known_all_up;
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

    pub(super) fn report(&mut self, sony: Sony, bt: bool, r: &[u8], live: bool) {
        let captured = self.captured || !live;
        if captured {
            self.suppress();
        }
        let (points, frames, click, height) = match (sony, bt, r.first()) {
            (Sony::DualSense, false, Some(1)) if r.len() >= 64 => (33, 1, 10, 1080),
            (Sony::DualSense, true, Some(0x31)) if r.len() >= 78 => (34, 1, 11, 1080),
            (Sony::DualShock4, false, Some(1)) if r.len() >= 43 && r[33] <= 3 => {
                (35, r[33], 7, 942)
            }
            (Sony::DualShock4, true, Some(0x11)) if r.len() >= 45 && r[35] <= 4 => {
                (37, r[35], 9, 942)
            }
            // Basic Bluetooth mode can be padded to the descriptor length.
            // Its button bytes include click, but it has no contact sample.
            (_, true, Some(1)) if r.len() >= 10 => {
                if r[7] & 2 != 0 {
                    self.known_all_up = false;
                    self.suppress();
                }
                return;
            }
            _ => return,
        };
        if r.len() < points + usize::from(frames.saturating_sub(1)) * 9 + 8 {
            return;
        }
        let clicked = r[click] & 2 != 0;
        if clicked {
            self.known_all_up = false;
            self.suppress();
        }
        // DS4 count is the number of new samples, including zero.
        for i in 0..usize::from(frames) {
            let at = points + 9 * i;
            let point = |p: &[u8]| {
                let x = u16::from(p[1]) | (u16::from(p[2] & 15) << 8);
                let y = u16::from(p[2] >> 4) | (u16::from(p[3]) << 4);
                (p[0] & 128 == 0).then_some((p[0], x, y))
            };
            let pair = [point(&r[at..at + 4]), point(&r[at + 4..at + 8])];
            self.known_all_up = pair == [None, None];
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
                _ if captured || clicked => {
                    self.blocked = true;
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
                    if !self.engaged && dx.hypot(dy) < 20. {
                        continue;
                    }
                    self.engaged = true;
                    // Full-width and full-height swipes span equal map distances.
                    self.motion[0] += dx / 1920.;
                    self.motion[1] += dy / f32::from(height);
                }
                (Some(Contact::Pair(ids, a)), Contact::Pair(next, b)) if ids == next => {
                    if !self.engaged && (b - a).abs() < 45. {
                        continue;
                    }
                    self.engaged = true;
                    self.motion[2] += (b - a) / 1920.;
                }
                (Some(Contact::Pair(..)), _) => {
                    self.blocked = true;
                    continue;
                }
                _ => self.engaged = false,
            }
            self.anchor = Some(contact);
        }
    }

    fn lift(&mut self) {
        self.blocked = false;
        self.anchor = None;
        self.engaged = false;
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
                t.report(sony, bt, &r, true);
                t.take()
            };
            assert_eq!(step(contact(1, 600, 300), UP), [0.; 3]);
            assert_eq!(step(contact(1, 610, 300), UP), [0.; 3]);
            assert!(step(UP, contact(1, 700, 400))[0] > 0.);
            assert!(step(UP, contact(1, 701, 400))[0] > 0.);
            assert_eq!(step(contact(2, 1200, 400), UP), [0.; 3]);
            assert_eq!(step(contact(1, 700, 400), contact(2, 1200, 400)), [0.; 3]);
            assert!(step(contact(2, 1400, 400), contact(1, 700, 400))[2] > 0.);
            assert!(step(contact(2, 1050, 400), contact(1, 700, 400))[2] < 0.);
            assert!(step(contact(2, 1051, 400), contact(1, 700, 400))[2] > 0.);
            assert_eq!(step(contact(2, 1051, 400), UP), [0.; 3]);
            assert_eq!(step(contact(2, 1151, 400), UP), [0.; 3]);
            assert_eq!(step(UP, UP), [0.; 3]);
            assert_eq!(step(contact(1, 50, 50), UP), [0.; 3]);
        }
    }

    #[test]
    fn replacement_pair_requires_all_up_before_zoom_can_resume() {
        let mut tracker = Tracker::default();
        let mut report = [0; 64];
        report[0] = 1;
        let mut step = |a: [u8; 4], b: [u8; 4]| {
            report[33..37].copy_from_slice(&a);
            report[37..41].copy_from_slice(&b);
            tracker.report(Sony::DualSense, false, &report, true);
            tracker.take()
        };
        let finger = |id, x| contact(id, x, 300);
        assert_eq!(step(finger(1, 200), finger(2, 400)), [0.; 3]);
        assert!(step(finger(2, 500), finger(1, 200))[2] > 0.);
        assert_eq!(step(finger(2, 500), finger(3, 800)), [0.; 3]);
        assert_eq!(step(finger(2, 500), finger(3, 1000)), [0.; 3]);
        assert_eq!(step(finger(2, 500), UP), [0.; 3]);
        assert_eq!(step(finger(2, 700), UP), [0.; 3]);
        assert_eq!(step(UP, UP), [0.; 3]);
        assert_eq!(step(finger(2, 500), finger(3, 800)), [0.; 3]);
        assert!(step(finger(2, 500), finger(3, 1000))[2] > 0.);
    }

    #[test]
    fn click_cancels_drag_and_preserves_view_on_each_transport() {
        for (sony, bt, id, at, click) in [
            (Sony::DualShock4, false, 1, 35, 7),
            (Sony::DualShock4, true, 0x11, 37, 9),
            (Sony::DualSense, false, 1, 33, 10),
            (Sony::DualSense, true, 0x31, 34, 11),
        ] {
            let mut r = vec![0; if bt { 78 } else { 64 }];
            r[0] = id;
            if sony == Sony::DualShock4 {
                r[at - 2] = 1;
            }
            let mut t = Tracker::default();
            r[at + 4..at + 8].copy_from_slice(&UP);
            for x in [80, 160] {
                r[at..at + 4].copy_from_slice(&contact(3, x, 20));
                t.report(sony, bt, &r, true);
            }
            r[click] = 2;
            t.report(sony, bt, &r, true);
            assert_eq!(t.take(), [0.; 3]);
            assert_ne!(
                super::super::hid::sony_report(sony, bt, &r)
                    .unwrap()
                    .buttons
                    & super::super::VIEW,
                0
            );
        }
    }

    #[test]
    fn basic_bluetooth_report_has_buttons_but_no_contacts_even_when_padded() {
        for sony in [Sony::DualSense, Sony::DualShock4] {
            for len in [10, 78] {
                let mut r = vec![0; len];
                r[0] = 1;
                r[7] = 2;
                assert_ne!(
                    super::super::hid::sony_report(sony, true, &r)
                        .unwrap()
                        .buttons
                        & super::super::VIEW,
                    0
                );
                let mut tracker = Tracker::default();
                r[7] = 0;
                tracker.report(sony, true, &r, true);
                if len == 78 {
                    r[33] = 1;
                    r[34] = 100;
                    r[37] = 128;
                }
                tracker.report(sony, true, &r, true);
                assert!(tracker.anchor.is_none());
            }
        }
    }

    #[test]
    fn invalid_ds4_samples_cannot_move_the_map() {
        let mut t = Tracker::default();
        let mut r = [0; 78];
        r[0] = 1;
        r[33] = 1;
        r[39..43].copy_from_slice(&UP);
        for (id, x, y) in [(1, 80, 20), (1, 1920, 20), (1, 100, 20)] {
            r[35..39].copy_from_slice(&contact(id, x, y));
            t.report(Sony::DualShock4, false, &r, true);
        }
        assert_eq!(t.take(), [0.; 3]);
        r[35..39].copy_from_slice(&UP);
        t.report(Sony::DualShock4, false, &r, true);
        r[35..39].copy_from_slice(&contact(1, 200, 200));
        r[33] = 4;
        t.report(Sony::DualShock4, false, &r, true);
        assert!(t.anchor.is_none());
        assert!(!t.blocked);
        r[33] = 1;
        r[35..39].copy_from_slice(&contact(7, 100, 100));
        r[39..43].copy_from_slice(&contact(7, 200, 100));
        t.report(Sony::DualShock4, false, &r, true);
        assert!(t.blocked);
    }

    #[test]
    fn touchpad_capture_discards_pending_motion_and_requires_lift_on_return() {
        let mut t = Tracker::default();
        let mut r = [0; 78];
        r[0] = 0x31;
        r[38..42].copy_from_slice(&UP);
        let sample = |t: &mut Tracker, r: &mut [u8], point: [u8; 4]| {
            r[34..38].copy_from_slice(&point);
            t.report(Sony::DualSense, true, r, true);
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
        t.report(Sony::DualSense, true, &[1; 10], true);
        sample(&mut t, &mut r, contact(4, 600, 60));
        assert!(t.take()[0] > 0.);
    }

    #[test]
    fn captured_ds4_lift_survives_idle_reports_and_release() {
        for lift in [false, true] {
            let mut tracker = Tracker::default();
            let sample = |tracker: &mut Tracker, count, a: [u8; 4], b: [u8; 4]| {
                let mut r = [0; 64];
                r[0] = 1;
                r[33] = count;
                r[35..39].copy_from_slice(&a);
                r[39..43].copy_from_slice(&b);
                tracker.report(Sony::DualShock4, false, &r, true);
            };
            let first = contact(1, 200, 300);
            sample(&mut tracker, 1, first, contact(2, 400, 300));
            sample(&mut tracker, 1, first, contact(2, 600, 300));
            tracker.set_captured(true);
            sample(&mut tracker, 1, first, UP);
            sample(&mut tracker, 1, contact(1, 400, 300), UP);
            assert_eq!(tracker.take(), [0.; 3]);
            if lift {
                sample(&mut tracker, 1, UP, UP);
            }
            sample(&mut tracker, 0, UP, UP);
            tracker.set_captured(false);
            sample(&mut tracker, 0, UP, UP);
            sample(&mut tracker, 1, first, UP);
            assert_eq!(tracker.take(), [0.; 3]);
            sample(&mut tracker, 1, contact(1, 500, 300), UP);
            assert_eq!(
                tracker.take(),
                if lift {
                    [300. / 1920., 0., 0.]
                } else {
                    [0.; 3]
                }
            );
        }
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
        tracker.report(Sony::DualShock4, false, &r, true);
        assert!(tracker.take()[0] > 0.);
        r[7] = 2;
        tracker.report(Sony::DualShock4, false, &r, true);
        assert_eq!(tracker.take(), [0.; 3]);
        assert_ne!(
            super::super::hid::sony_report(Sony::DualShock4, false, &r)
                .unwrap()
                .buttons
                & super::super::VIEW,
            0
        );
        r[7] = 0;
        tracker.report(Sony::DualShock4, false, &r, true);
        assert_eq!(tracker.take(), [0.; 3]);
        // A re-opened device owns a new tracker. Reusing the previous
        // contact ID in its first report must not create a displacement.
        let mut reopened = Tracker::default();
        r[33] = 1;
        reopened.report(Sony::DualShock4, false, &r, true);
        assert_eq!(reopened.take(), [0.; 3]);
        r[33] = 3;
        reopened.report(Sony::DualShock4, false, &r[..50], true);
        assert_eq!(reopened.take(), [0.; 3]);
    }

    #[test]
    fn touchpad_ds4_zero_count_preserves_contact_and_click_suppression() {
        for (bt, id, at) in [(false, 1, 33usize), (true, 0x11, 35)] {
            let mut t = Tracker::default();
            let mut r = [0; 78];
            r[0] = id;
            r[at] = 1;
            r[at + 2..at + 6].copy_from_slice(&contact(5, 400, 400));
            r[at + 6..at + 10].copy_from_slice(&UP);
            t.report(Sony::DualShock4, bt, &r, true);
            r[at] = 0;
            t.report(Sony::DualShock4, bt, &r, true);
            r[at] = 1;
            r[at + 2..at + 6].copy_from_slice(&contact(5, 1600, 400));
            t.report(Sony::DualShock4, bt, &r, true);
            assert!(t.take()[0] > 0.);
            t.suppress();
            r[at] = 0;
            t.report(Sony::DualShock4, bt, &r, true);
            r[at] = 1;
            t.report(Sony::DualShock4, bt, &r, true);
            r[at + 2..at + 6].copy_from_slice(&contact(5, 400, 400));
            t.report(Sony::DualShock4, bt, &r, true);
            assert_eq!(t.take(), [0.; 3]);
        }
    }
}
