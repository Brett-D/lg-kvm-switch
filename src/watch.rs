//! Decides when a KVM move has settled enough to act on, and when to retry.

use crate::controller::{Controller, Outcome, SETTLE};
use crate::log;
use std::time::{Duration, Instant};

/// How long a watched device must stay connected before switching to this
/// computer. A device that shows up is good evidence of a move, so this only
/// has to filter out blips.
const ARRIVE: Duration = Duration::from_millis(150);
/// How often to retry a failed switch, or check whether split screen ended.
const RETRY: Duration = Duration::from_secs(5);
/// The device list can lag behind USB events, so it is read again this often
/// for a while after each one.
const RECHECK: Duration = Duration::from_millis(100);
/// How long USB devices may take to come back after the PC wakes up.
const RESUME: Duration = Duration::from_secs(2);

/// Follows the KVM position from USB readings and updates the controller once
/// per move. Unrelated USB events don't extend the wait.
pub struct KvmWatch {
    arrive: Duration,
    /// How long the watched devices must be gone before switching away. Longer
    /// than `arrive`, since devices also vanish briefly when they reset.
    leave: Duration,
    /// Position last passed to the controller.
    handled: Option<bool>,
    /// When the position last started to differ from `handled`.
    moved: Option<Instant>,
    last_event: Option<Instant>,
    retry_at: Option<Instant>,
    /// Don't repeat the last switch before this time.
    repeat_at: Option<Instant>,
    /// Don't switch away before this time.
    stay_until: Option<Instant>,
}

impl KvmWatch {
    /// `debounce` is the configured `debounce_ms`.
    pub fn new(debounce: Duration) -> Self {
        Self {
            arrive: ARRIVE.min(debounce),
            leave: debounce,
            handled: None,
            moved: None,
            last_event: None,
            retry_at: None,
            repeat_at: None,
            stay_until: None,
        }
    }

    /// Records a USB change notification. Take a reading right after it.
    pub fn usb_event(&mut self, now: Instant) {
        self.last_event = Some(now);
    }

    /// Makes the next settled reading update the controller even if the KVM
    /// hasn't moved, e.g. because automatic switching was resumed. A pending
    /// repeat still waits until it's due.
    pub fn recheck(&mut self, at: Instant) {
        self.retry_at = Some(at);
    }

    /// Like [`KvmWatch::recheck`], after the usual delay for failures.
    pub fn retry_later(&mut self, now: Instant) {
        self.recheck(now + RETRY);
    }

    /// The PC woke up; its USB devices may take a moment to come back.
    pub fn resumed(&mut self, now: Instant) {
        self.stay_until = Some(now + RESUME);
    }

    /// Handles a reading of the KVM position. Returns the outcome if it was
    /// time to act, and how long to wait before the next reading (`None`:
    /// until the next USB event).
    pub fn step(
        &mut self,
        controller: &mut Controller,
        here: bool,
        mut now: Instant,
    ) -> (Option<Outcome>, Option<Duration>) {
        let mut due = self.due(controller, here, now);
        let mut outcome = None;
        if due.is_some_and(|at| at <= now) {
            let started = Instant::now();
            let result = controller.update(here);
            // Talking to the monitor can take a while; the waits below start
            // once it's done.
            now += started.elapsed();
            if let (Outcome::Switched(_), Some(moved)) = (&result, self.moved) {
                log!(
                    "Input command sent {} ms after the USB change",
                    moved.elapsed().as_millis()
                );
            }
            self.handled = Some(here);
            self.moved = None;
            self.retry_at = match result {
                Outcome::Failed(_) | Outcome::PictureByPicture => Some(now + RETRY),
                Outcome::Switched(_) if controller.resend_pending() => {
                    self.repeat_at = Some(now + SETTLE);
                    self.repeat_at
                }
                _ => None,
            };
            due = self.retry_at;
            outcome = Some(result);
        }
        let recheck = self
            .last_event
            .filter(|&at| now.saturating_duration_since(at) < self.leave)
            .map(|_| now + RECHECK);
        let wake = self.stay_until.filter(|&at| at > now);
        let next = [due, recheck, wake].into_iter().flatten().min();
        (outcome, next.map(|at| at.saturating_duration_since(now)))
    }

