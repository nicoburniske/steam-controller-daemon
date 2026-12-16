mod device;
mod gamepad;
mod ipc;
mod mapper;
mod output;
mod usb;

use clap::Parser;
use device::{DeviceEvent, DeviceManager, SLOT_COUNT};
use evdev::KeyCode;
use ipc::Server;
use mapper::{Mapper, Output};
use output::{GamepadOutput, Outputs};
use scd::Result;
use scd::config::{Config, is_keyboard_key};
use scd::ipc::{ControllerStatus, OskPad, OskPadSide, OskState, Request, Response, Status};
use std::fs;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(version, about = "Steam Controller userspace daemon")]
struct Args {
    #[arg(long)]
    config: PathBuf,
    #[arg(long, default_value = "/run/scd/control.sock")]
    socket: PathBuf,
}

struct Controller {
    mapper: Mapper,
    gamepad: GamepadOutput,
    battery: Option<u8>,
    charging: Option<bool>,
    rumble: (u16, u16),
    last_rumble: Instant,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let Args { config, socket } = Args::parse();
    let mut config = Config::parse(&fs::read_to_string(config)?)
        .map_err(|error| scd::Error::message(format_args!("{error:?}")))?;
    let terminated = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, terminated.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, terminated.clone())?;
    let mut device = DeviceManager::new();
    device.set_trackpad_click_pressure(config.click_pressure);
    let mut controllers: [Option<Controller>; SLOT_COUNT] = [const { None }; SLOT_COUNT];
    let mut mapped = Vec::new();
    let mut outputs = Outputs::new()?;
    let (mut ipc, commands) = Server::bind(socket)?;
    let mut keyboard = OskState::default();
    let mut osk_owner: Option<usize> = None;
    keyboard.set_bindings(
        config
            .osk_bindings
            .iter()
            .map(|(&button, &key)| (button, key)),
    );
    ipc.publish_osk(keyboard);
    let mut keyboard_closed_at: Option<Instant> = None;
    let mut last_lizard_refresh = Instant::now();

    log::info!(
        "default mode: {}",
        config.mode_name(config.default_mode)
    );
    while !terminated.load(Ordering::Relaxed) {
        for command in commands.try_iter().take(32) {
            let response = match &command.request {
                Request::Status => {
                    let mut list = Vec::new();
                    for (slot, controller) in controllers.iter().enumerate() {
                        let Some(controller) = controller else {
                            continue;
                        };
                        let Some(name) = device.device_name(slot) else {
                            continue;
                        };
                        list.push(ControllerStatus {
                            slot: slot as u8,
                            mode: controller.mapper.active_mode().to_owned(),
                            battery_percent: controller.battery,
                            charging: controller.charging,
                            device: name,
                        });
                    }
                    Response::Status {
                        status: Status { controllers: list },
                    }
                }
                Request::ModeSet { slot, name } => match resolve_slot(*slot, &controllers) {
                    Ok(slot) => {
                        let result = controllers[slot]
                            .as_mut()
                            .unwrap()
                            .mapper
                            .set_mode(name, &mut mapped);
                        match result {
                            Ok(()) => {
                                emit(
                                    slot,
                                    &mut mapped,
                                    &mut controllers,
                                    &mut outputs,
                                    &mut device,
                                    &mut keyboard,
                                    &mut osk_owner,
                                )?;
                                publish_keyboard(&controllers, osk_owner, &mut keyboard, &mut ipc);
                                Response::Done
                            }
                            Err(error) => Response::Error {
                                message: format!("{error:?}"),
                            },
                        }
                    }
                    Err(message) => Response::Error { message },
                },
                Request::ModeNext { slot } => match resolve_slot(*slot, &controllers) {
                    Ok(slot) => {
                        controllers[slot]
                            .as_mut()
                            .unwrap()
                            .mapper
                            .next_mode(&mut mapped);
                        emit(
                            slot,
                            &mut mapped,
                            &mut controllers,
                            &mut outputs,
                            &mut device,
                            &mut keyboard,
                            &mut osk_owner,
                        )?;
                        publish_keyboard(&controllers, osk_owner, &mut keyboard, &mut ipc);
                        Response::Done
                    }
                    Err(message) => Response::Error { message },
                },
                Request::Haptic { slot, haptic } => match resolve_slot(*slot, &controllers) {
                    Ok(slot) => {
                        device.play_haptic(slot, *haptic);
                        Response::Done
                    }
                    Err(message) => Response::Error { message },
                },
                Request::ConfigApply { source } => match Config::parse(source) {
                    Ok(next) => {
                        device.set_trackpad_click_pressure(next.click_pressure);
                        config = next;
                        keyboard.set_bindings(
                            config
                                .osk_bindings
                                .iter()
                                .map(|(&button, &key)| (button, key)),
                        );
                        for slot in 0..SLOT_COUNT {
                            if let Some(controller) = &mut controllers[slot] {
                                controller.mapper.reload(config.clone(), &mut mapped);
                                emit(
                                    slot,
                                    &mut mapped,
                                    &mut controllers,
                                    &mut outputs,
                                    &mut device,
                                    &mut keyboard,
                                    &mut osk_owner,
                                )?;
                            }
                        }
                        publish_keyboard(&controllers, osk_owner, &mut keyboard, &mut ipc);
                        Response::Done
                    }
                    Err(error) => Response::Error {
                        message: error.to_string(),
                    },
                },
                Request::OskHide { session } => {
                    if *session == 0 || *session != keyboard.session() || !keyboard.visible {
                        Response::Error {
                            message: "keyboard session is no longer active".into(),
                        }
                    } else {
                        if let Some(slot) = osk_owner.take()
                            && let Some(controller) = &mut controllers[slot]
                        {
                            controller.mapper.suspend(&mut mapped);
                            emit(
                                slot,
                                &mut mapped,
                                &mut controllers,
                                &mut outputs,
                                &mut device,
                                &mut keyboard,
                                &mut osk_owner,
                            )?;
                        }
                        keyboard.set_visible(false);
                        keyboard_closed_at = None;
                        publish_keyboard(&controllers, osk_owner, &mut keyboard, &mut ipc);
                        Response::Done
                    }
                }
                Request::Key {
                    code,
                    shift,
                    session,
                } => {
                    let key = KeyCode::new(*code);
                    if *session == 0
                        || *session != keyboard.session()
                        || (!keyboard.visible
                            && !keyboard_closed_at
                                .is_some_and(|closed| closed.elapsed() < Duration::from_secs(1)))
                    {
                        Response::Error {
                            message: "keyboard session is no longer active".into(),
                        }
                    } else if !is_keyboard_key(key) {
                        Response::Error {
                            message: format!("invalid keyboard code {code}"),
                        }
                    } else {
                        outputs.key(key, *shift)?;
                        Response::Done
                    }
                }
                Request::Osk => unreachable!(),
            };
            ipc.respond(command, response);
        }

        if let Some(event) = device.poll() {
            match event {
                DeviceEvent::State { slot, state } => {
                    if controllers[slot].is_none() {
                        let mapper = Mapper::new(config.clone());
                        let mut gamepad = GamepadOutput::new(slot);
                        gamepad.set_gamepad(mapper.gamepad())?;
                        log::info!("slot {slot} active mode: {}", mapper.active_mode());
                        controllers[slot] = Some(Controller {
                            mapper,
                            gamepad,
                            battery: None,
                            charging: None,
                            rumble: (0, 0),
                            last_rumble: Instant::now(),
                        });
                    }
                    let was_visible = keyboard.visible;
                    let osk_active = keyboard.visible && osk_owner == Some(slot);
                    {
                        let controller = controllers[slot].as_mut().unwrap();
                        controller.mapper.process(&state, osk_active, &mut mapped);
                        controller
                            .gamepad
                            .update_source(&state, controller.mapper.gamepad_touchpad());
                    }
                    emit(
                        slot,
                        &mut mapped,
                        &mut controllers,
                        &mut outputs,
                        &mut device,
                        &mut keyboard,
                        &mut osk_owner,
                    )?;
                    match (was_visible, keyboard.visible) {
                        (true, false) => keyboard_closed_at = Some(Instant::now()),
                        (false, true) => keyboard_closed_at = None,
                        _ => {}
                    }
                    if keyboard.visible && osk_owner == Some(slot) {
                        sync_keyboard(&controllers, osk_owner, &mut keyboard);
                        for (side, source) in [
                            (OskPadSide::Left, state.left_pad),
                            (OskPadSide::Right, state.right_pad),
                        ] {
                            keyboard.update_pad(
                                side,
                                OskPad {
                                    touched: source.touched,
                                    pressed: source.clicked,
                                    position: source.position,
                                },
                                was_visible,
                            );
                        }
                    }
                    ipc.publish_osk(keyboard);
                }
                DeviceEvent::Battery {
                    slot,
                    percent,
                    charging,
                } => {
                    if let Some(controller) = &mut controllers[slot] {
                        controller.battery = Some(percent);
                        controller.charging = Some(charging);
                        controller.gamepad.set_battery(percent);
                    }
                }
                DeviceEvent::Disconnected { slot } => {
                    if let Some(mut controller) = controllers[slot].take() {
                        controller.mapper.release_all(&mut mapped);
                        for output in mapped.drain(..) {
                            outputs.emit(&output)?;
                        }
                        if osk_owner == Some(slot) {
                            osk_owner = None;
                            keyboard.set_visible(false);
                            keyboard_closed_at = None;
                            publish_keyboard(&controllers, osk_owner, &mut keyboard, &mut ipc);
                        }
                        log::info!("controller disconnected on slot {slot}");
                    }
                }
            }
        }

        if device.any_connected() && last_lizard_refresh.elapsed() >= Duration::from_secs(3) {
            device.suppress_lizard_mode();
            last_lizard_refresh = Instant::now();
        }
        for (slot, controller) in controllers.iter_mut().enumerate() {
            let Some(controller) = controller else {
                continue;
            };
            if let Some(next) = controller.gamepad.poll_rumble()? {
                controller.rumble = next;
                device.rumble(slot, controller.rumble.0, controller.rumble.1);
                controller.last_rumble = Instant::now();
            } else if controller.rumble != (0, 0)
                && controller.last_rumble.elapsed() >= Duration::from_millis(40)
            {
                device.rumble(slot, controller.rumble.0, controller.rumble.1);
                controller.last_rumble = Instant::now();
            }
        }
        if !device.any_connected() {
            thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(())
}

fn resolve_slot(
    slot: Option<u8>,
    controllers: &[Option<Controller>; SLOT_COUNT],
) -> std::result::Result<usize, String> {
    if let Some(slot) = slot {
        let index = usize::from(slot);
        if index < SLOT_COUNT && controllers[index].is_some() {
            Ok(index)
        } else {
            Err(format!("controller slot {slot} is not connected"))
        }
    } else {
        let mut found = None;
        for (index, controller) in controllers.iter().enumerate() {
            if controller.is_some() {
                if found.is_some() {
                    return Err("multiple controllers connected; pass --slot".into());
                }
                found = Some(index);
            }
        }
        found.ok_or_else(|| "no controller connected".into())
    }
}

fn emit(
    slot: usize,
    mapped: &mut Vec<Output>,
    controllers: &mut [Option<Controller>; SLOT_COUNT],
    outputs: &mut Outputs,
    device: &mut DeviceManager,
    keyboard: &mut OskState,
    osk_owner: &mut Option<usize>,
) -> Result<()> {
    if mapped
        .iter()
        .any(|output| matches!(output, Output::KeyboardToggle))
    {
        mapped.retain(|output| !matches!(output, Output::KeyboardToggle));
        if keyboard.visible {
            if let Some(owner) = osk_owner.take() {
                if owner == slot {
                    if let Some(controller) = &mut controllers[slot] {
                        controller.mapper.suspend(mapped);
                    }
                } else if let Some(owner_controller) = &mut controllers[owner] {
                    let mut released = Vec::new();
                    owner_controller.mapper.suspend(&mut released);
                    for output in released {
                        owner_controller.gamepad.emit(&output)?;
                        outputs.emit(&output)?;
                    }
                }
            }
            keyboard.set_visible(false);
        } else {
            if let Some(controller) = &mut controllers[slot] {
                controller.mapper.suspend(mapped);
            }
            keyboard.set_visible(true);
            *osk_owner = Some(slot);
        }
    }
    let Some(controller) = &mut controllers[slot] else {
        mapped.clear();
        return Ok(());
    };
    for output in mapped.drain(..) {
        match output {
            Output::ModeChanged { name, haptic } => {
                log::info!("slot {slot} active mode: {name}");
                controller.gamepad.set_gamepad(controller.mapper.gamepad())?;
                if let Some(haptic) = haptic {
                    device.play_haptic(slot, haptic);
                }
            }
            Output::TrackpadHaptic { pad } => {
                device.play_haptic(
                    slot,
                    scd::protocol::Haptic::TrackpadClick {
                        trackpad: pad,
                        gain: -15,
                    },
                );
            }
            Output::GamepadButton { .. } | Output::GamepadAxis { .. } => {
                controller.gamepad.emit(&output)?;
            }
            output => outputs.emit(&output)?,
        }
    }
    Ok(())
}

fn sync_keyboard(
    controllers: &[Option<Controller>; SLOT_COUNT],
    osk_owner: Option<usize>,
    keyboard: &mut OskState,
) {
    if keyboard.visible
        && let Some(owner) = osk_owner
        && let Some(controller) = &controllers[owner]
    {
        keyboard.set_active_bindings(controller.mapper.active_osk_bindings());
        keyboard.shift_held = controller.mapper.keyboard_shifted();
    }
}

fn publish_keyboard(
    controllers: &[Option<Controller>; SLOT_COUNT],
    osk_owner: Option<usize>,
    keyboard: &mut OskState,
    ipc: &mut Server,
) {
    sync_keyboard(controllers, osk_owner, keyboard);
    ipc.publish_osk(*keyboard);
}
