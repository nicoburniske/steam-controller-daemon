use scd::protocol::{
    ControllerState, Haptic, PROTEUS_PRODUCT_ID, Report, Trackpad, VALVE_VENDOR_ID,
    imu_mode_report, lizard_mode_report, parse_report, trackpad_click_pressure_report,
};
use std::io;
use std::time::{Duration, Instant};

use crate::usb;

const FIRST_INTERFACE: u8 = 2;
pub const SLOT_COUNT: usize = 4;
const CONTROL_TIMEOUT_MS: u32 = 10;

pub struct DeviceManager {
    puck: Option<usb::Device>,
    slots: [Option<Instant>; SLOT_COUNT],
    pending_disconnects: [bool; SLOT_COUNT],
    trackpad_click_pressure: u16,
    last_scan: Instant,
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
            pending_disconnects: [false; SLOT_COUNT],
            trackpad_click_pressure: 25,
            last_scan: Instant::now() - Duration::from_secs(2),
        };
        manager.scan();
        manager
    }

    pub fn poll(&mut self) -> Option<DeviceEvent> {
        if let Some(event) = self.take_pending_disconnect() {
            return Some(event);
        }
        if self.puck.is_none() && self.last_scan.elapsed() >= Duration::from_secs(1) {
            self.scan();
        }

        for slot in 0..SLOT_COUNT {
            if self.slots[slot].is_some_and(|last| last.elapsed() >= Duration::from_millis(750)) {
                self.slots[slot] = None;
                return Some(DeviceEvent::Disconnected { slot });
            }
        }

        let puck = self.puck.as_mut()?;
        let mut report = [0; 64];
        let polled = match puck.poll(&mut report) {
            Ok(report) => report,
            Err(error) => {
                log::warn!("controller read failed: {error}");
                self.reset();
                return self.take_pending_disconnect();
            }
        };
        let (slot, length) = polled?;
        let parsed = parse_report(&report[..length])?;
        let interface = puck.interface(slot);
        match parsed {
            Report::Disconnected if self.slots[slot].is_some() => {
                self.slots[slot] = None;
                Some(DeviceEvent::Disconnected { slot })
            }
            Report::Disconnected => None,
            Report::State(state) => {
                if self.slots[slot].is_none() {
                    let mut configured = self.send_feature(slot, &lizard_mode_report(false))
                        && self.send_feature(slot, &imu_mode_report(true));
                    for pad in [Trackpad::Left, Trackpad::Right] {
                        configured &= self.send_feature(
                            slot,
                            &trackpad_click_pressure_report(pad, self.trackpad_click_pressure),
                        );
                    }
                    if !configured {
                        return self.take_pending_disconnect();
                    }
                    log::info!("controller connected on slot {slot} (puck interface {interface})");
                }
                self.slots[slot] = Some(Instant::now());
                Some(DeviceEvent::State { slot, state })
            }
            Report::Battery { percent, charging } if self.slots[slot].is_some() => {
                Some(DeviceEvent::Battery {
                    slot,
                    percent,
                    charging,
                })
            }
            Report::Battery { .. } => None,
        }
    }

    pub fn any_connected(&self) -> bool {
        self.slots.iter().any(Option::is_some)
    }

    pub fn device_name(&self, slot: usize) -> Option<String> {
        self.slots
            .get(slot)?
            .and(self.puck.as_ref())
            .map(|puck| format!("28de:1304 interface {}", puck.interface(slot)))
    }

    pub fn suppress_lizard_mode(&mut self) {
        let report = lizard_mode_report(false);
        for slot in 0..SLOT_COUNT {
            if self.slots[slot].is_some() && !self.send_feature(slot, &report) && self.puck.is_none()
            {
                break;
            }
        }
    }

    pub fn set_trackpad_click_pressure(&mut self, pressure: u16) {
        self.trackpad_click_pressure = pressure;
        for slot in 0..SLOT_COUNT {
            if self.slots[slot].is_none() {
                continue;
            }
            for pad in [Trackpad::Left, Trackpad::Right] {
                if !self.send_feature(slot, &trackpad_click_pressure_report(pad, pressure))
                    && self.puck.is_none()
                {
                    return;
                }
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
            if is_device_gone(&error) {
                self.reset();
            }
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

    fn reset(&mut self) {
        for slot in 0..SLOT_COUNT {
            if self.slots[slot].take().is_some() {
                self.pending_disconnects[slot] = true;
            }
        }
        self.puck = None;
        self.last_scan = Instant::now() - Duration::from_secs(2);
    }

    fn take_pending_disconnect(&mut self) -> Option<DeviceEvent> {
        for slot in 0..SLOT_COUNT {
            if self.pending_disconnects[slot] {
                self.pending_disconnects[slot] = false;
                return Some(DeviceEvent::Disconnected { slot });
            }
        }
        None
    }

    fn send_feature(&mut self, slot: usize, report: &[u8; 64]) -> bool {
        let Some(puck) = &self.puck else {
            return false;
        };
        match puck.control(slot, report, CONTROL_TIMEOUT_MS) {
            Ok(()) => true,
            Err(error) => {
                log::warn!("controller slot {slot} feature write failed: {error}");
                if is_device_gone(&error) {
                    self.reset();
                }
                false
            }
        }
    }
}

fn is_device_gone(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENODEV | libc::ESHUTDOWN | libc::ENXIO)
    )
}