    /// When to act on a reading of `here`, if at all.
    fn due(&mut self, controller: &Controller, here: bool, now: Instant) -> Option<Instant> {
        let due = match self.handled {
            None => Some(now),
            Some(handled) if handled == here => {
                self.moved = None;
                let repeat_at = self.repeat_at.filter(|_| controller.resend_pending());
                self.retry_at.map(|at| repeat_at.map_or(at, |r| r.max(at)))
            }
            Some(_) => {
                // Timed from this reading, not from the last USB event, which
                // may have been about another device.
                let moved = *self.moved.get_or_insert(now);
                Some(moved + if here { self.arrive } else { self.leave })
            }
        };
        match self.stay_until {
            Some(until) if !here => due.map(|at| at.max(until)),
            _ => due,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::lg;
    use crate::monitor::Monitor;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct State {
        inputs: Vec<u16>,
        split: bool,
        fail: bool,
        /// How long sending an input command takes.
        delay: Duration,
    }

    /// Always reports DisplayPort, whatever it shows.
    struct Fake(Rc<RefCell<State>>);

    impl Monitor for Fake {
        fn set_input(&mut self, input: u16) -> Result<(), String> {
            let mut state = self.0.borrow_mut();
            if state.fail {
                return Err("bus error".into());
            }
            std::thread::sleep(state.delay);
            state.inputs.push(input);
            Ok(())
        }

        fn set_vcp(&mut self, _vcp: u8, _value: u16) -> Result<(), String> {
            Ok(())
        }

        fn get_vcp(&mut self, vcp: u8) -> Result<u16, String> {
            match vcp {
                lg::LG_PBP_VCP if self.0.borrow().split => Ok(lg::PBP_SIDE_BY_SIDE),
                lg::LG_PBP_VCP | lg::LG_ACTIVE_INPUT_VCP => Ok(1),
                _ => Err("no reply".into()),
            }
        }
    }

    struct Rig {
        watch: KvmWatch,
        controller: Controller,
        monitor: Rc<RefCell<State>>,
        start: Instant,
    }

    impl Rig {
        /// Starts with the KVM on `here` and that position handled at 0 ms.
        fn new(here: bool) -> Self {
            let settings = Config::default().settings().unwrap();
            let monitor = Rc::new(RefCell::new(State::default()));
            let mut controller = Controller::new(settings.clone(), Box::new(Fake(monitor.clone())));
            controller.assume_position(here);
            let mut rig = Self {
                watch: KvmWatch::new(settings.debounce),
                controller,
                monitor,
                start: Instant::now(),
            };
            assert_eq!(rig.read(0, here), (Some(Outcome::Unchanged), None));
            rig
        }

        fn read(&mut self, ms: u64, here: bool) -> (Option<Outcome>, Option<Duration>) {
            let now = self.start + Duration::from_millis(ms);
            self.watch.step(&mut self.controller, here, now)
        }

        /// A USB event, followed by a reading.
        fn event(&mut self, ms: u64, here: bool) -> (Option<Outcome>, Option<Duration>) {
            self.watch.usb_event(self.start + Duration::from_millis(ms));
            self.read(ms, here)
        }

        /// Reads a little after `ms`, as retries are timed from the end of the
        /// last update.
        fn read_after(&mut self, ms: u64, here: bool) -> Option<Outcome> {
            self.read(ms + 1000, here).0
        }

        fn inputs(&self) -> Vec<u16> {
            self.monitor.borrow().inputs.clone()
        }
    }

    #[test]
    fn arrivals_switch_soon_and_removals_wait_for_the_debounce() {
        let mut r = Rig::new(false);
        assert_eq!(r.event(1000, true).0, None);
        assert_eq!(r.read(1149, true).0, None);
        assert_eq!(r.read(1150, true).0, Some(Outcome::Switched(0xD0)));

        assert_eq!(r.event(9000, false).0, None);
        // Other devices behind the KVM leave later without extending the wait.
        assert_eq!(r.event(9400, false).0, None);
        assert_eq!(r.read(9749, false).0, None);
        assert_eq!(r.read(9750, false).0, Some(Outcome::Switched(0xD1)));
        assert_eq!(r.inputs(), vec![0xD0, 0xD1]);
    }

    #[test]
    fn brief_flapping_does_not_switch() {
        let mut r = Rig::new(true);
        for ms in [1000, 2000, 2700] {
            assert_eq!(r.event(ms, false).0, None);
            assert_eq!(r.event(ms + 500, true).0, None);
        }
        assert_eq!(r.read(9000, true), (None, None));
        // An earlier event from another device doesn't shorten the wait.
        r.event(10_000, true);
        assert_eq!(r.read(10_700, false).0, None);
        assert_eq!(r.read(10_800, false).0, None);
        assert_eq!(r.event(11_000, true).0, None);
        assert!(r.inputs().is_empty());

        let mut r = Rig::new(false);
        assert_eq!(r.event(1000, true).0, None);
        assert_eq!(r.event(1100, false).0, None);
        assert_eq!(r.event(1200, true).0, None);
        assert_eq!(r.event(1300, false).0, None);
        assert_eq!(r.read(9000, false), (None, None));
        assert!(r.inputs().is_empty());
    }

    #[test]
    fn keeps_reading_after_an_event_until_the_device_list_catches_up() {
        let mut r = Rig::new(true);
        assert_eq!(r.event(1000, true), (None, Some(RECHECK)));
        assert_eq!(r.read(1100, false), (None, Some(RECHECK)));
        assert_eq!(r.read(1850, false).0, Some(Outcome::Switched(0xD1)));
        assert_eq!(r.read(1860, false).1, None);
    }

    #[test]
    fn a_usb_event_does_not_drop_or_hurry_a_retry() {
        let mut r = Rig::new(true);
        r.monitor.borrow_mut().split = true;
        r.event(1000, false);
        assert_eq!(r.read(1750, false).0, Some(Outcome::PictureByPicture));
        assert_eq!(r.event(3000, false).0, None);
        let wait = r.read(4000, false).1.unwrap();
        assert!(wait >= Duration::from_millis(2750) && wait < Duration::from_millis(3750));
        // Split screen is turned off from the monitor's menu.
        r.monitor.borrow_mut().split = false;
        assert_eq!(r.read_after(6750, false), Some(Outcome::Switched(0xD1)));

        r.monitor.borrow_mut().fail = true;
        r.event(20_000, true);
        assert!(matches!(r.read(20_150, true).0, Some(Outcome::Failed(_))));
        r.monitor.borrow_mut().fail = false;
        assert_eq!(r.read_after(25_150, true), Some(Outcome::Switched(0xD0)));
    }

    #[test]
    fn repeats_a_switch_that_quickly_follows_another() {
        // The controller measures real time, so these switches are only
        // moments apart to it.
        let mut r = Rig::new(true);
        r.event(1000, false);
        r.read(1750, false);
        r.event(2000, true);
        r.monitor.borrow_mut().delay = Duration::from_millis(30);
        assert_eq!(r.read(2150, true).0, Some(Outcome::Switched(0xD0)));
        // The repeat is due 3 s after the command was sent, not before it.
        // Pausing and resuming in the meantime doesn't bring it forward.
        for (ms, auto) in [(3000, false), (3500, true)] {
            r.controller.auto = auto;
            r.watch.recheck(r.start + Duration::from_millis(ms));
            assert_eq!(r.read(ms, true).0, None);
        }
        assert_eq!(r.read(5179, true).0, None);
        assert_eq!(r.read_after(5180, true), Some(Outcome::Switched(0xD0)));
        assert_eq!(r.read(9000, true), (None, None));
        assert_eq!(r.inputs(), vec![0xD1, 0xD0, 0xD0]);
    }

    #[test]
    fn resuming_automatic_switching_applies_the_current_position() {
        let mut r = Rig::new(true);
        r.controller.auto = false;
        r.event(1000, false);
        assert_eq!(r.read(1750, false).0, Some(Outcome::Paused));
        r.controller.auto = true;
        r.watch.recheck(r.start + Duration::from_millis(5000));
        assert_eq!(r.read(5000, false).0, Some(Outcome::Switched(0xD1)));
    }

    #[test]
    fn waits_for_usb_devices_to_return_after_waking() {
        let mut r = Rig::new(true);
        r.watch.resumed(r.start + Duration::from_millis(1000));
        r.event(1000, false);
        assert_eq!(r.read(2900, false).0, None);
        assert_eq!(r.event(2950, true).0, None);
        assert!(r.inputs().is_empty());
        // A retry that came due while asleep waits too.
        r.monitor.borrow_mut().fail = true;
        r.event(4000, false);
        assert!(matches!(r.read(4750, false).0, Some(Outcome::Failed(_))));
        r.monitor.borrow_mut().fail = false;
        r.watch.resumed(r.start + Duration::from_millis(20_000));
        assert_eq!(r.read(20_000, false), (None, Some(RESUME)));
        assert_eq!(r.read(22_000, false).0, Some(Outcome::Switched(0xD1)));

        // Changes missed while asleep are found once the wait is over.
        let mut r = Rig::new(true);
        r.watch.resumed(r.start + Duration::from_millis(10_000));
        assert_eq!(r.read(10_000, true).1, Some(RESUME));
        assert_eq!(r.read(12_000, false).0, None);
        assert_eq!(r.read(12_750, false).0, Some(Outcome::Switched(0xD1)));
    }
}
