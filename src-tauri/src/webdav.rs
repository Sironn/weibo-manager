use crate::download_record::{export_records_json, merge_backup_json, ImportRecordsResult};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf, time::Duration};
use tauri::{AppHandle, Manager};
use url::Url;

const CONFIG_FILE_NAME: &str = "webdav.json";
const BACKUP_FILE_NAME: &str = "weibo-manager-download-records.json";
const PROPFIND_BODY: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?><propfind xmlns=\"DAV:\"><prop><displayname/></prop></propfind>";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebdavConfig {
    #[serde(default)] pub url: String,
    #[serde(default)] pub username: String,
    #[serde(default)] pub password: String,
    #[serde(default = "default_directory")] pub directory: String,
}
fn default_directory() -> String { "/weibo-manager".into() }
impl Default for WebdavConfig {
    fn default() -> Self {
        Self { url: String::new(), username: String::new(), password: String::new(), directory: default_directory() }
    }
}

fn config_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| format!("无法获取应用数据目录：{e}"))?.join("config");
    Ok(dir.join(CONFIG_FILE_NAME))
}

fn read_config(app: &AppHandle) -> Result<WebdavConfig, String> {
    let path = config_path(app)?;
    match fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|e| format!("读取 WebDAV 配置失败：{e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(WebdavConfig::default()),
        Err(e) => Err(format!("读取 WebDAV 配置失败：{e}")),
    }
}

#[tauri::command]
pub fn get_webdav_config(app: AppHandle) -> Result<WebdavConfig, String> {
    read_config(&app)
}

#[tauri::command]
pub fn save_webdav_config(app: AppHandle, config: WebdavConfig) -> Result<(), String> {
    let path = config_path(&app)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("无法创建配置目录：{e}"))?;
    }
    let json = serde_json::to_vec_pretty(&config).map_err(|e| format!("无法序列化 WebDAV 配置：{e}"))?;
    fs::write(&path, json).map_err(|e| format!("无法保存 WebDAV 配置：{e}"))
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("初始化 WebDAV 请求失败：{e}"))
}

fn with_auth(req: reqwest::RequestBuilder, config: &WebdavConfig) -> reqwest::RequestBuilder {
    if config.username.trim().is_empty() {
        req
    } else {
        req.basic_auth(config.username.trim(), Some(config.password.clone()))
    }
}

fn method(raw: &[u8]) -> reqwest::Method {
    reqwest::Method::from_bytes(raw).unwrap_or(reqwest::Method::GET)
}

/// 返回各级目录 URL（不含尾斜杠，供逐级 MKCOL）、目标目录 URL（带尾斜杠）、备份文件 URL。
fn webdav_urls(config: &WebdavConfig) -> Result<(Vec<Url>, Url, Url), String> {
    let raw = config.url.trim();
    if raw.is_empty() { return Err("请先填写 WebDAV 地址。".into()); }
    let mut current = Url::parse(raw).map_err(|e| format!("WebDAV 地址格式不正确：{e}"))?;
    if current.scheme() != "http" && current.scheme() != "https" {
        return Err("WebDAV 地址只支持 http 或 https。".into());
    }
    current.path_segments_mut().map_err(|_| "WebDAV 地址格式不正确。".to_string())?.pop_if_empty();
    let segments: Vec<&str> = config.directory.split('/').map(str::trim).filter(|s| !s.is_empty()).collect();
    let mut levels = Vec::new();
    for seg in segments {
        current.path_segments_mut().map_err(|_| "WebDAV 地址格式不正确。".to_string())?.push(seg);
        levels.push(current.clone());
    }
    let mut collection = current.clone();
    collection.path_segments_mut().map_err(|_| "WebDAV 地址格式不正确。".to_string())?.push("");
    let mut file = current;
    file.path_segments_mut().map_err(|_| "WebDAV 地址格式不正确。".to_string())?.push(BACKUP_FILE_NAME);
    Ok((levels, collection, file))
}

async fn ensure_directories(client: &reqwest::Client, config: &WebdavConfig, levels: &[Url]) -> Result<(), String> {
    for level in levels {
        let mut target = level.clone();
        target.path_segments_mut().map_err(|_| "WebDAV 地址格式不正确。".to_string())?.push("");
        let resp = with_auth(client.request(method(b"MKCOL"), target), config)
            .send().await.map_err(|e| format!("创建远端目录请求失败：{e}"))?;
        let status = resp.status();
        // 200-299 创建成功，405 表示目录已存在，均视为可用。
        if status.is_success() || status.as_u16() == 405 { continue; }
        return Err(format!("创建远端目录失败：{level}（HTTP {status}）"));
    }
    Ok(())
}

#[tauri::command]
pub async fn check_webdav_connection(app: AppHandle) -> Result<String, String> {
    let config = read_config(&app)?;
    let (levels, collection, _) = webdav_urls(&config)?;
    let client = http_client()?;
    let resp = with_auth(client.request(method(b"PROPFIND"), collection), &config)
        .header("Depth", "0")
        .header(reqwest::header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(PROPFIND_BODY)
        .send().await.map_err(|e| format!("连接失败：{e}"))?;
    let status = resp.status();
    if status.is_success() {
        return Ok("连接成功，远端目录可正常访问。".into());
    }
    if status.as_u16() == 404 {
        ensure_directories(&client, &config, &levels).await?;
        return Ok("连接成功，远端目录不存在时已自动创建。".into());
    }
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(format!("连接失败：用户名或密码不正确，或没有访问权限（HTTP {status}）。"));
    }
    Err(format!("连接失败：服务器返回 HTTP {status}。"))
}

#[tauri::command]
pub async fn upload_download_records_webdav(app: AppHandle) -> Result<usize, String> {
    let config = read_config(&app)?;
    let (levels, _, file_url) = webdav_urls(&config)?;
    let (json, count) = export_records_json(&app)?;
    let client = http_client()?;
    ensure_directories(&client, &config, &levels).await?;
    let resp = with_auth(client.put(file_url), &config)
        .header(reqwest::header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(json)
        .send().await.map_err(|e| format!("上传下载记录失败：{e}"))?;
    let status = resp.status();
    if status.is_success() { return Ok(count); }
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(format!("上传下载记录失败：认证未通过或无写入权限（HTTP {status}）。"));
    }
    Err(format!("上传下载记录失败：服务器返回 HTTP {status}。"))
}

#[tauri::command]
pub async fn restore_download_records_webdav(app: AppHandle) -> Result<ImportRecordsResult, String> {
    let config = read_config(&app)?;
    let (_, _, file_url) = webdav_urls(&config)?;
    let client = http_client()?;
    let resp = with_auth(client.get(file_url), &config)
        .send().await.map_err(|e| format!("从云端恢复失败：{e}"))?;
    let status = resp.status();
    if status.as_u16() == 404 {
        return Err("云端还没有下载记录备份，请先执行「上传到云端」。".into());
    }
    if !status.is_success() {
        return Err(format!("从云端恢复失败：服务器返回 HTTP {status}。"));
    }
    let raw = resp.text().await.map_err(|e| format!("读取云端备份失败：{e}"))?;
    merge_backup_json(&app, &raw)
}
