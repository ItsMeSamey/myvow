mod app;
mod audio;
mod audio_preference_store;
mod background_status;
mod connection_intent_store;
mod gui;
mod ipc;
mod media;
mod media_art;
mod smoke;
mod virtual_audio;
mod wake;

use std::{env, io, process::ExitCode};

pub(crate) const APP_NAME: &str = "VOW";

fn main() -> ExitCode {
    let args = env::args_os().collect::<Vec<_>>();
    let mode = args.get(1).map(|arg| arg.to_string_lossy());
    let result = match &args[1..] {
        [arg] if arg == "--daemon" => ipc::run_daemon(),
        [arg] if arg == "--desktop-media-session" => media::desktop_bus::run(),
        [arg] if arg == "--smoke" => smoke::run(),
        [arg] if arg == media_art::THUMBNAIL_MODE => media_art::run_thumbnail(),
        [arg] if arg == "--devices" => list_devices(),
        [arg] if arg == "--artwork-license" => {
            print!("{}", include_str!("../notices/artwork.txt"));
            Ok(())
        }
        [arg] if arg == "--dbus-license" => {
            print!("{}", include_str!("../notices/dbus.txt"));
            Ok(())
        }
        [arg] if arg == "--lc3-license" => {
            print!(
                "{}\n{}",
                include_str!("../../airbridge-core/vendor/notices/liblc3/NOTICE.txt"),
                include_str!("../../airbridge-core/vendor/notices/liblc3/LICENSE"),
            );
            Ok(())
        }
        [arg] if arg == "--opus-license" => {
            println!(
                "{}\n\n{}\n\n{}\n\n{}\n\n{}",
                include_str!("../../airbridge-core/vendor/notices/opus/NOTICE.txt").trim_end(),
                include_str!("../../airbridge-core/vendor/notices/opus/COPYING").trim_end(),
                include_str!("../../airbridge-core/vendor/notices/opus/LICENSE_PLEASE_READ.txt")
                    .trim_end(),
                include_str!("../../airbridge-core/vendor/notices/opus/libopus_sys-LICENSE")
                    .trim_end(),
                include_str!("../../airbridge-core/vendor/notices/opus/libopus_sys-LICENSE-old")
                    .trim_end(),
            );
            Ok(())
        }
        [arg] if arg == "--help" || arg == "-h" => {
            println!("{APP_NAME}  [--login]  --daemon  --devices  --smoke  --artwork-license  --dbus-license  --lc3-license  --opus-license");
            Ok(())
        }
        [arg, ..]
            if matches!(
                arg.to_str(),
                Some(
                    "--daemon"
                        | "--desktop-media-session"
                        | "--smoke"
                        | "--normalize-local-artwork"
                        | "--devices"
                        | "--artwork-license"
                        | "--dbus-license"
                        | "--lc3-license"
                        | "--opus-license"
                        | "--help"
                        | "-h"
                )
            ) =>
        {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "This mode takes no additional arguments. Use --help for usage.",
            ))
        }
        // Preserve the original Qt default/--login and QApplication arguments.
        _ => {
            return match gui::run(&args) {
                Ok(code) => ExitCode::from(code as u8),
                Err(error) => {
                    eprintln!("MyVow GUI: {error}");
                    ExitCode::FAILURE
                }
            }
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("MyVow {}: {error}", mode.as_deref().unwrap_or("GUI"));
            ExitCode::FAILURE
        }
    }
}

fn list_devices() -> io::Result<()> {
    let devices = audio::discover()?;
    for (title, devices) in [
        ("Capture sources", devices.captures),
        ("Playback outputs", devices.outputs),
    ] {
        println!("{title}");
        if devices.is_empty() {
            println!("  (none)");
        }
        for device in devices {
            println!("  {}  [{}]", device.title(), device.name);
        }
    }
    Ok(())
}
