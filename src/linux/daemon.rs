//! Foreground watcher for Linux, meant to run as a systemd user service.

use super::i2c::I2cMonitor;
use crate::config;
use crate::controller::Controller;
use crate::lg::input_name;
use crate::log;
use crate::usb;
use crate::watch::KvmWatch;
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Total time the PC has spent asleep since it booted: the boot clock runs
/// during suspend and the monotonic clock doesn't.
fn time_asleep() -> Duration {
    let read = |clock| {
        // SAFETY: clock_gettime writes only the timespec it is given.
        let t = unsafe {
            let mut t: libc::timespec = std::mem::zeroed();
            libc::clock_gettime(clock, &mut t);
            t
        };
        Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
    };
    let awake = read(libc::CLOCK_MONOTONIC);
    read(libc::CLOCK_BOOTTIME).saturating_sub(awake)
}

pub fn run(config_path: &Path) -> Result<(), String> {
    let settings = config::load(config_path)?.settings()?;
    if settings.watch.is_empty() {
        return Err("no watch_devices configured; run `lg-kvm-switch learn` first".into());
    }
    let ids: Vec<String> = settings.watch.iter().map(|id| id.to_string()).collect();
    log!(
        "Watching {} -> {} here, {} away",
        ids.join(", "),
        input_name(settings.local_input),
        input_name(settings.remote_input)
    );
    let mut controller = Controller::new(settings.clone(), Box::new(I2cMonitor::new(&settings)));
    let mut watch = KvmWatch::new(settings.debounce);
    let mut asleep = time_asleep();
    loop {
        let mut wait = settings.poll;
        let present = usb::present_ids();
        // Checked after reading the devices, so a reading taken after waking
        // is never handled before the watcher knows.
        let total = time_asleep();
        if total > asleep + Duration::from_millis(100) {
            watch.resumed(Instant::now());
        }
        asleep = total;
        match present {
            Ok(present) => {
                let here = controller.is_here(&present);
                let (_, next) = watch.step(&mut controller, here, Instant::now());
                wait = next.map_or(wait, |next| next.min(wait));
            }
            Err(e) => log!("Could not list USB devices: {e}"),
        }
        sleep(wait);
    }
}
