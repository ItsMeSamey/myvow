mod app;
mod audio;
mod background_status;
mod audio_preference_store;
mod connection_intent_store;
mod ipc;
mod media;
mod media_art;
mod smoke;
mod virtual_audio;
mod wake;

use std::{env, io, process::ExitCode};

pub(crate) const APP_NAME: &str = "VOW";

fn main() -> ExitCode {
    let result = match env::args_os().skip(1).collect::<Vec<_>>().as_slice() {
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
            println!("{APP_NAME} service  --daemon  --devices  --smoke  --artwork-license  --dbus-license  --lc3-license  --opus-license");
            Ok(())
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unknown arguments. Use --help for usage.",
        )),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("VOW: {error}");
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
