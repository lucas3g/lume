//! Download de arquivos pela internet (ex.: as imagens anexadas a uma task do Jira).

use crate::application::{ports::Downloader, AppError, AppResult};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);

pub struct HttpDownloader;

impl Downloader for HttpDownloader {
    fn download(&self, url: &str, max_bytes: usize) -> AppResult<Vec<u8>> {
        let mut response = ureq::get(url)
            .config()
            .timeout_global(Some(TIMEOUT))
            .build()
            .call()
            .map_err(|e| AppError(format!("Falha ao baixar o arquivo: {e}")))?;
        response
            .body_mut()
            .with_config()
            .limit(max_bytes as u64)
            .read_to_vec()
            .map_err(|e| AppError(format!("Falha ao baixar o arquivo: {e}")))
    }
}
