use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::DialogExt;

const RECORD_FILE_NAME: &str = "download_record.sqlite";
const SCHEMA_VERSION: i64 = 3;
const EXPORT_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadRecord {
    pub account_id: String,
    pub account_name: String,
    pub media_id: String,
    pub role: String,
    pub post_id: String,
    pub file_name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadRecordKey {
    pub account_id: String,
    pub media_id: String,
    pub role: String,
}

/// 导出/导入共用的 JSON 文件结构，带版本号便于后续兼容处理。
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadRecordFile {
    version: u32,
    exported_at: String,
    records: Vec<DownloadRecord>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRecordsResult {
    pub count: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportRecordsResult {
    pub added: usize,
    pub updated: usize,
    pub ignored: usize,
}

fn record_db_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| format!("无法定位应用数据目录：{e}"))?;
    fs::create_dir_all(&dir).map_err(|e| format!("无法创建应用数据目录：{e}"))?;
    Ok(dir.join(RECORD_FILE_NAME))
}

/// 独立单文件记录库：关闭 WAL，避免附带 -wal/-shm，便于整份复制迁移。
pub fn open_record_db(app: &AppHandle) -> Result<Connection, String> {
    let db = Connection::open(record_db_path(app)?).map_err(|e| format!("无法打开下载记录数据库：{e}"))?;
    db.execute_batch(
        "PRAGMA journal_mode=DELETE;
         CREATE TABLE IF NOT EXISTS download_record (
             account_id TEXT NOT NULL,
             account_name TEXT NOT NULL,
             media_id TEXT NOT NULL,
             role TEXT NOT NULL,
             post_id TEXT NOT NULL,
             file_name TEXT NOT NULL,
             PRIMARY KEY (account_id, media_id, role)
         );
         CREATE INDEX IF NOT EXISTS idx_download_record_file_name ON download_record(file_name);
         CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    ).map_err(|e| format!("初始化下载记录数据库失败：{e}"))?;
    db.execute("INSERT OR IGNORE INTO meta (key, value) VALUES ('schema_version', ?1)", params![SCHEMA_VERSION.to_string()])
        .map_err(|e| format!("初始化下载记录版本信息失败：{e}"))?;
    Ok(db)
}

pub fn record_exists(db: &Connection, account_id: &str, media_id: &str, role: &str) -> Result<bool, String> {
    let count: i64 = db.query_row(
        "SELECT COUNT(1) FROM download_record WHERE account_id=?1 AND media_id=?2 AND role=?3",
        params![account_id, media_id, role],
        |row| row.get(0),
    ).map_err(|e| format!("查询下载记录失败：{e}"))?;
    Ok(count > 0)
}

/// 幂等写入：同一账号、媒体 id 与文件角色重复成功下载时只更新落盘文件名、推文 id 与作者昵称。
pub fn insert_record(db: &mut Connection, account_id: &str, account_name: &str, media_id: &str, role: &str, post_id: &str, file_name: &str) -> Result<(), String> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("无法开始下载记录事务：{e}"))?;
    tx.execute(
        "INSERT INTO download_record (account_id, account_name, media_id, role, post_id, file_name) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(account_id, media_id, role) DO UPDATE SET account_name=excluded.account_name, post_id=excluded.post_id, file_name=excluded.file_name",
        params![account_id, account_name, media_id, role, post_id, file_name],
    ).map_err(|e| format!("写入下载记录失败：{e}"))?;
    tx.commit().map_err(|e| format!("提交下载记录事务失败：{e}"))?;
    Ok(())
}

/// 强制重新下载写文件前删除单条记录：失败或被中断时保持无记录，下次普通开始可自然重下。
pub fn delete_record(db: &mut Connection, account_id: &str, media_id: &str, role: &str) -> Result<(), String> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("无法开始删除下载记录事务：{e}"))?;
    tx.execute(
        "DELETE FROM download_record WHERE account_id=?1 AND media_id=?2 AND role=?3",
        params![account_id, media_id, role],
    ).map_err(|e| format!("删除下载记录失败：{e}"))?;
    tx.commit().map_err(|e| format!("提交下载记录删除失败：{e}"))?;
    Ok(())
}

fn query_records(db: &Connection, query: &str) -> Result<Vec<DownloadRecord>, String> {
    let mut statement = db.prepare(
        "SELECT account_id, account_name, media_id, role, post_id, file_name FROM download_record
         WHERE ?1 = ''
            OR account_name LIKE '%' || ?1 || '%'
            OR account_id LIKE '%' || ?1 || '%'
            OR post_id LIKE '%' || ?1 || '%'
            OR media_id LIKE '%' || ?1 || '%'
            OR file_name LIKE '%' || ?1 || '%'
         ORDER BY account_id, media_id, role",
    ).map_err(|e| format!("读取下载记录失败：{e}"))?;
    let rows = statement.query_map(params![query], |row| {
        Ok(DownloadRecord {
            account_id: row.get(0)?,
            account_name: row.get(1)?,
            media_id: row.get(2)?,
            role: row.get(3)?,
            post_id: row.get(4)?,
            file_name: row.get(5)?,
        })
    }).map_err(|e| format!("读取下载记录失败：{e}"))?;
    let mut records = Vec::new();
    for row in rows {
        records.push(row.map_err(|e| format!("读取下载记录失败：{e}"))?);
    }
    Ok(records)
}

