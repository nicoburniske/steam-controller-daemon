use clap::{Parser, Subcommand};
use scd::protocol::Haptic;
use scd::{Client, Config};
use std::fs;
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Control the Steam Controller daemon")]
struct Args {
    #[arg(long, default_value = "/run/scd/control.sock")]
    socket: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Status {
        #[arg(long)]
        json: bool,
    },
    Mode {
        #[arg(long)]
        slot: Option<u8>,
        #[command(subcommand)]
        action: Option<ModeAction>,
    },
    Haptic {
        #[arg(long)]
        slot: Option<u8>,
        #[command(subcommand)]
        haptic: HapticCommand,
    },
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    Apply { path: PathBuf },
    Validate { path: PathBuf },
}

#[derive(Subcommand)]
enum HapticCommand {
    /// play a fixed-frequency tone
    Tone {
        /// frequency in hertz
        frequency: u16,
        /// duration in milliseconds
        #[arg(long, default_value_t = 100)]
        duration_ms: u16,
        /// strength, where 0 is strongest and negative values are quieter
        #[arg(long, default_value_t = -10, allow_hyphen_values = true)]
        gain: i8,
    },
    /// sweep logarithmically between two frequencies
    Sweep {
        /// starting frequency in hertz
        start_frequency: u16,
        /// ending frequency in hertz
        end_frequency: u16,
        /// duration in milliseconds
        #[arg(long, default_value_t = 120)]
        duration_ms: u16,
        /// strength, where 0 is strongest and negative values are quieter
        #[arg(long, default_value_t = -10, allow_hyphen_values = true)]
        gain: i8,
    },
    /// alternate the haptics on and off
    Pulse {
        /// active time in microseconds
        #[arg(long, default_value_t = 625)]
        on_us: u16,
        /// inactive time in microseconds
        #[arg(long, default_value_t = 625)]
        off_us: u16,
        /// number of pulses
        #[arg(long, default_value_t = 48)]
        repeat: u16,
    },
    /// play a built-in controller script
    Script {
        /// firmware script number
        script: u8,
        /// strength, where 0 is strongest and negative values are quieter
        #[arg(long, default_value_t = -10, allow_hyphen_values = true)]
        gain: i8,
    },
}

#[derive(Subcommand)]
enum ModeAction {
    Set { name: String },
    Next,
}

fn main() -> scd::Result<()> {
    let args = Args::parse();
    let client = Client::new(args.socket);
    match args.command {
        Command::Status { json: true } => {
            println!("{}", serde_json::to_string(&client.status()?)?)
        }
        Command::Status { json: false } => {
            let status = client.status()?;
            if status.controllers.is_empty() {
                println!("connected: false");
            } else {
                for controller in status.controllers {
                    println!("slot {}: {}", controller.slot, controller.device);
                    println!("  mode: {}", controller.mode);
                    if let Some(firmware) = controller.firmware_build_time {
                        println!("  firmware: {firmware}");
                    }
                    if let Some(battery) = controller.battery_percent {
                        println!(
                            "  battery: {battery}%{}",
                            if controller.charging == Some(true) {
                                " (charging)"
                            } else {
                                ""
                            }
                        );
                    }
                }
            }
        }
        Command::Mode { slot, action: None } => {
            let status = client.status()?;
            if let Some(slot) = slot {
                let controller = status
                    .controllers
                    .into_iter()
                    .find(|controller| controller.slot == slot)
                    .ok_or_else(|| {
                        scd::Error::message(format!("controller slot {slot} is not connected"))
                    })?;
                println!("{}", controller.mode);
            } else {
                match status.controllers.as_slice() {
                    [] => return Err(scd::Error::message("no controller connected")),
                    [controller] => println!("{}", controller.mode),
                    controllers => {
                        for controller in controllers {
                            println!("slot {}: {}", controller.slot, controller.mode);
                        }
                    }
                }
            }
        }
        Command::Mode {
            slot,
            action: Some(ModeAction::Set { name }),
        } => client.set_mode(slot, name)?,
        Command::Mode {
            slot,
            action: Some(ModeAction::Next),
        } => client.next_mode(slot)?,
        Command::Haptic { slot, haptic } => {
            let haptic = match haptic {
                HapticCommand::Tone {
                    frequency,
                    duration_ms,
                    gain,
                } => Haptic::Tone {
                    gain,
                    frequency,
                    duration_ms,
                },
                HapticCommand::Sweep {
                    start_frequency,
                    end_frequency,
                    duration_ms,
                    gain,
                } => Haptic::LogSweep {
                    gain,
                    duration_ms,
                    start_frequency,
                    end_frequency,
                },
                HapticCommand::Pulse {
                    on_us,
                    off_us,
                    repeat,
                } => Haptic::Pulse {
                    on_us,
                    off_us,
                    repeat,
                },
                HapticCommand::Script { script, gain } => Haptic::Script { script, gain },
            };
            client.play_haptic(slot, haptic)?;
        }
        Command::Config {
            action: ConfigAction::Apply { path },
        } => client.apply_config(fs::read_to_string(path)?)?,
        Command::Config {
            action: ConfigAction::Validate { path },
        } => {
            Config::parse(&fs::read_to_string(path)?)
                .map_err(|error| scd::Error::message(format_args!("{error:?}")))?;
            println!("configuration is valid");
        }
    }
    Ok(())
}
