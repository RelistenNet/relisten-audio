//! nginx owns streaming, HEAD and byte ranges. This service prepares a file
//! on the shared volume and returns an internal redirect when it is ready.
mod audio;
mod cache;
mod error;
mod request;

use axum::{Router, extract::State, http::Uri, response::IntoResponse, routing::get};
use cache::{FileJobs, FileStatus};
use error::Result;
use request::ClipRequest;
use std::sync::Arc;

const CACHE: &str = "/data/nginx/clips";

#[derive(Clone)]
struct Service {
    http: reqwest::Client,
    downloads: Arc<FileJobs>,
    renders: Arc<FileJobs>,
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let service = Service {
        http: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .map_err(std::io::Error::other)?,
        downloads: FileJobs::new("download"),
        renders: FileJobs::new("render"),
    };
    let app = Router::new().fallback(get(clip)).with_state(service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:8091").await?;
    axum::serve(listener, app).await
}

async fn clip(State(service): State<Service>, uri: Uri) -> Result<impl IntoResponse> {
    let status = service
        .prepare(&uri)
        .await
        .inspect_err(|error| error.log(&uri.to_string()))?;
    Ok([
        ("X-Accel-Redirect", "@serve_clip"),
        ("X-Clip-Cache", status),
    ])
}

impl Service {
    async fn prepare(&self, uri: &Uri) -> Result<&'static str> {
        let ClipRequest {
            source,
            clip,
            range,
            provider_uri,
        } = ClipRequest::from_uri(uri)?;
        if tokio::fs::try_exists(&clip).await? {
            return Ok("HIT");
        }

        let fetch = audio::fetch(self.http.clone(), provider_uri, source.clone());
        let download = self.downloads.ensure(&source, fetch).await?;
        let cut = audio::render(source, range, clip.clone());
        let render = self.renders.ensure(&clip, cut).await?;

        use FileStatus::{Created, Present};
        Ok(match (download, render) {
            (Created, _) => "MISS",
            (Present, Created) => "SOURCE",
            _ => "WAIT",
        })
    }
}
