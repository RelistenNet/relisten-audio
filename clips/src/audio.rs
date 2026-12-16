//! nginx fetches recordings. Publish only complete, validated files by renaming
//! on the same volume as the destination.
use crate::{
    CACHE,
    error::{Failure, Result},
    request::ClipRange,
};
use axum::http::StatusCode;
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tokio::task::spawn_blocking;

pub async fn fetch(
    client: reqwest::Client,
    provider_uri: Option<String>,
    target: PathBuf,
) -> Result<()> {
    let uri =
        provider_uri.ok_or_else(|| Failure::new(StatusCode::NOT_FOUND, "recording_not_found"))?;

    // nginx stores the entire recording alongside its final path. Remove any
    // interrupted fill before asking for another under the same recording lock.
    let pending = tempfile::TempPath::try_from_path(target.with_added_extension("pending"))?;
    if tokio::fs::try_exists(&pending).await? {
        tokio::fs::remove_file(&pending).await?;
    }
    let mut response = client
        .get(format!("http://127.0.0.1:8092/{uri}"))
        .send()
        .await?
        .error_for_status()?;
    if response.status() != StatusCode::OK {
        return Err(
            Failure::new(StatusCode::BAD_GATEWAY, "unexpected_provider_status")
                .detail(response.status()),
        );
    }
    // The loopback route sends an empty body once proxy_store has finished.
    // Don't buffer audio in Rust if a misconfigured proxy sends the file.
    if response.chunk().await?.is_some() {
        return Err(Failure::new(StatusCode::BAD_GATEWAY, "unexpected_recording_body").detail(uri));
    }
    if !tokio::fs::try_exists(&pending).await? {
        return Err(Failure::new(StatusCode::BAD_GATEWAY, "recording_not_stored").detail(uri));
    }

    spawn_blocking(move || {
        duration(&pending)?;
        pending.persist(target).map_err(|err| err.error)?;
        Ok(())
    })
    .await?
}

pub async fn render(source: PathBuf, range: ClipRange, target: PathBuf) -> Result<()> {
    spawn_blocking(move || cut(&source, range, &target)).await?
}

fn cut(source: &Path, range: ClipRange, target: &Path) -> Result<()> {
    let work = tempfile::tempdir_in(Path::new(CACHE).join("work"))?;
    let output = work.path().join("clip.mp3");
    let mut result = split(source, range, work.path())?;
    if xing_without_lame(&result) {
        // Keep reservoir handling enabled so the first frames decode correctly.
        // Only the temporary copy loses its Xing header.
        eprintln!("{}", json!({"event": "clip_xing_retry", "source": source}));
        let copy = work.path().join("without-xing.mp3");
        copy_without_xing(source, &copy)?;
        result = split(&copy, range, work.path())?;
    }
    if !result.status.success() {
        let detail = diagnostic(&result);
        if detail.contains("error: begin point out of file") {
            return Err(
                Failure::new(StatusCode::UNPROCESSABLE_ENTITY, "clip_start_out_of_range")
                    .detail(detail),
            );
        }
        return Err(Failure::new(StatusCode::INTERNAL_SERVER_ERROR, "split_failed").detail(detail));
    }

    // Catalog durations have whole-second precision at EOF.
    let expected = range.seconds();
    let actual = duration(&output)?;
    if !(expected - 1.0..=expected + 0.1).contains(&actual) {
        return Err(
            Failure::new(StatusCode::UNPROCESSABLE_ENTITY, "clip_duration_mismatch")
                .detail(format!("expected {expected}s, got {actual}s")),
        );
    }
    fs::create_dir_all(target.parent().expect("clip has a recording directory"))?;
    fs::rename(output, target)?;
    Ok(())
}

fn command(program: &str, timeout_seconds: u32) -> Command {
    let mut command = Command::new("timeout");
    command
        .args(["-k", "2"])
        .arg(timeout_seconds.to_string())
        .arg(program);
    command
}

fn diagnostic(output: &Output) -> String {
    let tail = &output.stderr[output.stderr.len().saturating_sub(512)..];
    format!(
        "{}: {}",
        output.status,
        String::from_utf8_lossy(tail).trim()
    )
}

fn split(source: &Path, range: ClipRange, directory: &Path) -> Result<Output> {
    // Frame mode (-f) handles VBR. Reservoir mode (-b) includes the audio
    // referenced by the first MP3 frames without re-encoding the clip.
    command("mp3splt", 60)
        .args(["-Q", "-n", "-f", "-b"])
        .arg("-d")
        .arg(directory)
        .args(["-o", "clip"])
        .arg(source)
        .arg(split_time(range.start_ms))
        .arg(split_time(range.end_ms))
        .output()
        .map_err(|err| Failure::new(StatusCode::INTERNAL_SERVER_ERROR, "split_failed").detail(err))
}

// mp3splt uses minutes.seconds.hundredths even for recordings over an hour.
fn split_time(ms: u32) -> String {
    let ticks = (ms + 5) / 10;
    let minutes = ticks / 6000;
    let seconds = ticks / 100 % 60;
    let hundredths = ticks % 100;
    format!("{minutes}.{seconds:02}.{hundredths:02}")
}

// mp3splt uses exit code 1 for unrelated errors too. Match its specific
// diagnostic so timeouts and I/O failures never trigger another full read.
fn xing_without_lame(result: &Output) -> bool {
    const ERROR: &str =
        "error: bit reservoir failed - input files with Xing frame without LAME not yet supported";
    result.status.code() == Some(1)
        && String::from_utf8_lossy(&result.stderr)
            .lines()
            .any(|line| line.trim() == ERROR)
}

fn copy_without_xing(source: &Path, output: &Path) -> Result<()> {
    let result = command("ffmpeg", 120)
        .args(["-nostdin", "-v", "error", "-f", "mp3", "-i"])
        .arg(source)
        .args(["-map", "0:a:0", "-map_metadata", "-1"])
        .args(["-c:a", "copy", "-write_xing", "0"])
        .arg(output)
        .output()
        .map_err(|err| {
            Failure::new(StatusCode::INTERNAL_SERVER_ERROR, "remux_failed").detail(err)
        })?;
    if !result.status.success() {
        return Err(
            Failure::new(StatusCode::INTERNAL_SERVER_ERROR, "remux_failed")
                .detail(diagnostic(&result)),
        );
    }
    Ok(())
}

fn duration(file: &Path) -> Result<f64> {
    let probe = command("ffprobe", 15)
        .args(["-v", "error", "-f", "mp3"])
        .args(["-show_entries", "format=duration", "-of", "csv=p=0"])
        .arg(file)
        .output()
        .map_err(|err| {
            Failure::new(StatusCode::INTERNAL_SERVER_ERROR, "probe_failed").detail(err)
        })?;
    let seconds = String::from_utf8_lossy(&probe.stdout).trim().parse::<f64>();
    match seconds {
        Ok(n) if probe.status.success() && n.is_finite() && n > 0.0 => Ok(n),
        _ => Err(
            Failure::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_audio")
                .detail(diagnostic(&probe)),
        ),
    }
}
