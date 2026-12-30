mod auth;
mod comment;
mod delete;
mod download;
mod download_record;
mod follow;
mod logger;
mod settings;
mod task_execution;
mod unlike;
mod webdav;

use rusqlite::Connection;
use std::{fs, path::PathBuf};
use tauri::{Manager, RunEvent, WindowEvent};

fn app_data_file(app: &tauri::AppHandle, name: &str) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|dir| dir.join(name))
}


pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let handle = app.handle().clone();
            let saved_settings = settings::load_startup_settings(&handle);
            app.manage(delete::DeleteSearchControl::default());
            app.manage(unlike::UnlikeSearchControl::default());
            app.manage(comment::CommentSearchControl::default());
            app.manage(follow::FollowSearchControl::default());
            app.manage(download::DownloadControl::default());
            app.manage(task_execution::TaskExecutionGate::default());
            // 启动时从独立配置文件恢复 Cookie；Cookie 不写入日志。
            app.manage(auth::SessionStore::from_saved_cookie(saved_settings.cookie.clone()));
            if let Some(window) = app.get_webview_window("main") {
                // 首次启动没有保存尺寸时，按扣除任务栏后的工作区逻辑尺寸的 65%×75% 计算，不低于最小尺寸；有记录则恢复上次尺寸。
                let ratio_size = window.current_monitor().ok().flatten().map(|monitor| {
                    let scale = monitor.scale_factor();
                    let work_size = monitor.work_area().size;
                    let width = (work_size.width as f64 / scale * 0.65).max(980.0);
                    let height = (work_size.height as f64 / scale * 0.75).max(640.0);
                    (width, height)
                });
                let width = match saved_settings.window_size.width {
                    Some(value) => value.clamp(980.0, 2400.0),
                    None => ratio_size.map(|size| size.0).unwrap_or(1280.0),
                };
                let height = match saved_settings.window_size.height {
                    Some(value) => value.clamp(640.0, 1800.0),
                    None => ratio_size.map(|size| size.1).unwrap_or(820.0),
                };
                let _ = window.set_size(tauri::Size::Logical(tauri::LogicalSize { width, height }));
                // 尺寸可恢复，位置始终居中。
                let _ = window.center();
            }
            if let Some(path) = app_data_file(&handle, "weibo-manager.sqlite3") {
                if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
                if let Ok(db) = Connection::open(path) {
                    let _ = db.execute_batch(
                        "PRAGMA journal_mode=WAL;
                         CREATE TABLE IF NOT EXISTS app_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                         CREATE TABLE IF NOT EXISTS tasks (id TEXT PRIMARY KEY, kind TEXT NOT NULL, state TEXT NOT NULL, created_at TEXT NOT NULL, detail TEXT NOT NULL);
                         CREATE TABLE IF NOT EXISTS media_records (media_id TEXT PRIMARY KEY, user_id TEXT NOT NULL, media_type TEXT NOT NULL, local_path TEXT, state TEXT NOT NULL, paired_media_id TEXT);
                         PRAGMA user_version = 1;"
                    );
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            auth::start_qr_login,
            auth::finish_qr_login,
            auth::ensure_qr_login_controls,
            auth::show_qr_login_error,
            auth::take_qr_login_action,
            auth::is_qr_login_window_open,
            auth::close_qr_login_window,
            auth::import_weibo_cookie,
            auth::get_weibo_account,
            auth::get_weibo_cookie,
            auth::check_weibo_cookie,
            auth::delete_weibo_cookie,
            download::download_media,
            download::prepare_download_task,
            download::create_download_task,
            download::resolve_download_user,
            download::select_download_directory,
            download::open_download_directory,
            download::get_download_tasks,
            download::save_download_task,
            download::normalize_unfinished_tasks,
            download::remove_download_tasks,
            download::set_download_paused,
            download::cancel_download,
            download_record::search_download_records,
            download_record::delete_download_records,
            download_record::export_download_records,
            download_record::import_download_records,
            webdav::get_webdav_config,
            webdav::save_webdav_config,
            webdav::check_webdav_connection,
            webdav::upload_download_records_webdav,
            webdav::restore_download_records_webdav,
            delete::get_delete_posts,
            delete::set_delete_search_paused,
            delete::set_delete_search_cancelled,
            delete::create_delete_task,
            delete::get_delete_tasks,
            delete::remove_delete_tasks,
            delete::execute_delete_task,
            delete::set_delete_task_paused,
            delete::set_delete_task_cancelled,
            unlike::get_like_posts,
            unlike::set_unlike_search_paused,
            unlike::set_unlike_search_cancelled,
            unlike::create_unlike_task,
            unlike::get_unlike_tasks,
            unlike::remove_unlike_tasks,
            unlike::execute_unlike_task,
            unlike::set_unlike_task_paused,
            unlike::set_unlike_task_cancelled,
            comment::get_comment_posts,
            comment::set_comment_search_paused,
            comment::set_comment_search_cancelled,
            comment::create_comment_task,
            comment::get_comment_tasks,
            comment::remove_comment_tasks,
            comment::execute_comment_task,
            comment::set_comment_task_paused,
            comment::set_comment_task_cancelled,
            follow::get_follow_users,
            follow::get_follow_groups,
            follow::set_follow_search_paused,
            follow::set_follow_search_cancelled,
            follow::create_follow_task,
            follow::get_follow_tasks,
            follow::remove_follow_tasks,
            follow::execute_follow_task,
            follow::set_follow_task_paused,
            follow::set_follow_task_cancelled,
            settings::get_config_file_names,
            settings::get_app_settings,
            settings::save_app_setting,
            logger::get_logging_enabled,
            logger::set_logging_enabled,
            logger::log_message,
            logger::open_log_folder,
            settings::get_request_interval,
            settings::save_request_interval,
            settings::get_download_directory,
            settings::save_download_directory,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Weibo Manager");

    app.run(|app_handle, event| {
        if let RunEvent::WindowEvent { label, event: WindowEvent::Resized(size), .. } = event {
            // 只保存主窗口尺寸，避免微博扫码登录窗口覆盖主窗口设置。
            if label == "main" {
                if let Some(window) = app_handle.get_webview_window(&label) {
                    let scale = window.scale_factor().unwrap_or(1.0);
                    let logical = size.to_logical::<f64>(scale);
                    settings::save_window_size(&app_handle, logical.width, logical.height);
                }
            }
        }
    });
}
