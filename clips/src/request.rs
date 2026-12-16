//! A clip URL mirrors its file on disk. The last component is the cut,
//! and the path between /clips/v1/ and that filename is the recording.
use crate::error::{Failure, Result};
use axum::http::{StatusCode, Uri};
use percent_encoding::percent_decode_str;
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

pub struct ClipRequest {
    pub source: PathBuf,
    pub clip: PathBuf,
    pub range: ClipRange,
    /// Only remote recordings can be fetched on a miss. Keep the URL escaped.
    pub provider_uri: Option<String>,
}

impl ClipRequest {
    pub fn from_uri(uri: &Uri) -> Result<Self> {
        let (path, filename) = uri
            .path()
            .strip_prefix("/clips/v1/")
            .and_then(|path| path.rsplit_once('/'))
            .ok_or_else(|| Failure::new(StatusCode::BAD_REQUEST, "invalid_clip_path"))?;
        let filename = percent_decode_str(filename).decode_utf8_lossy();
        let range = ClipRange::from_filename(&filename).map_err(|reason| {
            Failure::new(StatusCode::BAD_REQUEST, "invalid_clip_range").detail(reason)
        })?;
        let provider_uri =
            if path.starts_with("archive.org/download/") || path.starts_with("phish.in/") {
                Some(path.to_owned())
            } else if path.starts_with("trey/") || path.starts_with("jgb/") {
                None
            } else {
                return Err(Failure::new(
                    StatusCode::BAD_REQUEST,
                    "unsupported_provider",
                ));
            };

        let relative = recording_path(path)?;
        let source = Path::new("/data/nginx").join(relative.as_ref());
        let clip = Path::new(crate::CACHE)
            .join("v1")
            .join(relative.as_ref())
            .join(filename.as_ref());
        Ok(Self {
            source,
            clip,
            range,
            provider_uri,
        })
    }
}

#[derive(Clone, Copy)]
pub struct ClipRange {
    pub start_ms: u32,
    pub end_ms: u32,
}

impl ClipRange {
    pub fn seconds(self) -> f64 {
        f64::from(self.end_ms - self.start_ms) / 1000.0
    }

    fn from_filename(filename: &str) -> std::result::Result<Self, &'static str> {
        let value = filename
            .strip_suffix(".mp3")
            .ok_or("expected an MP3 filename")?;
        let (start, end) = value.split_once('-').ok_or("expected start-end")?;
        let start_ms = milliseconds(start)?;
        let end_ms = milliseconds(end)?;
        if end_ms.saturating_sub(start_ms) < 5000 {
            return Err("a clip must be at least five seconds long");
        }
        Ok(Self { start_ms, end_ms })
    }
}

// Match Sonos IDs, which use unpadded, nonnegative Int32 values.
fn milliseconds(text: &str) -> std::result::Result<u32, &'static str> {
    let value = text.parse::<u32>().map_err(|_| "invalid milliseconds")?;
    if value > i32::MAX as u32 || value.to_string() != text {
        return Err("invalid milliseconds");
    }
    Ok(value)
}

fn recording_path(raw: &str) -> Result<Cow<'_, str>> {
    let lower = raw.to_ascii_lowercase();
    if !lower.ends_with(".mp3") {
        return Err(Failure::new(StatusCode::BAD_REQUEST, "not_mp3"));
    }

    // Reject paths that could resolve differently in nginx and on disk.
    if ["%2f", "%5c", "%2e"].iter().any(|s| lower.contains(s)) {
        return Err(Failure::new(StatusCode::BAD_REQUEST, "encoded_separator"));
    }
    let relative = percent_decode_str(raw)
        .decode_utf8()
        .map_err(|_| Failure::new(StatusCode::BAD_REQUEST, "invalid_path_encoding"))?;
    if relative.contains('\\')
        || relative.chars().any(char::is_control)
        || relative
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(Failure::new(StatusCode::BAD_REQUEST, "unsafe_path"));
    }
    Ok(relative)
}
