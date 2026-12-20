use crate::{auth::SessionStore, download_record, logger::write_log, settings};
use chrono::DateTime;
use futures_util::StreamExt;
use reqwest::header::{ACCEPT, COOKIE, REFERER, USER_AGENT};
use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, fs, io::Write, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
#[cfg(target_os = "windows")]
use std::os::windows::fs::FileTimesExt;

#[derive(Default)]
pub struct DownloadControl {
    tasks: Mutex<HashMap<u64, Arc<DownloadTaskControl>>>,
}
struct DownloadTaskControl {
    paused: std::sync::atomic::AtomicBool,
    cancelled: std::sync::atomic::AtomicBool,
    running: std::sync::atomic::AtomicBool,
    paused_ack: std::sync::atomic::AtomicBool,
    resume_notify: tokio::sync::Notify,
    pause_ack_notify: tokio::sync::Notify,
}
impl Default for DownloadTaskControl {
    fn default() -> Self { Self {
        paused: std::sync::atomic::AtomicBool::new(false),
        cancelled: std::sync::atomic::AtomicBool::new(false),
        running: std::sync::atomic::AtomicBool::new(false),
        paused_ack: std::sync::atomic::AtomicBool::new(false),
        resume_notify: tokio::sync::Notify::new(),
        pause_ack_notify: tokio::sync::Notify::new(),
    } }
}
/// Cookie 被删除或替换时，取消所有下载任务并解除暂停，避免任务一直卡住。
pub fn cancel_all_downloads(control: &DownloadControl) {
    let tasks = control.tasks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for task in tasks.values() {
        task.cancelled.store(true, std::sync::atomic::Ordering::Release);
        task.paused.store(false, std::sync::atomic::Ordering::Release);
        task.resume_notify.notify_one();
        task.pause_ack_notify.notify_one();
    }
}
fn task_control(control: &DownloadControl, task_id: u64) -> Arc<DownloadTaskControl> {
    let mut tasks = control.tasks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    tasks.entry(task_id).or_insert_with(|| Arc::new(DownloadTaskControl::default())).clone()
}
struct DownloadExecutionGuard {
    task: Arc<DownloadTaskControl>,
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
}
impl Drop for DownloadExecutionGuard {
    fn drop(&mut self) {
        self.task.running.store(false, std::sync::atomic::Ordering::Release);
        self.task.paused_ack.store(false, std::sync::atomic::Ordering::Release);
        self.task.pause_ack_notify.notify_one();
    }
}
#[tauri::command]
pub fn prepare_download_task(task_id: u64, control: State<'_, DownloadControl>) -> Result<(), String> {
    let task = task_control(&control, task_id);
    if task.running.load(std::sync::atomic::Ordering::Acquire) {
        return Err("任务正在执行，不能重置控制状态。".into());
    }
    task.cancelled.store(false, std::sync::atomic::Ordering::Release);
    task.paused.store(false, std::sync::atomic::Ordering::Release);
    task.paused_ack.store(false, std::sync::atomic::Ordering::Release);
    Ok(())
}
async fn wait_download_resume(control: &DownloadTaskControl, guard: &mut DownloadExecutionGuard, gate: &crate::task_execution::TaskExecutionGate) -> Result<(), String> {
    while control.paused.load(std::sync::atomic::Ordering::Acquire) {
        if control.cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("下载任务已取消。".into()); }
        guard._permit.take();
        control.paused_ack.store(true, std::sync::atomic::Ordering::Release);
        control.pause_ack_notify.notify_one();
        let notified = control.resume_notify.notified();
        if control.cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("下载任务已取消。".into()); }
        if control.paused.load(std::sync::atomic::Ordering::Acquire) { notified.await; }
        if control.cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("下载任务已取消。".into()); }
        control.paused_ack.store(false, std::sync::atomic::Ordering::Release);
        let permit = gate.acquire().await?;
        guard._permit = Some(permit);
        if control.cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("下载任务已取消。".into()); }
    }
    if control.cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("下载任务已取消。".into()); }
    Ok(())
}
/// 重试等待：分片休眠，能及时响应暂停（挂起并等待恢复）和取消。
async fn wait_download_retry(control: &DownloadTaskControl, guard: &mut DownloadExecutionGuard, gate: &crate::task_execution::TaskExecutionGate, delay_ms: u64) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_millis(delay_ms);
    loop {
        if control.cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("下载任务已取消。".into()); }
        if control.paused.load(std::sync::atomic::Ordering::Acquire) {
            wait_download_resume(control, guard, gate).await?;
            continue;
        }
        let now = Instant::now();
        if now >= deadline { return Ok(()); }
        let slice = deadline.saturating_duration_since(now).min(Duration::from_millis(50));
        tokio::time::sleep(slice).await;
    }
}

