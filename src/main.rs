mod bot;
mod config;
mod eq;
mod player;
mod recent;
mod source;
mod spotify;
mod tools;

use config::LogLevel;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;
use tracing::{Level, error, info, warn};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::prelude::*;

/// Where the Spotify login and the cookies file are kept. It holds logged-in sessions, so only
/// this user gets in.
const DATA: &str = "data";

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> ExitCode {
    let config = match config::load() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let dev = cfg!(debug_assertions);
    let level = std::env::var("RUST_LOG")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(match config.log_level {
            LogLevel::Error => Level::ERROR,
            LogLevel::Warn => Level::WARN,
            LogLevel::Info if dev => Level::DEBUG,
            LogLevel::Info => Level::INFO,
            LogLevel::Debug => Level::DEBUG,
        });
    let filter = if level >= Level::DEBUG {
        Targets::new()
            .with_default(Level::WARN)
            .with_target("musicart", level)
            .with_target("songbird", Level::DEBUG)
            .with_target("serenity", Level::INFO)
    } else {
        Targets::new()
            .with_default(Level::WARN)
            .with_target("musicart", level)
    };
    tracing_subscriber::fmt()
        .with_target(false)
        .with_max_level(level)
        .finish()
        .with(filter)
        .init();

    info!("musicart v{} starting", env!("CARGO_PKG_VERSION"));
    if level >= Level::DEBUG {
        tracing::debug!("debug logging enabled (dev profile: {dev}, level: {level})");
    }

    if let Err(e) = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(DATA)
    {
        warn!("couldn't create {DATA}/, so a Spotify login or cookies can't be kept there: {e}");
    }

    let ytdlp = source::Ytdlp;
    if let Some(path) = ytdlp.cookies_file() {
        info!("YouTube cookies found at {path} (used when challenged)");
    } else {
        tracing::debug!("no YouTube cookies found in data/");
    }

    let dj_roles: Vec<_> = config
        .dj_role_ids
        .into_iter()
        .filter(|&id| id != 0)
        .map(serenity::all::RoleId::new)
        .collect();
    let control = std::sync::Mutex::new(bot::Control::new(!dj_roles.is_empty()));
    let settings = Arc::new(bot::Settings {
        finder: source::Finder::new(
            ytdlp,
            Some(config.togematch_api).filter(|t| !t.is_empty()),
            config.spotify.then(|| spotify::LOGIN.into()),
        ),
        idle_timeout: Duration::from_secs(config.idle_timeout),
        track_status: config.track_status,
        announce_tracks: config.announce_tracks,
        dj_roles,
        stun: Some(config.stun).filter(|s| !s.is_empty()),
        control,
    });
    if settings.finder.spotify.is_some() {
        let signing_in = settings.clone();
        tokio::spawn(async move {
            if let Some(spotify) = &signing_in.finder.spotify {
                spotify.run().await;
            }
        });
    }
    let updates = settings.clone();
    tokio::spawn(async move {
        // downloads yt-dlp and deno on the first start, so the first lookup doesn't wait for them
        if let Err(e) = tools::ready().await {
            error!("yt-dlp: {e}");
        }
        loop {
            updates.finder.ytdlp.update(Duration::ZERO).await;
            tokio::time::sleep(source::UPDATE_EVERY).await;
        }
    });
    let mut running = JoinSet::new();
    let mut shards = Vec::new();
    for (name, bot) in config.bot {
        match bot::client(&name, &bot, settings.clone()).await {
            Ok(mut client) => {
                shards.push(client.shard_manager.clone());
                running.spawn(async move {
                    if let Err(e) = client.start().await {
                        error!("{name}: stopped: {e}");
                    }
                });
            }
            Err(e) => error!("{name}: couldn't log in: {e}"),
        }
    }

    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
        _ = async { while running.join_next().await.is_some() {} } => {
            error!("no bots left running");
            return ExitCode::FAILURE;
        }
    }
    info!("shutting down");
    for shard_manager in shards {
        shard_manager.shutdown_all().await;
    }
    ExitCode::SUCCESS
}

/// Writes a file atomically and readable by this user only.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let _ = fs::remove_file(&tmp);
    let write = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if write.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write
}

/// Looks for a YouTube cookies file in `dir` (e.g. cookies.txt, youtube-cookies.txt,
/// www.youtube.com_cookies.txt, or any file containing "cookie").
pub fn find_cookies(dir: &str) -> Option<PathBuf> {
    let non_empty = |p: &Path| fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0);
    for name in [
        "cookies.txt",
        "youtube-cookies.txt",
        "www.youtube.com_cookies.txt",
        "cookies",
    ] {
        let path = Path::new(dir).join(name);
        if non_empty(&path) {
            return Some(path);
        }
    }
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            non_empty(p)
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    let n = n.to_ascii_lowercase();
                    n.contains("cookie") && !n.ends_with(".tmp")
                })
        })
        .min()
}
