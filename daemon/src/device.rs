use scd::protocol::{
    ControllerState, Haptic, PROTEUS_PRODUCT_ID, Report, Trackpad, VALVE_VENDOR_ID,
    get_attributes_report, imu_mode_report, lizard_mode_report, parse_firmware_build_time,
    parse_report, trackpad_click_pressure_report,
};
use std::io;
use std::thread;
use std::time::{Duration, Instant};

use crate::usb;

const FIRST_INTERFACE: u8 = 2;
pub const SLOT_COUNT: usize = 4;
const CONTROL_TIMEOUT_MS: u32 = 10;

pub struct DeviceManager {
    puck: Option<usb::Device>,
    slots: [Option<Instant>; SLOT_COUNT],
    trackpad_click_pressure: u16,
    last_scan: Instant,
    last_lizard_refresh: Instant,
}

pub enum DeviceEvent {
    State {
        slot: usize,
        state: ControllerState,
    },
    Battery {
        slot: usize,
        percent: u8,
        charging: bool,
    },
    Disconnected {
        slot: usize,
    },
}

impl DeviceManager {
    pub fn new() -> Self {
        let mut manager = Self {
            puck: None,
            slots: [None; SLOT_COUNT],
            trackpad_click_pressure: 25,
            last_scan: Instant::now() - Duration::from_secs(2),
            last_lizard_refresh: Instant::now(),
        };
        manager.scan();
        manager
    }

    pub fn poll(&mut self, events: &mut Vec<DeviceEvent>) {
        if self.puck.is_none() {
            if self.last_scan.elapsed() >= Duration::from_secs(1) {
                self.scan();
            }
            if self.puck.is_none() {
                thread::sleep(Duration::from_millis(1));
                return;
            }
        }

        for slot in 0..SLOT_COUNT {
            if self.slots[slot].is_some_and(|last| last.elapsed() >= Duration::from_millis(750)) {
                self.slots[slot] = None;
                events.push(DeviceEvent::Disconnected { slot });
            }
        }

        if self.last_lizard_refresh.elapsed() >= Duration::from_secs(3) {
            let report = lizard_mode_report(false);
            for slot in 0..SLOT_COUNT {
                if self.slots[slot].is_some() {
                    self.send_feature(slot, &report);
                }
            }
            self.last_lizard_refresh = Instant::now();
        }

        let Some(puck) = self.puck.as_mut() else {
            return;
        };
        let mut report = [0; 64];
        let polled = match puck.poll(&mut report) {
            Ok(report) => report,
            Err(error) => {
                log::warn!("controller read failed: {error}");
                for slot in 0..SLOT_COUNT {
                    if self.slots[slot].take().is_some() {
                        events.push(DeviceEvent::Disconnected { slot });
                    }
                }
                self.puck = None;
                self.last_scan = Instant::now() - Duration::from_secs(2);
                return;
            }
        };
        let Some((slot, length)) = polled else {
            return;
        };
        let Some(parsed) = parse_report(&report[..length]) else {
            return;
        };
        let interface = puck.interface(slot);
        match parsed {
            Report::Disconnected if self.slots[slot].take().is_some() => {
                events.push(DeviceEvent::Disconnected { slot });
            }
            Report::Disconnected => {}
            Report::State(state) => {
                if self.slots[slot].is_none() {
                    let configured = self.send_feature(slot, &lizard_mode_report(false))
                        && self.send_feature(slot, &imu_mode_report(true))
                        && [Trackpad::Left, Trackpad::Right].into_iter().all(|pad| {
                            self.send_feature(
                                slot,
                                &trackpad_click_pressure_report(pad, self.trackpad_click_pressure),
                            )
                        });
                    if !configured {
                        return;
                    }
                    log::info!("controller connected on slot {slot} (puck interface {interface})");
                }
                self.slots[slot] = Some(Instant::now());
                events.push(DeviceEvent::State { slot, state });
            }
            Report::Battery { percent, charging } if self.slots[slot].is_some() => {
                events.push(DeviceEvent::Battery {
                    slot,
                    percent,
                    charging,
                });
            }
            Report::Battery { .. } => {}
        }
    }

    pub fn device_name(&self, slot: usize) -> Option<String> {
        self.slots
            .get(slot)?
            .and(self.puck.as_ref())
            .map(|puck| format!("28de:1304 interface {}", puck.interface(slot)))
    }

    pub fn query_firmware(&self, slot: usize) -> Option<u32> {
        let puck = self.puck.as_ref()?;
        if !self.send_feature(slot, &get_attributes_report()) {
            return None;
        }
        let mut response = [0; 64];
        for _ in 0..10 {
            thread::sleep(Duration::from_millis(5));
            match puck.control_in(slot, &mut response, CONTROL_TIMEOUT_MS) {
                Ok(length) => {
                    if let Some(build_time) = parse_firmware_build_time(&response[..length]) {
                        return Some(build_time);
                    }
                }
                Err(error) if error.raw_os_error() == Some(libc::EPIPE) => {}
                Err(error) => {
                    log::warn!("controller slot {slot} feature read failed: {error}");
                    return None;
                }
            }
        }
        None
    }

    pub fn set_trackpad_click_pressure(&mut self, pressure: u16) {
        self.trackpad_click_pressure = pressure;
        for slot in 0..SLOT_COUNT {
            if self.slots[slot].is_none() {
                continue;
            }
            for pad in [Trackpad::Left, Trackpad::Right] {
                self.send_feature(slot, &trackpad_click_pressure_report(pad, pressure));
            }
        }
    }

    pub fn rumble(&mut self, slot: usize, low_frequency: u16, high_frequency: u16) {
        self.play_haptic(
            slot,
            Haptic::Rumble {
                low_frequency,
                high_frequency,
            },
        );
    }

    pub fn play_haptic(&mut self, slot: usize, haptic: Haptic) {
        if self.slots.get(slot).and_then(|slot| *slot).is_none() {
            return;
        }
        let Some(puck) = self.puck.as_mut() else {
            return;
        };
        let mut report = [0; 10];
        let length = haptic.encode(&mut report);
        if let Err(error) = puck.write(slot, &report[..length]) {
            log::warn!("controller slot {slot} haptic write failed: {error}");
        }
    }

    fn scan(&mut self) {
        self.last_scan = Instant::now();
        match usb::Device::open(
            VALVE_VENDOR_ID,
            PROTEUS_PRODUCT_ID,
            FIRST_INTERFACE..FIRST_INTERFACE + SLOT_COUNT as u8,
        ) {
            Ok(puck) => {
                self.puck = Some(puck);
                log::info!("claimed {SLOT_COUNT} Steam Controller puck slots");
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => log::warn!("could not open Steam Controller puck: {error}"),
        }
    }

    fn send_feature(&self, slot: usize, report: &[u8; 64]) -> bool {
        let Some(puck) = &self.puck else {
            return false;
        };
        match puck.control(slot, report, CONTROL_TIMEOUT_MS) {
            Ok(()) => true,
            Err(error) => {
                log::warn!("controller slot {slot} feature write failed: {error}");
                false
            }
        }
    }
}