#[tauri::command]
pub async fn set_download_paused(task_id: u64, paused: bool, control: State<'_, DownloadControl>) -> Result<bool, String> {
    let task = task_control(&control, task_id);
    task.paused.store(paused, std::sync::atomic::Ordering::Release);
    if !paused {
        task.resume_notify.notify_one();
        return Ok(task.running.load(std::sync::atomic::Ordering::Acquire));
    }
    loop {
        if task.paused_ack.load(std::sync::atomic::Ordering::Acquire) { return Ok(true); }
        if !task.running.load(std::sync::atomic::Ordering::Acquire) { return Ok(false); }
        let notified = task.pause_ack_notify.notified();
        if task.paused_ack.load(std::sync::atomic::Ordering::Acquire) { return Ok(true); }
        if !task.running.load(std::sync::atomic::Ordering::Acquire) { return Ok(false); }
        notified.await;
    }
}
#[tauri::command]
pub fn cancel_download(task_id: u64, control: State<'_, DownloadControl>) {
    let task = task_control(&control, task_id);
    task.cancelled.store(true, std::sync::atomic::Ordering::Release);
    task.paused.store(false, std::sync::atomic::Ordering::Release);
    task.resume_notify.notify_one();
    task.pause_ack_notify.notify_one();
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadUserDetail {
    pub input: String,
    pub uid: String,
    pub screen_name: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadTaskConfig {
    pub users: Vec<String>,
    #[serde(default)]
    pub user_details: Vec<DownloadUserDetail>,
    pub download_dir: String,
    pub date_from: String,
    pub date_to: String,
    pub media_type: String,
    pub file_template: String,
    pub folder_template: String,
    #[serde(default)]
    pub modify_file_time: bool,
    #[serde(default = "default_live_photo_mode")]
    pub live_photo_mode: String,
    #[serde(default)]
    pub download_video_cover: bool,
    #[serde(default = "default_download_record_enabled")]
    pub download_record_enabled: bool,
    #[serde(default = "default_download_record_mode")]
    pub download_record_mode: String,
}
fn default_live_photo_mode() -> String { "both".into() }
fn default_download_record_enabled() -> bool { true }
fn default_download_record_mode() -> String { "database".into() }
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadTaskRecord {
    pub id: u64,
    pub title: String,
    pub state: String,
    pub progress: u8,
    pub detail: String,
    pub created_at: String,
    pub download_config: DownloadTaskConfig,
    #[serde(default)]
    pub download_results: Vec<DownloadSummary>,
}
fn task_db(app: &AppHandle) -> Result<Connection, String> {
    let dir = app.path().app_data_dir().map_err(|e| format!("无法定位应用数据目录：{e}"))?;
    fs::create_dir_all(&dir).map_err(|e| format!("无法创建应用数据目录：{e}"))?;
    let db = Connection::open(dir.join("weibo-manager.sqlite3")).map_err(|e| format!("无法打开任务数据库：{e}"))?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS tasks (id TEXT PRIMARY KEY, kind TEXT NOT NULL, state TEXT NOT NULL, created_at TEXT NOT NULL, detail TEXT NOT NULL);")
        .map_err(|e| format!("初始化任务表失败：{e}"))?;
    Ok(db)
}

#[tauri::command]
pub fn open_download_directory(
    app: AppHandle,
    download_dir: String,
    target_folder: Option<String>,
) -> Result<(), String> {
    let root = resolve_download_root(&app, &download_dir)?;
    if !root.is_dir() { return Err(format!("下载根目录不存在或不可访问：{}", root.display())); }
    // 仅在目标用户文件夹已存在时选中它；多用户或无法确定目标时直接打开下载根目录。
    let target = target_folder
        .filter(|name| !name.trim().is_empty())
        .map(|name| root.join(name))
        .filter(|path| path.is_dir());

    #[cfg(target_os = "windows")]
    {
        if let Some(path) = target.as_ref() {
            let path_str = path.canonicalize().unwrap_or_else(|_| path.clone())
                .to_string_lossy().trim_start_matches(r"\\?\").to_string();
            std::process::Command::new("explorer.exe")
                .arg(format!("/select,{path_str}"))
                .spawn()
                .map_err(|e| format!("无法在资源管理器中选中用户目录 {}：{e}", path.display()))?;
        } else {
            std::process::Command::new("explorer.exe").arg(&root).spawn()
                .map_err(|e| format!("无法打开下载目录 {}：{e}", root.display()))?;
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(path) = target.as_ref() {
            std::process::Command::new("open").arg("-R").arg(path).spawn()
                .map_err(|e| format!("无法在 Finder 中定位用户目录 {}：{e}", path.display()))?;
        } else {
            std::process::Command::new("open").arg(&root).spawn()
                .map_err(|e| format!("无法打开下载目录 {}：{e}", root.display()))?;
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    std::process::Command::new("xdg-open").arg(target.as_ref().unwrap_or(&root)).spawn()
        .map_err(|e| format!("无法打开下载目录 {}：{e}", target.as_ref().unwrap_or(&root).display()))?;
    Ok(())
}

#[tauri::command]
pub async fn select_download_directory(app: AppHandle, initial_dir: String) -> Result<Option<String>, String> {
    let mut initial_path = resolve_download_root(&app, &initial_dir)?;
    while !initial_path.is_dir() {
        if !initial_path.pop() { break; }
    }
    let dialog = app.dialog().file();
    let selected = if initial_path.is_dir() {
        dialog.set_directory(initial_path).blocking_pick_folder()
    } else {
        dialog.blocking_pick_folder()
    };
    let Some(selected) = selected else {
        return Ok(None);
    };
    let path = selected.into_path()
        .map_err(|e| format!("无法读取所选目录：{e}"))?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

#[tauri::command]
pub fn create_download_task(app: AppHandle, users: Vec<String>, title: String, download_dir: String, date_from: String, date_to: String, media_type: String, modify_file_time: bool, live_photo_mode: String, download_video_cover: bool, download_record_enabled: bool, download_record_mode: String, file_template: String, folder_template: String, user_details: Vec<DownloadUserDetail>) -> Result<DownloadTaskRecord, String> {
    if users.is_empty() { return Err("请先添加至少一个目标用户。".into()); }
    let config = DownloadTaskConfig { users: users.clone(), user_details, download_dir, date_from, date_to, media_type, modify_file_time, live_photo_mode, download_video_cover, download_record_enabled, download_record_mode, file_template, folder_template };
    let mut db = task_db(&app)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("无法锁定下载任务记录：{e}"))?;
    let task = DownloadTaskRecord {
        id: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64 + 1_000_000_000_000,
        title: title.trim().to_string(), state: "未开始".into(), progress: 0,
        detail: "待启动".into(), created_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(), download_config: config, download_results: Vec::new(),
    };
    let json = serde_json::to_string(&task).map_err(|e| format!("序列化下载任务失败：{e}"))?;
    tx.execute("INSERT INTO tasks (id, kind, state, created_at, detail) VALUES (?1, '下载', ?2, ?3, ?4)",
        params![task.id.to_string(), task.state, task.created_at, json])
        .map_err(|e| format!("保存下载任务失败：{e}"))?;
    tx.commit().map_err(|e| format!("提交下载任务事务失败：{e}"))?;
    Ok(task)
}
#[tauri::command]
pub fn get_download_tasks(app: AppHandle) -> Result<Vec<DownloadTaskRecord>, String> {
    let db = task_db(&app)?;
    let mut statement = db.prepare("SELECT detail FROM tasks WHERE kind='下载' ORDER BY created_at DESC")
        .map_err(|e| format!("读取下载任务失败：{e}"))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0)).map_err(|e| format!("读取下载任务失败：{e}"))?;
    let mut tasks = Vec::new();
    for row in rows {
        let raw = row.map_err(|e| format!("读取下载任务失败：{e}"))?;
        if let Ok(task) = serde_json::from_str::<DownloadTaskRecord>(&raw) { tasks.push(task); }
    }
    Ok(tasks)
}
#[tauri::command]
pub fn save_download_task(app: AppHandle, task: DownloadTaskRecord) -> Result<(), String> {
    let json = serde_json::to_string(&task).map_err(|e| format!("序列化下载任务失败：{e}"))?;
    let db = task_db(&app)?;
    db.execute("UPDATE tasks SET state=?2, detail=?3 WHERE id=?1 AND kind='下载'",
        params![task.id.to_string(), task.state, json])
        .map_err(|e| format!("更新下载任务失败：{e}"))?;
    Ok(())
}
/// 启动时把上次遗留的所有未完成任务（执行中、暂停中、排队中）统一改为「已暂停」，不自动继续执行。
#[tauri::command]
pub fn normalize_unfinished_tasks(app: AppHandle) -> Result<(), String> {
    let mut db = task_db(&app)?;
    let rows: Vec<(String, String, String)> = {
        let mut statement = db.prepare("SELECT id, kind, detail FROM tasks WHERE state IN ('执行中','暂停中','排队中')")
            .map_err(|e| format!("读取未完成任务失败：{e}"))?;
        let mapped = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(|e| format!("读取未完成任务失败：{e}"))?;
        let mut out = Vec::new();
        for row in mapped { out.push(row.map_err(|e| format!("读取未完成任务失败：{e}"))?); }
        out
    };
    if rows.is_empty() { return Ok(()); }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("无法开始任务状态纠正事务：{e}"))?;
    for (id, kind, raw) in rows {
        let detail = if kind == "下载" { "已暂停，点击开始后继续下载" } else { "已暂停，点击继续后开始执行" };
        let json = match serde_json::from_str::<Value>(&raw) {
            Ok(mut value) => {
                if let Some(object) = value.as_object_mut() {
                    object.insert("state".into(), Value::String("已暂停".into()));
                    object.insert("detail".into(), Value::String(detail.into()));
                }
                serde_json::to_string(&value).unwrap_or(raw)
            }
            Err(_) => raw,
        };
        tx.execute("UPDATE tasks SET state='已暂停', detail=?2 WHERE id=?1", params![id, json])
            .map_err(|e| format!("保存任务暂停状态失败：{e}"))?;
    }
    tx.commit().map_err(|e| format!("提交任务状态纠正失败：{e}"))?;
    Ok(())
}

#[tauri::command]
pub fn remove_download_tasks(app: AppHandle, task_ids: Vec<u64>, control: State<'_, DownloadControl>) -> Result<Vec<u64>, String> {
    let active_controls = task_ids.iter().map(|id| (*id, task_control(&control, *id))).collect::<Vec<_>>();
    for (_, task) in &active_controls {
        task.cancelled.store(true, std::sync::atomic::Ordering::Release);
        task.paused.store(false, std::sync::atomic::Ordering::Release);
        task.resume_notify.notify_one();
        task.pause_ack_notify.notify_one();
    }
    for (_, task) in &active_controls {
        while task.running.load(std::sync::atomic::Ordering::Acquire) { std::thread::sleep(Duration::from_millis(50)); }
    }
    let mut db = task_db(&app)?;
    let tx = db.transaction().map_err(|e| format!("开始删除下载任务事务失败：{e}"))?;
    let mut removed = Vec::new();
    for id in task_ids {
        if tx.execute("DELETE FROM tasks WHERE id=?1 AND kind='下载'", params![id.to_string()])
            .map_err(|e| format!("删除下载任务失败：{e}"))? > 0 { removed.push(id); }
    }
    tx.commit().map_err(|e| format!("提交下载任务删除失败：{e}"))?;
    let mut controls = control.tasks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for id in &removed { controls.remove(id); }
    Ok(removed)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedDownloadUser {
    pub uid: String,
    pub screen_name: Option<String>,
}
#[tauri::command]
pub async fn resolve_download_user(store: State<'_, SessionStore>, user_input: String) -> Result<ResolvedDownloadUser, String> {
    let uid = user_id_from_input(&user_input)?;
    let cookie = store.cookie()?;
    if crate::auth::check_cookie_availability(&cookie).await? != "valid" {
        return Err("Cookie 已失效，请重新登录微博后再识别用户昵称。".into());
    }
    let client = reqwest::Client::builder().timeout(Duration::from_secs(15)).build()
        .map_err(|e| format!("创建用户识别请求失败：{e}"))?;
    let endpoint = format!("https://m.weibo.cn/api/container/getIndex?type=uid&value={uid}&containerid=100505{uid}");
    let response = client.get(endpoint).header(COOKIE, &cookie)
        .header(REFERER, "https://m.weibo.cn/")
        .header(ACCEPT, "application/json, text/plain, */*")
        .header(USER_AGENT, "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 Version/17.0 Mobile/15E148 Safari/604.1")
        .send().await.map_err(|e| format!("识别微博用户失败：{e}"))?;
    if !response.status().is_success() { return Err(format!("识别微博用户失败，HTTP {}", response.status().as_u16())); }
    let body: Value = response.json().await.map_err(|e| format!("解析用户资料失败：{e}"))?;
    let screen_name = body.pointer("/data/userInfo/screen_name").and_then(Value::as_str)
        .or_else(|| body.pointer("/data/cards/0/user/screen_name").and_then(Value::as_str))
        .map(str::trim).filter(|name| !name.is_empty()).map(str::to_string);
    Ok(ResolvedDownloadUser { uid, screen_name })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadSummary {
    pub user: String,
    pub downloaded: usize,
    pub skipped: usize,
    pub failed: usize,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadProgress {
    task_id: u64,
    user: String,
    completed: usize,
    total: usize,
    media_id: String,
    phase: String,
    percent: u8,
    detail: String,
}

fn safe_name(value: &str) -> String {
    let name: String = value.chars().map(|c| {
        if c.is_control() || ['<', '>', '"', '/', '\\', '|', '?', '*'].contains(&c) { '-' } else if c == ':' { 'ː' } else { c }
    }).collect();
    let name = name.trim().trim_matches('.').trim();
    if name.is_empty() { "weibo".into() } else { name.chars().take(100).collect() }
}

fn resolve_download_root(app: &AppHandle, requested: &str) -> Result<PathBuf, String> {
    let value = requested.trim();
    if value.is_empty() || value == "~" || value.starts_with("~/") || value.starts_with("~\\") {
        let home = app.path().home_dir().map_err(|e| format!("无法获取用户目录：{e}"))?;
        let rest = value.strip_prefix("~/").or_else(|| value.strip_prefix("~\\")).unwrap_or("");
        let base = if rest.is_empty() { home } else { home.join(rest) };
        return Ok(base);
    }
    let path = PathBuf::from(value);
    if path.is_absolute() { Ok(path) } else {
        let home = app.path().home_dir().map_err(|e| format!("无法获取用户目录：{e}"))?;
        Ok(home.join(path))
    }
}

fn user_id_from_input(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() { return Err("目标用户不能为空。".into()); }
    if trimmed.chars().all(|c| c.is_ascii_digit()) { return Ok(trimmed.to_string()); }
    let url = url::Url::parse(trimmed).map_err(|_| "请输入微博 UID 或包含 UID 的微博主页链接；暂不支持仅凭昵称查找用户。".to_string())?;
    if !matches!(url.host_str(), Some("m.weibo.cn" | "weibo.cn" | "www.weibo.cn" | "weibo.com")) {
        return Err("目前只支持微博主页链接或 UID。".into());
    }
    let id = url.path_segments().and_then(|segments| segments.filter(|s| !s.is_empty()).find(|s| s.chars().all(|c| c.is_ascii_digit())))
        .ok_or_else(|| "微博主页链接中未找到数字 UID；请直接输入 UID。".to_string())?;
    Ok(id.to_string())
}

fn parse_post_time(raw: &str) -> Option<String> {
    DateTime::parse_from_str(raw, "%a %b %d %H:%M:%S %z %Y").ok()
        .map(|value| value.format("%Y-%m-%d %H:%M:%S").to_string())
        .or_else(|| {
            let s = raw.trim();
            if s.len() >= 10 && s.as_bytes().get(4) == Some(&b'-') && s.as_bytes().get(7) == Some(&b'-') {
                Some(s[..10].to_string())
            } else { None }
        })
}

fn ext_from_url(raw: &str, fallback: &str) -> String {
    let path = url::Url::parse(raw).ok().map(|u| u.path().to_string()).unwrap_or_else(|| raw.to_string());
    let ext = Path::new(&path).extension().and_then(|v| v.to_str()).unwrap_or(fallback).to_ascii_lowercase();
    if ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric()) { ext } else { fallback.into() }
}

struct NamingContext<'a> {
    user: &'a str,
    user_id: &'a str,
    post_datetime: &'a str,
    post_date: &'a str,
    post_id: &'a str,
    post_bid: &'a str,
    media_index: usize,
    media_id: &'a str,
}

// 已知占位符替换完后，剩余的大写 %TOKEN% 一律当作未知变量移除，和前端预览保持一致。
fn strip_unknown_placeholders(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('%') {
        result.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let token = &after[..end];
            if !token.is_empty() && token.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
                rest = &after[end + 1..];
                continue;
            }
        }
        result.push('%');
        rest = after;
    }
    result.push_str(rest);
    result
}

// 模板只负责拼基础名，扩展名由下载逻辑按真实媒体类型统一追加。
fn render_template(template: &str, ctx: &NamingContext) -> String {
    let rendered = template
        .replace("%USER_SCREEN_NAME%", ctx.user)
        .replace("%USER_ID%", ctx.user_id)
        .replace("%POST_DATETIME%", ctx.post_datetime)
        .replace("%POST_DATE%", ctx.post_date)
        .replace("%POST_BID%", ctx.post_bid)
        .replace("%POST_ID%", ctx.post_id)
        .replace("%MEDIA_INDEX%", &ctx.media_index.to_string())
        .replace("%MEDIA_ID%", ctx.media_id);
    strip_unknown_placeholders(&rendered)
}

fn folder_name(template: &str, ctx: &NamingContext) -> String {
    safe_name(&render_template(template, ctx))
}

fn media_filename(template: &str, ctx: &NamingContext, ext: &str) -> String {
    let base = safe_name(&render_template(template, ctx));
    let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if ext.is_empty() { return base; }
    let base: String = base.chars().take(100usize.saturating_sub(ext.len() + 1)).collect();
    let base = base.trim_end_matches(['.', ' ']);
    format!("{base}.{ext}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind { Image, Video, LivePhoto }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileRole { Main, Cover, LiveStill, LiveMotion }

impl FileRole {
    fn as_str(self) -> &'static str {
        match self {
            FileRole::Main => "main",
            FileRole::Cover => "cover",
            FileRole::LiveStill => "live_still",
            FileRole::LiveMotion => "live_motion",
        }
    }
}

#[derive(Debug, Clone)]
struct MediaFile { url: String, ext: String, role: FileRole }

#[derive(Debug, Clone)]
struct MediaUnit { id: String, kind: MediaKind, files: Vec<MediaFile> }

fn first_http(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).filter(|v| v.starts_with("http")).map(str::to_string)
}

fn pic_url(pic: &Value) -> Option<String> {
    first_http(pic.pointer("/large/url")).or_else(|| first_http(pic.get("url")))
}

fn media_id_from_url(raw: &str) -> String {
    url::Url::parse(raw).ok()
        .and_then(|parsed| parsed.path_segments().and_then(|segments| segments.filter(|part| !part.is_empty()).last().map(|part| part.split('.').next().unwrap_or(part).to_string())))
        .unwrap_or_default()
}

fn strip_object_prefix(value: &str) -> String {
    value.split_once(':').map(|(_, rest)| rest).unwrap_or(value).to_string()
}

// 一条微博的媒体按「单元」建模：普通图片、普通视频、实况照片各算一个单元。
// 视频封面跟随视频，实况静态图和实况视频跟随实况单元，它们不单独占编号。
fn extract_media_units(post: &Value) -> Vec<MediaUnit> {
    let mblog = post.get("mblog").unwrap_or(post);
    let mut units: Vec<MediaUnit> = Vec::new();
    let mut unit_by_pid: HashMap<String, usize> = HashMap::new();
    let mut video_cover: Option<String> = None;
    let live_fallback: Vec<String> = mblog.get("live_photo").and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).filter(|v| v.starts_with("http")).map(str::to_string).collect())
        .unwrap_or_default();
    let mut live_cursor = 0usize;

    if let Some(pics) = mblog.get("pics").and_then(Value::as_array) {
        for pic in pics {
            let pic_type = pic.get("type").and_then(Value::as_str).unwrap_or("");
            if pic_type == "video" {
                // pics 里的 video 是视频封面，不单独成为图片单元。
                if video_cover.is_none() { video_cover = pic_url(pic); }
                continue;
            }
            let Some(url) = pic_url(pic) else { continue };
            let pid = pic.get("pid").and_then(Value::as_str).unwrap_or("").to_string();
            let id = if pid.is_empty() { media_id_from_url(&url) } else { pid.clone() };
            let ext = ext_from_url(&url, "jpg");
            if pic_type == "livephoto" {
                let mut files = vec![MediaFile { url, ext, role: FileRole::LiveStill }];
                let motion = pic.get("videoSrc").and_then(Value::as_str).filter(|v| v.starts_with("http")).map(str::to_string)
                    .or_else(|| live_fallback.get(live_cursor).cloned());
                live_cursor += 1;
                if let Some(motion) = motion {
                    let motion_ext = ext_from_url(&motion, "mov");
                    files.push(MediaFile { url: motion, ext: motion_ext, role: FileRole::LiveMotion });
                }
                if !pid.is_empty() { unit_by_pid.insert(pid, units.len()); }
                units.push(MediaUnit { id, kind: MediaKind::LivePhoto, files });
            } else {
                if !pid.is_empty() { unit_by_pid.insert(pid, units.len()); }
                units.push(MediaUnit { id, kind: MediaKind::Image, files: vec![MediaFile { url, ext, role: FileRole::Main }] });
            }
        }
    }
    if units.is_empty() && mblog.pointer("/page_info/type").and_then(Value::as_str) != Some("video") {
        if let Some(url) = first_http(mblog.get("original_pic")) {
            units.push(MediaUnit { id: media_id_from_url(&url), kind: MediaKind::Image, files: vec![MediaFile { url: url.clone(), ext: ext_from_url(&url, "jpg"), role: FileRole::Main }] });
        }
    }
    if video_cover.is_none() {
        video_cover = first_http(mblog.pointer("/page_info/page_pic/url"));
    }

    let mut video_unit: Option<MediaUnit> = None;
    if let Some(page_info) = mblog.get("page_info").filter(|pi| pi.get("type").and_then(Value::as_str) == Some("video")) {
        let video_url = first_http(page_info.pointer("/media_info/stream_url_hd"))
            .or_else(|| first_http(page_info.pointer("/media_info/stream_url")));
        if let Some(url) = video_url {
            let id = page_info.get("object_id").map(|value| value.as_str().map(strip_object_prefix).unwrap_or_else(|| value.to_string())).unwrap_or_default();
            let mut files = vec![MediaFile { url: url.clone(), ext: ext_from_url(&url, "mp4"), role: FileRole::Main }];
            if let Some(cover) = video_cover {
                let ext = ext_from_url(&cover, "jpg");
                files.push(MediaFile { url: cover, ext, role: FileRole::Cover });
            }
            video_unit = Some(MediaUnit { id, kind: MediaKind::Video, files });
        }
    }

    // 按微博展示顺序组装：mix_media_ids 优先，缺失时退回 pics 顺序 + 视频最后。
    let mut ordered: Vec<MediaUnit> = Vec::new();
    let mix_ids: Vec<&str> = mblog.get("mix_media_ids").and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    if !mix_ids.is_empty() {
        let video_ori = mblog.pointer("/page_info/url_ori").and_then(Value::as_str);
        let mut used = vec![false; units.len()];
        let mut video_used = false;
        for id in mix_ids {
            if let Some(&index) = unit_by_pid.get(id) {
                if !used[index] { used[index] = true; ordered.push(units[index].clone()); }
            } else if let Some(video) = video_unit.as_ref() {
                if !video_used && video_ori == Some(id) { video_used = true; ordered.push(video.clone()); }
            }
        }
        for (index, unit) in units.iter().enumerate() {
            if !used[index] { ordered.push(unit.clone()); }
        }
        if let Some(video) = video_unit {
            if !video_used { ordered.push(video); }
        }
    } else {
        ordered.extend(units);
        if let Some(video) = video_unit { ordered.push(video); }
    }
    ordered
}

