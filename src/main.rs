mod camera;
mod config;
mod controller;
mod encoder;
mod live;
mod logging;
mod motion;
mod overlay;
mod pre_roll;
mod process_guard;
mod recording;
mod shutdown;
mod state;
mod storage;

use anyhow::{Context, Result, bail};
use config::Config;
use std::{
    path::PathBuf,
    process::ExitCode,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

fn run(config: &Config, quit: &AtomicBool) -> Result<()> {
    storage::prepare_recording(&config.recording)?;
    tracing::info!(
        camera_index = config.camera.index,
        output_dir = %config.recording.output_dir.display(),
        "monitoring camera"
    );
    let mode = if !config.recording.enabled {
        "disabled"
    } else if config.motion.enabled {
        "motion-triggered"
    } else {
        "continuous"
    };
    tracing::info!(mode, "recording mode");
    if config.recording.enabled && config.recording.retention_seconds > 0 {
        tracing::info!(
            retention_seconds = config.recording.retention_seconds,
            cleanup_interval_seconds = 60,
            "recording retention enabled"
        );
    }
    let stream = live::LiveServer::start(&config.stream, &config.camera)?;
    while !quit.load(Ordering::Relaxed) {
        let _capture = tracing::info_span!(
            "camera_capture",
            camera_index = config.camera.index,
            camera_id = tracing::field::Empty
        )
        .entered();
        let result = camera::run(config, quit, stream.as_ref().map(|server| server.hub()));
        if quit.load(Ordering::Relaxed) {
            result?;
            break;
        }
        if let Err(error) = &result {
            tracing::error!(error = %format_args!("{error:#}"), "camera capture failed");
        }
        tracing::warn!(
            restart_seconds = config.camera.restart_seconds,
            "reinitializing camera"
        );
        let until = Instant::now() + Duration::from_secs(config.camera.restart_seconds);
        while Instant::now() < until && !quit.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(100));
        }
    }
    tracing::info!("stopped");
    Ok(())
}

fn main() -> ExitCode {
    logging::init();
    let _runtime = tracing::info_span!("pivigil", version = env!("CARGO_PKG_VERSION")).entered();
    match application() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = %format_args!("{error:#}"), "application failed");
            ExitCode::FAILURE
        }
    }
}

fn application() -> Result<()> {
    let mut config_path = PathBuf::from("/etc/pivigil.toml");
    let mut check = false;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--config") => {
                config_path = args.next().context("--config requires a path")?.into()
            }
            Some("--check-config") => check = true,
            Some("--version") => {
                println!("pivigil {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            Some("--help" | "-h") => {
                println!(
                    "pivigil [--config PATH] [--check-config]\n\n\
                    Direct libcamera motion recorder with hardware or software H.264 encoding.\n\
                    Default config: /etc/pivigil.toml\n\
                    Runs in the foreground; no child processes are permitted.\n\
                    --check-config validates configuration without accessing camera hardware."
                );
                return Ok(());
            }
            _ => bail!("unknown argument {}; use --help", arg.to_string_lossy()),
        }
    }
    let config = Config::load(&config_path)?;
    if check {
        let _ =
            overlay::VideoOverlay::new(&config.overlay, config.camera.width, config.camera.height)?;
        println!("configuration valid");
        return Ok(());
    }
    let quit = shutdown::install()?;
    // SAFETY: umask takes an integer and retains no pointers.
    unsafe {
        libc::umask(0o027);
    }
    // Install before libcamera initializes any threads or IPA modules. All threads inherit it.
    process_guard::install()?;
    run(&config, quit)
}
