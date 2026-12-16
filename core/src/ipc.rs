use crate::protocol::{Button, Haptic};
use crate::{Error, Result};
use evdev::KeyCode;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Status {
    pub controllers: Vec<ControllerStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ControllerStatus {
    pub slot: u8,
    pub mode: String,
    pub battery_percent: Option<u8>,
    pub charging: Option<bool>,
    pub device: String,
    #[serde(default)]
    pub firmware_build_time: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct OskState {
    pub visible: bool,
    #[serde(default)]
    pub shift_held: bool,
    #[serde(default)]
    bindings: OskBindings,
    #[serde(default)]
    active_bindings: u32,
    pub left: OskPad,
    pub right: OskPad,
    #[serde(skip)]
    pad_offsets: [Option<[f32; 2]>; 2],
    session: u64,
    click_sequence: u64,
    click_history_len: u8,
    click_history: [OskClick; OSK_CLICK_HISTORY_LEN],
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OskBindings([u16; Button::ALL.len()]);

impl OskBindings {
    pub fn get(&self, input: Button) -> Option<KeyCode> {
        let code = self.0[input.index()];
        (code != 0).then(|| KeyCode::new(code))
    }

    pub fn iter(&self) -> impl Iterator<Item = (Button, KeyCode)> + '_ {
        Button::ALL
            .into_iter()
            .filter_map(|input| self.get(input).map(|key| (input, key)))
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct OskPad {
    pub touched: bool,
    pub pressed: bool,
    pub position: [f32; 2],
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct OskClick {
    pub sequence: u64,
    pub pad: OskPadSide,
    pub position: [f32; 2],
    #[serde(default)]
    pub shift_held: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum OskPadSide {
    #[default]
    Left,
    Right,
}

pub struct OskClicks<'a> {
    state: &'a OskState,
    sequence: u64,
    remaining: u8,
    missed: u64,
}

const OSK_CLICK_HISTORY_LEN: usize = 16;
const OSK_PAD_MIN_RESPONSE: f32 = 0.15;
const OSK_PAD_FULL_RESPONSE_DISTANCE: f32 = 0.02;
pub const OSK_PAD_LIMIT: f32 = 5.0 / 6.0;

#[derive(Clone)]
pub struct Client {
    path: PathBuf,
}

pub struct OskStream {
    lines: std::io::Lines<BufReader<UnixStream>>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "kebab-case")]
pub enum Request {
    Status,
    ModeSet {
        #[serde(default)]
        slot: Option<u8>,
        name: String,
    },
    ModeNext {
        #[serde(default)]
        slot: Option<u8>,
    },
    Haptic {
        #[serde(default)]
        slot: Option<u8>,
        haptic: Haptic,
    },
    ConfigApply {
        source: String,
    },
    Osk,
    OskHide {
        session: u64,
    },
    Key {
        code: u16,
        shift: bool,
        session: u64,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Response {
    Status { status: Status },
    Done,
    Error { message: String },
}

impl OskState {
    pub fn set_visible(&mut self, visible: bool) {
        if visible && !self.visible {
            self.session = self.session.wrapping_add(1);
            if self.session == 0 {
                self.session = 1;
            }
            self.click_history_len = 0;
        }
        self.visible = visible;
        self.shift_held = false;
        self.active_bindings = 0;
        self.left.touched = false;
        self.left.pressed = false;
        self.right.touched = false;
        self.right.pressed = false;
        self.pad_offsets = [None; 2];
    }

    pub fn session(&self) -> u64 {
        self.session
    }

    pub fn bindings(&self) -> OskBindings {
        self.bindings
    }

    pub fn active_bindings(&self) -> u32 {
        self.active_bindings
    }

    pub fn set_bindings(&mut self, bindings: impl IntoIterator<Item = (Button, KeyCode)>) {
        self.bindings.0.fill(0);
        let mut configured = 0;
        for (input, key) in bindings {
            self.bindings.0[input.index()] = key.code();
            configured |= input.mask();
        }
        self.active_bindings &= configured;
    }

    pub fn set_active_bindings(&mut self, bindings: impl IntoIterator<Item = Button>) {
        self.active_bindings = bindings
            .into_iter()
            .fold(0, |active, input| active | input.mask());
    }

    pub fn update_pad(&mut self, side: OskPadSide, mut pad: OskPad, record_rising_edge: bool) {
        pad.position[0] = pad.position[0].clamp(-OSK_PAD_LIMIT, OSK_PAD_LIMIT);
        pad.position[1] = pad.position[1].clamp(-OSK_PAD_LIMIT, OSK_PAD_LIMIT);
        let click_position = {
            let (previous, offset) = match side {
                OskPadSide::Left => (&mut self.left, &mut self.pad_offsets[0]),
                OskPadSide::Right => (&mut self.right, &mut self.pad_offsets[1]),
            };
            if !pad.touched || !previous.touched {
                *offset = None;
            } else if pad.pressed {
                pad.position = previous.position;
            } else {
                if previous.pressed {
                    *offset = Some([
                        previous.position[0] - pad.position[0],
                        previous.position[1] - pad.position[1],
                    ]);
                }
                for ((current, previous), offset) in pad
                    .position
                    .iter_mut()
                    .zip(previous.position)
                    .zip(offset.unwrap_or_default())
                {
                    *current = (*current + offset).clamp(-OSK_PAD_LIMIT, OSK_PAD_LIMIT);
                    let response = ((*current - previous).abs() / OSK_PAD_FULL_RESPONSE_DISTANCE)
                        .clamp(OSK_PAD_MIN_RESPONSE, 1.0);
                    *current = previous + response * (*current - previous);
                }
            }
            let clicked = record_rising_edge && pad.pressed && !previous.pressed;
            *previous = pad;
            clicked.then_some(pad.position)
        };
        if let Some(position) = click_position {
            self.record_click(side, position);
        }
    }

    pub fn record_click(&mut self, pad: OskPadSide, position: [f32; 2]) {
        let sequence = self.click_sequence;
        self.click_history[sequence as usize % OSK_CLICK_HISTORY_LEN] = OskClick {
            sequence,
            pad,
            position,
            shift_held: self.shift_held,
        };
        self.click_sequence = sequence.wrapping_add(1);
        self.click_history_len = self
            .click_history_len
            .saturating_add(1)
            .min(OSK_CLICK_HISTORY_LEN as u8);
    }

    pub fn click_cursor(&self) -> u64 {
        self.click_sequence
    }

    pub fn clicks_since(&self, cursor: u64) -> OskClicks<'_> {
        let available = u64::from(self.click_history_len.min(OSK_CLICK_HISTORY_LEN as u8));
        let requested = self.click_sequence.wrapping_sub(cursor);
        let missed = requested.saturating_sub(available);
        OskClicks {
            state: self,
            sequence: cursor.wrapping_add(missed),
            remaining: requested.min(available) as u8,
            missed,
        }
    }
}

impl OskClicks<'_> {
    pub fn missed(&self) -> u64 {
        self.missed
    }
}

impl Iterator for OskClicks<'_> {
    type Item = OskClick;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let click = self.state.click_history[self.sequence as usize % OSK_CLICK_HISTORY_LEN];
        debug_assert_eq!(click.sequence, self.sequence);
        self.sequence = self.sequence.wrapping_add(1);
        self.remaining -= 1;
        Some(click)
    }
}

impl Client {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    pub fn status(&self) -> Result<Status> {
        match self.request(Request::Status)? {
            Response::Status { status } => Ok(status),
            _ => Err(Error::message("unexpected daemon response")),
        }
    }

    pub fn set_mode(&self, slot: Option<u8>, name: String) -> Result<()> {
        self.request_done(Request::ModeSet { slot, name })
    }

    pub fn next_mode(&self, slot: Option<u8>) -> Result<()> {
        self.request_done(Request::ModeNext { slot })
    }

    pub fn play_haptic(&self, slot: Option<u8>, haptic: Haptic) -> Result<()> {
        self.request_done(Request::Haptic { slot, haptic })
    }

    pub fn apply_config(&self, source: String) -> Result<()> {
        self.request_done(Request::ConfigApply { source })
    }

    pub fn osk(&self) -> Result<OskStream> {
        let stream = UnixStream::connect(&self.path)?;
        serde_json::to_writer(&stream, &Request::Osk)?;
        (&stream).write_all(b"\n")?;
        Ok(OskStream {
            lines: BufReader::new(stream).lines(),
        })
    }

    pub fn key(&self, code: u16, shift: bool, session: u64) -> Result<()> {
        self.request_done(Request::Key {
            code,
            shift,
            session,
        })
    }

    pub fn hide_osk(&self, session: u64) -> Result<()> {
        self.request_done(Request::OskHide { session })
    }

    fn request_done(&self, request: Request) -> Result<()> {
        match self.request(request)? {
            Response::Done => Ok(()),
            _ => Err(Error::message("unexpected daemon response")),
        }
    }

    fn request(&self, request: Request) -> Result<Response> {
        let stream = UnixStream::connect(&self.path)?;
        serde_json::to_writer(&stream, &request)?;
        (&stream).write_all(b"\n")?;
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response)?;
        match serde_json::from_str(&response)? {
            Response::Error { message } => Err(Error::message(message)),
            response => Ok(response),
        }
    }
}

impl Iterator for OskStream {
    type Item = Result<OskState>;

    fn next(&mut self) -> Option<Self::Item> {
        self.lines.next().map(|line| -> Result<_> {
            let line = line?;
            Ok(serde_json::from_str(&line)?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osk_bindings_replace_previous_keys() {
        let mut state = OskState::default();
        state.set_bindings([
            (Button::L4, KeyCode::KEY_LEFTMETA),
            (Button::X, KeyCode::KEY_BACKSPACE),
        ]);
        assert_eq!(
            state.bindings().get(Button::L4),
            Some(KeyCode::KEY_LEFTMETA)
        );
        assert_eq!(
            state.bindings().get(Button::X),
            Some(KeyCode::KEY_BACKSPACE)
        );
        state.set_active_bindings([Button::L4, Button::X]);
        assert_ne!(state.active_bindings() & Button::L4.mask(), 0);
        assert_ne!(state.active_bindings() & Button::X.mask(), 0);

        state.set_bindings([(Button::L4, KeyCode::KEY_LEFTCTRL)]);
        assert_eq!(
            state.bindings().get(Button::L4),
            Some(KeyCode::KEY_LEFTCTRL)
        );
        assert_eq!(state.bindings().get(Button::X), None);
        assert_ne!(state.active_bindings() & Button::L4.mask(), 0);
        assert_eq!(state.active_bindings() & Button::X.mask(), 0);
    }

    #[test]
    fn press_holds_the_pointer_and_release_rebases_motion() {
        let mut state = OskState::default();
        state.update_pad(
            OskPadSide::Left,
            OskPad {
                touched: true,
                pressed: true,
                position: [0.0, 0.0],
            },
            false,
        );
        assert_eq!(state.left.position, [0.0, 0.0]);
        assert_eq!(state.click_cursor(), 0);

        state.update_pad(
            OskPadSide::Left,
            OskPad {
                touched: true,
                pressed: false,
                position: [0.0, 0.0],
            },
            true,
        );
        state.update_pad(
            OskPadSide::Left,
            OskPad {
                touched: true,
                pressed: true,
                position: [0.005, 0.0],
            },
            true,
        );

        let click = state.clicks_since(0).next().unwrap();
        assert_eq!(click.pad, OskPadSide::Left);
        assert_eq!(click.position, [0.0, 0.0]);
        assert_eq!(state.left.position, click.position);
        assert_eq!(state.click_cursor(), 1);

        state.update_pad(
            OskPadSide::Left,
            OskPad {
                touched: true,
                pressed: true,
                position: [-0.5, 0.5],
            },
            true,
        );
        assert_eq!(state.left.position, click.position);
        assert_eq!(state.click_cursor(), 1);

        state.update_pad(
            OskPadSide::Left,
            OskPad {
                touched: true,
                pressed: false,
                position: [0.5, 0.5],
            },
            true,
        );
        assert_eq!(state.left.position, click.position);

        state.update_pad(
            OskPadSide::Left,
            OskPad {
                touched: true,
                pressed: false,
                position: [0.5, 0.5],
            },
            true,
        );
        assert_eq!(state.left.position, click.position);

        state.update_pad(
            OskPadSide::Left,
            OskPad {
                touched: true,
                pressed: false,
                position: [0.75, 0.25],
            },
            true,
        );
        assert_eq!(state.left.position, [0.25, -0.25]);

        state.update_pad(
            OskPadSide::Left,
            OskPad {
                touched: false,
                pressed: false,
                position: [0.0, 0.0],
            },
            true,
        );
        state.update_pad(
            OskPadSide::Left,
            OskPad {
                touched: true,
                pressed: false,
                position: [0.75, -0.75],
            },
            true,
        );
        assert_eq!(state.left.position, [0.75, -0.75]);
    }

    #[test]
    fn press_on_first_touch_uses_the_current_position() {
        let mut state = OskState::default();
        state.update_pad(
            OskPadSide::Left,
            OskPad {
                touched: true,
                pressed: true,
                position: [0.5, -0.25],
            },
            true,
        );

        assert_eq!(state.left.position, [0.5, -0.25]);
        assert_eq!(state.clicks_since(0).next().unwrap().position, [0.5, -0.25]);
    }

    #[test]
    fn pad_edges_saturate_before_per_axis_filtering() {
        let mut state = OskState::default();
        let mut pad = OskPad {
            touched: true,
            ..Default::default()
        };
        state.update_pad(OskPadSide::Left, pad, false);
        pad.position = [0.005, 0.02];
        state.update_pad(OskPadSide::Left, pad, false);
        assert_eq!(state.left.position, [0.00125, 0.02]);

        pad.position = [-1.0, 1.0];
        state.update_pad(OskPadSide::Left, pad, false);
        assert_eq!(state.left.position, [-OSK_PAD_LIMIT, OSK_PAD_LIMIT]);

        pad.position = [1.0, -1.0];
        state.update_pad(OskPadSide::Right, pad, false);
        assert_eq!(state.right.position, [OSK_PAD_LIMIT, -OSK_PAD_LIMIT]);

        pad.position = [1.0, 0.0];
        state.update_pad(OskPadSide::Left, pad, false);
        assert_eq!(state.left.position[0], OSK_PAD_LIMIT);

        pad.position = [-1.0, 0.0];
        state.update_pad(OskPadSide::Right, pad, false);
        assert_eq!(state.right.position[0], -OSK_PAD_LIMIT);
    }
}