fn unit_is_included(kind: MediaKind, requested_type: &str) -> bool {
    match requested_type {
        "images" => matches!(kind, MediaKind::Image | MediaKind::LivePhoto),
        "video" => kind == MediaKind::Video,
        "livephoto" => kind == MediaKind::LivePhoto,
        _ => true,
    }
}

fn file_is_included(role: FileRole, live_photo_mode: &str, download_video_cover: bool) -> bool {
    match role {
        FileRole::Cover => download_video_cover,
        FileRole::LiveStill => live_photo_mode != "video",
        FileRole::LiveMotion => live_photo_mode != "image",
        FileRole::Main => true,
    }
}

fn media_kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image",
        MediaKind::Video => "video",
        MediaKind::LivePhoto => "livephoto",
    }
}

fn apply_file_times(path: &Path, post_time: &DateTime<chrono::FixedOffset>) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        let file_time: SystemTime = post_time.to_owned().into();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("打开文件以设置时间失败：{e}"))?;
        file.set_times(
            std::fs::FileTimes::new()
                .set_created(file_time)
                .set_modified(file_time)
                .set_accessed(file_time),
        ).map_err(|e| format!("设置文件创建、修改和访问时间失败：{e}"))?;
        return Ok("已设置创建、修改和访问时间".into());
    }
    #[cfg(target_os = "macos")]
    {
        let stamp = post_time.format("%Y%m%d%H%M.%S").to_string();
        let touch = std::process::Command::new("touch").args(["-a", "-m", "-t", &stamp]).arg(path).status()
            .map_err(|e| format!("设置访问和修改时间失败：{e}"))?;
        if !touch.success() { return Err("系统未能设置文件访问和修改时间".into()); }
        let setfile_date = post_time.format("%m/%d/%Y %H:%M:%S").to_string();
        match std::process::Command::new("SetFile").args(["-d", &setfile_date, "-m", &setfile_date]).arg(path).status() {
            Ok(status) if status.success() => Ok("已设置创建、修改和访问时间".into()),
            _ => Ok("已设置访问和修改时间；系统未提供可用的 SetFile，创建时间未修改".into()),
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let file_time: std::time::SystemTime = post_time.to_owned().into();
        fs::File::open(path).and_then(|file| file.set_modified(file_time))
            .map_err(|e| format!("设置文件修改时间失败：{e}"))?;
        Ok("已设置修改时间；当前平台未统一设置创建和访问时间".into())
    }
}

