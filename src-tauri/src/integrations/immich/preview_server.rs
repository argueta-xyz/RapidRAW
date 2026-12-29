use std::collections::HashMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{ACCEPT_RANGES, CONTENT_RANGE, RANGE};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore};

use super::client::{Asset, ImmichClient, is_asset_id};
use crate::app::settings::AppSettings;
use crate::decode::formats::is_raw_file;
use crate::decode::photo_proxy;

pub const STATUS: &str = "status";
const DEFAULT_PORT: u16 = 2284;
const PARALLEL_PROXIES: usize = 2;
const PREPARE_INTERVAL: Duration = Duration::from_secs(300);

struct PreviewServer {
    immich_url: String,
    cache_dir: PathBuf,
    slots: Semaphore,
    making: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
}

type Reply = Response<Full<Bytes>>;

impl PreviewServer {
    fn proxy_path(&self, asset: &Asset) -> PathBuf {
        let mut hasher = blake3::Hasher::new();
        for part in [&asset.checksum, &asset.file_modified_at] {
            hasher.update(part.as_deref().unwrap_or_default().as_bytes());
        }
        let version = &hasher.finalize().to_hex()[..16];
        self.cache_dir
            .join(format!("{}-{version}.{}", asset.id, photo_proxy::VERSION))
    }

    async fn proxy(&self, client: &ImmichClient, asset: &Asset) -> Result<PathBuf, String> {
        let target = self.proxy_path(asset);
        if target.exists() {
            return Ok(target);
        }
        let turn = self
            .making
            .lock()
            .await
            .entry(target.clone())
            .or_default()
            .clone();
        let result = {
            let _turn = turn.lock().await;
            match target.exists() {
                true => Ok(()),
                false => self.make(client, asset, &target).await,
            }
        };
        self.making.lock().await.remove(&target);
        result.map(|()| target)
    }

    async fn make(
        &self,
        client: &ImmichClient,
        asset: &Asset,
        target: &Path,
    ) -> Result<(), String> {
        let _slot = self.slots.acquire().await.map_err(|e| e.to_string())?;
        let folder = tempfile::tempdir().map_err(|e| e.to_string())?;
        let name = Path::new(&asset.original_file_name)
            .file_name()
            .ok_or("The original has no file name")?;
        let original = folder.path().join(name);
        client
            .download_original(&asset.id, &original, |_, _| {})
            .await?;
        let target = target.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let bytes = std::fs::read(&original).map_err(|e| e.to_string())?;
            let proxy =
                photo_proxy::create(&bytes, &original.to_string_lossy(), &AppSettings::default())
                    .map_err(|e| e.to_string())?;
            crate::library::file_ops::write_file_atomic(&target, &proxy).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn answer(&self, request: &Request<Incoming>) -> Result<Reply, (StatusCode, String)> {
        let header = |name: &str| request.headers().get(name).and_then(|v| v.to_str().ok());
        let name = request
            .uri()
            .path()
            .strip_prefix("/previews/")
            .filter(|name| *name == STATUS || is_asset_id(name))
            .ok_or((StatusCode::NOT_FOUND, "Not found".to_string()))?;
        let api_key = header("x-api-key")
            .ok_or((StatusCode::UNAUTHORIZED, "An API key is needed".to_string()))?;
        let failed = |e: String| (StatusCode::BAD_GATEWAY, e);
        let client = ImmichClient::new(&self.immich_url, api_key).map_err(failed)?;
        if name == STATUS {
            client.me().await.map_err(failed)?;
            return Ok(Response::new(Full::new(Bytes::from(photo_proxy::VERSION))));
        }
        let asset = client.asset(name).await.map_err(failed)?;
        let path = self.proxy(&client, &asset).await.map_err(failed)?;
        let bytes = Bytes::from(
            tokio::fs::read(&path)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
        );
        let total = bytes.len();
        let from = header(RANGE.as_str())
            .and_then(|range| {
                range
                    .strip_prefix("bytes=")?
                    .strip_suffix('-')?
                    .parse()
                    .ok()
            })
            .filter(|from| (1..total).contains(from));
        let response = Response::builder().header(ACCEPT_RANGES, "bytes");
        match from {
            Some(from) => response
                .status(StatusCode::PARTIAL_CONTENT)
                .header(CONTENT_RANGE, format!("bytes {from}-{}/{total}", total - 1))
                .body(Full::new(bytes.slice(from..))),
            None => response.body(Full::new(bytes)),
        }
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    }

    async fn prepare(&self, client: &ImmichClient) -> Result<(), String> {
        let assets = client.search(json!({ "type": "IMAGE" })).await?;
        for asset in assets
            .iter()
            .filter(|asset| !asset.is_trashed && is_raw_file(&asset.original_file_name))
            .filter(|asset| !self.proxy_path(asset).exists())
        {
            match self.proxy(client, asset).await {
                Ok(_) => log::info!("Prepared {}", asset.original_file_name),
                Err(e) => log::warn!("Could not prepare {}: {e}", asset.original_file_name),
            }
        }
        Ok(())
    }
}

async fn serve() -> Result<(), String> {
    let setting = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let immich_url = setting("IMMICH_URL").ok_or("Set IMMICH_URL to the address of Immich")?;
    let cache_dir = PathBuf::from(setting("PREVIEW_DIR").ok_or("Set PREVIEW_DIR to a folder")?);
    std::fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;
    let port = setting("PORT")
        .and_then(|port| port.parse().ok())
        .unwrap_or(DEFAULT_PORT);
    let host = setting("HOST").unwrap_or_else(|| "0.0.0.0".to_string());
    let listener = TcpListener::bind((host.as_str(), port))
        .await
        .map_err(|e| e.to_string())?;
    let server = Arc::new(PreviewServer {
        immich_url,
        cache_dir,
        slots: Semaphore::new(PARALLEL_PROXIES),
        making: Mutex::default(),
    });
    log::info!("Serving photo proxies on {host}:{port}");
    if let Some(api_key) = setting("IMMICH_API_KEY") {
        let client = ImmichClient::new(&server.immich_url, &api_key)?;
        let server = server.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = server.prepare(&client).await {
                    log::warn!("Could not prepare proxies: {e}");
                }
                tokio::time::sleep(PREPARE_INTERVAL).await;
            }
        });
    }
    loop {
        let (stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let server = server.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let server = server.clone();
                async move {
                    let reply = server.answer(&request).await;
                    Ok::<_, Infallible>(reply.unwrap_or_else(|(status, message)| {
                        log::warn!("{}: {message}", request.uri().path());
                        let mut reply = Response::new(Full::new(Bytes::from(message)));
                        *reply.status_mut() = status;
                        reply
                    }))
                }
            });
            if let Err(e) = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
            {
                log::debug!("Connection ended: {e}");
            }
        });
    }
}

pub fn run() -> Result<(), String> {
    fern::Dispatch::new()
        .level(log::LevelFilter::Warn)
        .level_for(module_path!(), log::LevelFilter::Info)
        .chain(std::io::stderr())
        .apply()
        .map_err(|e| e.to_string())?;
    tokio::runtime::Runtime::new()
        .map_err(|e| e.to_string())?
        .block_on(serve())
}
