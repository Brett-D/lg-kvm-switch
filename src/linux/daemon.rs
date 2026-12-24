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
use std::time::Instant;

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
    loop {
        let mut wait = settings.poll;
        match usb::present_ids() {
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