#[tauri::command]
pub fn search_download_records(
    app: AppHandle,
    query: String,
) -> Result<Vec<DownloadRecord>, String> {
    let db = open_record_db(&app)?;
    query_records(&db, query.trim())
}

#[tauri::command]
pub fn delete_download_records(app: AppHandle, records: Vec<DownloadRecordKey>) -> Result<usize, String> {
    if records.is_empty() { return Ok(0); }
    let mut db = open_record_db(&app)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("无法开始删除下载记录事务：{e}"))?;
    let mut removed = 0usize;
    for key in records {
        removed += tx.execute(
            "DELETE FROM download_record WHERE account_id=?1 AND media_id=?2 AND role=?3",
            params![key.account_id, key.media_id, key.role],
        ).map_err(|e| format!("删除下载记录失败：{e}"))?;
    }
    tx.commit().map_err(|e| format!("提交下载记录删除失败：{e}"))?;
    Ok(removed)
}

/// 生成与本地导出文件一致的 JSON，供本地导出和 WebDAV 上传共用。
pub(crate) fn export_records_json(app: &AppHandle) -> Result<(String, usize), String> {
    let db = open_record_db(app)?;
    let records = query_records(&db, "")?;
    let count = records.len();
    let payload = DownloadRecordFile {
        version: EXPORT_VERSION,
        exported_at: chrono::Local::now().to_rfc3339(),
        records,
    };
    let json = serde_json::to_string_pretty(&payload).map_err(|e| format!("生成导出文件失败：{e}"))?;
    Ok((json, count))
}

/// 解析备份 JSON 并合并入库，供本地导入和 WebDAV 恢复共用。
pub(crate) fn merge_backup_json(app: &AppHandle, raw: &str) -> Result<ImportRecordsResult, String> {
    let payload: DownloadRecordFile = serde_json::from_str(raw).map_err(|e| format!("导入文件格式不正确：{e}"))?;
    if payload.version != EXPORT_VERSION {
        return Err(format!("不支持的下载记录文件版本：{}", payload.version));
    }
    let mut db = open_record_db(app)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("无法开始导入下载记录事务：{e}"))?;
    let mut added = 0usize;
    let mut updated = 0usize;
    let mut ignored = 0usize;
    for record in payload.records {
        if record.account_id.trim().is_empty() || record.media_id.trim().is_empty() || record.role.trim().is_empty() {
            ignored += 1;
            continue;
        }
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM download_record WHERE account_id=?1 AND media_id=?2 AND role=?3)",
            params![record.account_id, record.media_id, record.role],
            |row| row.get(0),
        ).map_err(|e| format!("查询下载记录失败：{e}"))?;
        tx.execute(
            "INSERT INTO download_record (account_id, account_name, media_id, role, post_id, file_name) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(account_id, media_id, role) DO UPDATE SET account_name=excluded.account_name, post_id=excluded.post_id, file_name=excluded.file_name",
            params![record.account_id, record.account_name, record.media_id, record.role, record.post_id, record.file_name],
        ).map_err(|e| format!("写入导入记录失败：{e}"))?;
        if exists { updated += 1; } else { added += 1; }
    }
    tx.commit().map_err(|e| format!("提交导入下载记录事务失败：{e}"))?;
    Ok(ImportRecordsResult { added, updated, ignored })
}

/// 把全部下载记录导出为 JSON 文件；取消保存返回 None。
#[tauri::command]
pub fn export_download_records(app: AppHandle) -> Result<Option<ExportRecordsResult>, String> {
    let (json, count) = export_records_json(&app)?;
    let default_name = format!("weibo-download-records-{}.json", chrono::Local::now().format("%Y%m%d-%H%M%S"));
    let mut dialog = app.dialog().file().add_filter("JSON 文件", &["json"]).set_file_name(&default_name);
    if let Ok(dir) = app.path().download_dir() {
        if dir.is_dir() { dialog = dialog.set_directory(dir); }
    }
    let Some(selected) = dialog.blocking_save_file() else { return Ok(None); };
    let mut path = selected.into_path().map_err(|e| format!("无法读取所选保存路径：{e}"))?;
    if path.extension().is_none() { path.set_extension("json"); }
    fs::write(&path, json).map_err(|e| format!("写入导出文件失败：{e}"))?;
    Ok(Some(ExportRecordsResult { count }))
}

/// 从导出的 JSON 文件导入记录，按 (account_id, media_id, role) 合并：已存在则更新，空主键记录忽略。
#[tauri::command]
pub fn import_download_records(app: AppHandle) -> Result<Option<ImportRecordsResult>, String> {
    let dialog = app.dialog().file().add_filter("JSON 文件", &["json"]);
    let Some(selected) = dialog.blocking_pick_file() else { return Ok(None); };
    let path = selected.into_path().map_err(|e| format!("无法读取所选文件：{e}"))?;
    let raw = fs::read_to_string(&path).map_err(|e| format!("读取导入文件失败：{e}"))?;
    Ok(Some(merge_backup_json(&app, &raw)?))
}