#[tauri::command]
pub async fn download_media(
    app: AppHandle,
    store: State<'_, SessionStore>,
    task_id: u64,
    users: Vec<String>,
    download_dir: String,
    date_from: String,
    date_to: String,
    media_type: String,
    file_template: String,
    folder_template: String,
    modify_file_time: bool,
    live_photo_mode: String,
    download_video_cover: bool,
    download_record_enabled: bool,
    download_record_mode: String,
    force: bool,
    control: State<'_, DownloadControl>,
    execution_gate: State<'_, crate::task_execution::TaskExecutionGate>,
) -> Result<Vec<DownloadSummary>, String> {
    let task_control = task_control(&control, task_id);
    if task_control.cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("下载任务已取消。".into()); }
    if task_control.running.compare_exchange(false, true, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire).is_err() {
        return Err("该下载任务已经在执行，不能重复启动。".into());
    }
    let mut _execution_guard = DownloadExecutionGuard { task: task_control.clone(), _permit: None };
    let permit = execution_gate.acquire().await?;
    _execution_guard._permit = Some(permit);
    if task_control.cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("下载任务已取消。".into()); }
    if task_control.paused.load(std::sync::atomic::Ordering::Acquire) { return Err("下载任务已暂停。".into()); }
    if users.is_empty() { return Err("请先添加至少一个目标用户。".into()); }
    let cookie = store.cookie()?;
    if crate::auth::check_cookie_availability(&cookie).await? != "valid" {
        return Err("Cookie 已失效，请重新登录微博后再开始下载。".into());
    }
    let root = resolve_download_root(&app, &download_dir)?;
    fs::create_dir_all(&root).map_err(|e| format!("无法创建下载目录：{e}"))?;
    // 下载记录库在任务开始时打开一次，循环内复用；关闭记录开关时完全不接触数据库。
    let mut record_db = if download_record_enabled { Some(download_record::open_record_db(&app)?) } else { None };
    let check_target_file = download_record_mode == "both";
    let client = reqwest::Client::builder().timeout(Duration::from_secs(45)).redirect(reqwest::redirect::Policy::limited(5)).build()
        .map_err(|e| format!("创建下载客户端失败：{e}"))?;
    let media_filter = match media_type.as_str() {
        "images" => "images", "videos" => "video", "livephoto" => "livephoto", _ => "all",
    };
    let mut summaries = Vec::new();

    for input in users {
        let uid = match user_id_from_input(&input) {
            Ok(id) => id,
            Err(error) => {
                summaries.push(DownloadSummary { user: input, downloaded: 0, skipped: 0, failed: 1, detail: error });
                continue;
            }
        };
        let mut downloaded = 0usize;
        let mut skipped = 0usize;
        let mut failed = 0usize;
        let mut page = 1usize;
        let mut since_id = String::new();
        let mut empty_pages = 0usize;
        let mut display_name = uid.clone();
        let folder_ctx = NamingContext { user: &uid, user_id: &uid, post_datetime: "", post_date: "", post_id: "", post_bid: "", media_index: 0, media_id: "" };
        let mut user_folder = root.join(folder_name(&folder_template, &folder_ctx));

        loop {
            wait_download_resume(&task_control, &mut _execution_guard, &execution_gate).await?;
            if page > 100 { break; }
            let endpoint = format!("https://m.weibo.cn/api/container/getIndex?type=uid&value={uid}&containerid=107603{uid}");
            let mut page_body: Option<Value> = None;
            let mut reached_end = false;
            for attempt in 1..=4usize {
                let mut request = client.get(&endpoint)
                    .header(COOKIE, &cookie)
                    .header(REFERER, "https://m.weibo.cn/")
                    .header(ACCEPT, "application/json, text/plain, */*")
                    .header(USER_AGENT, "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1");
                if !since_id.is_empty() {
                    request = request.query(&[("since_id", since_id.as_str())]);
                }
                let attempt_result: Result<Option<Value>, String> = match request.send().await {
                    Ok(response) if response.status().is_success() => {
                        match response.json::<Value>().await {
                            Ok(body) => {
                                let api_ok = body.get("ok").and_then(|v| {
                                    v.as_i64().map(|n| n == 1).or_else(|| v.as_str().map(|s| s == "1"))
                                }).unwrap_or(false);
                                if api_ok {
                                    Ok(Some(body))
                                } else {
                                    let api_message = body.get("msg").and_then(Value::as_str)
                                        .or_else(|| body.pointer("/data/msg").and_then(Value::as_str))
                                        .unwrap_or("接口未提供错误说明");
                                    // 参考 WeiboAlbumDownloader：移动端时间线通过 since_id 游标翻页。
                                    // 到达末尾时接口可能返回“这里还没有内容”，这是正常结束而不是下载失败。
                                    if page > 1 && (api_message.contains("这里还没有内容") || api_message.contains("暂无数据")) {
                                        Ok(None)
                                    } else {
                                        let api_code = body.get("errno").or_else(|| body.get("error_code"))
                                            .map(Value::to_string).unwrap_or_else(|| "未知".into());
                                        Err(format!("微博接口拒绝请求（错误码 {api_code}，说明：{api_message}）"))
                                    }
                                }
                            }
                            Err(error) => Err(format!("解析微博数据失败：{error}")),
                        }
                    }
                    Ok(response) => Err(format!("微博返回 HTTP {}", response.status())),
                    Err(error) => Err(format!("请求失败：{error}")),
                };
                match attempt_result {
                    Ok(Some(body)) => { page_body = Some(body); break; }
                    Ok(None) => { reached_end = true; break; }
                    Err(reason) => {
                        if attempt <= 3 {
                            let wait_ms: u64 = match attempt { 1 => 1000, 2 => 2000, _ => 4000 };
                            let _ = write_log(&app, "WARN", "download", &format!("读取用户 {uid} 第 {page} 页失败（第 {attempt} 次）：{reason}；{} 秒后重试", wait_ms / 1000));
                            wait_download_retry(&task_control, &mut _execution_guard, &execution_gate, wait_ms).await?;
                        } else {
                            let _ = write_log(&app, "ERROR", "download", &format!("读取用户 {uid} 第 {page} 页失败（第 {attempt} 次）：{reason}；已重试 3 次，记该页失败并继续后续用户"));
                        }
                    }
                }
            }
            if reached_end { break; }
            let Some(body) = page_body else {
                // 当前页重试后仍失败：游标来自本页响应，无法取得后续页游标，记一次失败后结束该用户翻页并继续下一个用户。
                failed += 1;
                break;
            };
            let next_since_id = body.pointer("/data/cardlistInfo/since_id").and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| body.pointer("/data/cardlistInfo/since_id").and_then(Value::as_i64).map(|id| id.to_string()))
                .unwrap_or_default();
            let cards = body.pointer("/data/cards").and_then(Value::as_array).cloned().unwrap_or_default();
            let cards_empty = cards.is_empty();
            let cursor_unchanged = !next_since_id.is_empty() && next_since_id == since_id;
            let mut posts_this_page = 0usize;
            for card in cards {
                let Some(post) = card.get("mblog") else { continue; };
                let post_id = post.get("id").and_then(Value::as_str).map(str::to_string)
                    .or_else(|| post.get("id").and_then(Value::as_i64).map(|id| id.to_string()))
                    .unwrap_or_default();
                if post_id.is_empty() { continue; }
                let post_time = post.get("created_at").and_then(Value::as_str).and_then(parse_post_time).unwrap_or_default();
                let post_date = post_time.get(..10).unwrap_or(&post_time).to_string();
                if !date_from.is_empty() && !post_date.is_empty() && post_date < date_from { continue; }
                if !date_to.is_empty() && !post_date.is_empty() && post_date > date_to { continue; }
                let account_name = post.pointer("/user/screen_name").and_then(Value::as_str).unwrap_or("");
                let name = post.pointer("/user/screen_name").and_then(Value::as_str).unwrap_or(&uid);
                if display_name == uid {
                    display_name = name.to_string();
                    user_folder = root.join(folder_name(&folder_template, &NamingContext { user: &display_name, user_id: &uid, post_datetime: "", post_date: "", post_id: "", post_bid: "", media_index: 0, media_id: "" }));
                    fs::create_dir_all(&user_folder).map_err(|e| format!("无法创建用户目录：{e}"))?;
                }
                let post_bid = post.get("bid").and_then(Value::as_str).unwrap_or("").to_string();
                let media_units = extract_media_units(&card);
                for (unit_index, unit) in media_units.iter().enumerate() {
                    if !unit_is_included(unit.kind, media_filter) { continue; }
                    let kind = media_kind_label(unit.kind);
                    let media_id = unit.id.as_str();
                    for file in &unit.files {
                        if !file_is_included(file.role, &live_photo_mode, download_video_cover) { continue; }
                        wait_download_resume(&task_control, &mut _execution_guard, &execution_gate).await?;
                        let naming = NamingContext { user: &display_name, user_id: &uid, post_datetime: &post_time, post_date: &post_date, post_id: &post_id, post_bid: &post_bid, media_index: unit_index + 1, media_id: &unit.id };
                        let filename = media_filename(&file_template, &naming, &file.ext);
                        let target = user_folder.join(&filename);
                        let role = file.role.as_str();
                        // 判重按文件：账号 id + 媒体 id + 文件角色；媒体 id 为空时既不判重也不写记录。
                        // 强制重新下载时跳过记录与同名文件检查，直接下载并覆盖。
                        if !force {
                            if download_record_enabled {
                                let file_recorded = if !media_id.is_empty() {
                                    match record_db.as_ref() {
                                        Some(db) => download_record::record_exists(db, &uid, media_id, role)?,
                                        None => false,
                                    }
                                } else { false };
                                if !media_id.is_empty() && (file_recorded || (check_target_file && target.exists())) {
                                    skipped += 1;
                                    continue;
                                }
                            } else if target.exists() {
                                skipped += 1;
                                continue;
                            }
                        }
                        // 强制重新下载写文件前先删除旧记录：下载失败或被强杀就保持无记录，下次普通开始可自然重下。
                        if force && download_record_enabled && !media_id.is_empty() {
                            if let Some(db) = record_db.as_mut() {
                                if let Err(error) = download_record::delete_record(db, &uid, media_id, role) {
                                    let _ = write_log(&app, "WARN", "download", &format!("清除下载记录失败：{error}"));
                                }
                            }
                        }
                        let progress_id = url::Url::parse(&file.url).ok().and_then(|parsed| parsed.path_segments().and_then(|segments| segments.filter(|part| !part.is_empty()).last().map(str::to_string))).unwrap_or_default();
                    let _ = app.emit("download-progress", DownloadProgress {
                        task_id, user: display_name.clone(), completed: downloaded + skipped + failed, total: 0,
                        media_id: progress_id.clone(), phase: "downloading".into(), percent: 0,
                        detail: if progress_id.is_empty() { "正在下载媒体".into() } else { format!("正在下载 媒体文件 {progress_id}") },
                    });
                    let mut file_downloaded = false;
                    for attempt in 1..=4usize {
                        let request = client.get(&file.url).header(REFERER, "https://m.weibo.cn/")
                            .header(USER_AGENT, "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 Version/17.0 Mobile/15E148 Safari/604.1")
                            .send().await;
                        let failure: Option<String> = match request {
                            Ok(response) if response.status().is_success() => {
                                let mut failure: Option<String> = None;
                                if let Some(parent) = target.parent() {
                                    if let Err(error) = fs::create_dir_all(parent) {
                                        failure = Some(format!("创建媒体目录失败：{error}"));
                                    }
                                }
                                if failure.is_none() {
                                    match fs::File::create(&target) {
                                        Ok(mut output) => {
                                            let total_bytes = response.content_length().unwrap_or(0);
                                            // 按单个媒体文件统计进度：每个文件从 0% 走到 100%，下一个文件重新开始。
                                            let mut written: u64 = 0;
                                            let mut last_emit = Instant::now();
                                            let mut stream = response.bytes_stream();
                                            while let Some(chunk) = stream.next().await {
                                                match chunk {
                                                    Ok(bytes) if !bytes.is_empty() => {
                                                        if let Err(error) = output.write_all(&bytes) {
                                                            failure = Some(format!("保存媒体文件失败：{error}"));
                                                            break;
                                                        }
                                                        written += bytes.len() as u64;
                                                        let percent = if total_bytes > 0 {
                                                            (written.saturating_mul(100) / total_bytes).min(99) as u8
                                                        } else {
                                                            0
                                                        };
                                                        if last_emit.elapsed() >= Duration::from_millis(120) {
                                                            last_emit = Instant::now();
                                                            let _ = app.emit("download-progress", DownloadProgress {
                                                                task_id, user: display_name.clone(), completed: downloaded + skipped + failed, total: 0,
                                                                media_id: progress_id.clone(), phase: "downloading".into(), percent,
                                                                detail: format!("正在下载 单个文件 {percent}%"),
                                                            });
                                                        }
                                                    }
                                                    Ok(_) => {}
                                                    Err(error) => {
                                                        failure = Some(format!("媒体请求失败：{error}"));
                                                        break;
                                                    }
                                                }
                                            }
                                            drop(output);
                                            if failure.is_none() && written == 0 {
                                                failure = Some("媒体文件内容为空".into());
                                            }
                                        }
                                        Err(error) => failure = Some(format!("创建媒体文件失败：{error}")),
                                    }
                                }
                                failure
                            }
                            Ok(response) => Some(format!("媒体下载失败，HTTP {}，类型 {kind}", response.status())),
                            Err(error) => Some(format!("媒体请求失败：{error}，类型 {kind}")),
                        };
                        match failure {
                            None => { file_downloaded = true; break; }
                            Some(message) => {
                                let _ = fs::remove_file(&target);
                                if attempt <= 3 {
                                    let wait_ms: u64 = match attempt { 1 => 1000, 2 => 2000, _ => 4000 };
                                    let _ = write_log(&app, "WARN", "download", &format!("媒体下载失败（第 {attempt} 次，类型 {kind}）：{message}；{} 秒后进行第 {} 次尝试", wait_ms / 1000, attempt + 1));
                                    wait_download_retry(&task_control, &mut _execution_guard, &execution_gate, wait_ms).await?;
                                } else {
                                    let _ = write_log(&app, "WARN", "download", &format!("媒体下载失败（第 {attempt} 次，类型 {kind}）：{message}；已重试 3 次，跳过该文件"));
                                    failed += 1;
                                }
                            }
                        }
                    }
                    if file_downloaded {
                        downloaded += 1;
                        // 确认写盘成功后写入记录；空媒体 id 无法作为主键，跳过记录。
                        if download_record_enabled && !media_id.is_empty() {
                            if let Some(db) = record_db.as_mut() {
                                if let Err(error) = download_record::insert_record(db, &uid, account_name, media_id, role, &post_id, &filename) {
                                    let _ = write_log(&app, "WARN", "download", &format!("写入下载记录失败：{error}"));
                                }
                            }
                        }
                        if modify_file_time {
                            let post_time_value = post.get("created_at").and_then(Value::as_str).and_then(|raw| DateTime::parse_from_str(raw, "%a %b %d %H:%M:%S %z %Y").ok());
                            if let Some(timestamp) = post_time_value {
                                match apply_file_times(&target, &timestamp) {
                                    Ok(message) => { let _ = write_log(&app, "INFO", "download", &format!("微博文件时间处理结果：{message}")); }
                                    Err(error) => { let _ = write_log(&app, "WARN", "download", &format!("设置微博文件时间失败，保留系统支持的默认值：{error}")); }
                                }
                            } else {
                                let _ = write_log(&app, "WARN", "download", "微博接口未返回可解析的完整发布时间，文件时间保留系统时间");
                            }
                        }
                    }
                    let _ = app.emit("download-progress", DownloadProgress {
                        task_id, user: display_name.clone(), completed: downloaded + skipped + failed, total: 0,
                        media_id: progress_id, phase: "completed".into(), percent: 100,
                        detail: format!("已下载 {downloaded}，跳过 {skipped}，失败 {failed}"),
                    });
                    }
                }
                posts_this_page += 1;
            }
            if posts_this_page == 0 { empty_pages += 1; } else { empty_pages = 0; }
            if empty_pages >= 2 || cards_empty || next_since_id.is_empty() || cursor_unchanged { break; }
            since_id = next_since_id;
            page += 1;
            let delay = Duration::from_millis(settings::request_delay_ms(&app));
            let _ = tauri::async_runtime::spawn_blocking(move || std::thread::sleep(delay)).await;
        }
        summaries.push(DownloadSummary {
            user: display_name.clone(), downloaded, skipped, failed,
            detail: format!("完成：下载 {downloaded}，跳过 {skipped}，失败 {failed}"),
        });
        let _ = write_log(&app, "INFO", "download", &format!("用户 {uid} 下载结束：下载 {downloaded}，跳过 {skipped}，失败 {failed}"));
    }
    Ok(summaries)
}
