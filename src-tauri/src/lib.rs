#[cfg(windows)]
mod cli;
mod download;
mod download_file;
mod signing;

use download::DownloadError;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use signing::Credentials;
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

const VERSION_URL: &str =
    "https://s-file-2.ykt.cbern.com.cn/zxx/ndrs/resources/tch_material/version/data_version.json";
const PLATFORM_HOME: &str = "https://basic.smartedu.cn/";
const LOGIN_WINDOW: &str = "smartedu-login";
const LOGIN_REQUIRED: &str = "尚未登录或登录已过期，请先点击右上角登录平台";
// Reads the platform's own login token; values never leave the Rust process.
const READ_TOKEN_SCRIPT: &str = r#"(() => {
  try {
    const tokens = [];
    for (let index = 0; index < localStorage.length; index++) {
      const key = localStorage.key(index) || '';
      if (/^ND_UC_AUTH-.*&token$/.test(key)) tokens.push(localStorage.getItem(key));
    }
    return { ready: document.readyState === 'complete', tokens };
  } catch (_) {
    return { ready: false, tokens: [] };
  }
})()"#;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextbookResource {
    content_id: String,
    title: String,
    stage: String,
    subject: String,
    grade: String,
    volume: String,
    edition: String,
    resource_year: String,
    online_time: String,
    update_time: String,
    size_bytes: u64,
    local_state: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogResponse {
    resources: Vec<TextbookResource>,
    source: String,
    cached_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Filters {
    stage: String,
    subject: String,
    grade: String,
    volume: String,
    edition: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppSettings {
    download_directory: String,
    effective_download_directory: String,
    default_download_directory: String,
    filename_template: String,
    startup_filter_mode: String,
    default_filters: Filters,
    last_filters: Filters,
    default_skip_downloaded: bool,
    last_skip_downloaded: bool,
    default_view: String,
    download_notifications: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SettingsPatch {
    filename_template: Option<String>,
    startup_filter_mode: Option<String>,
    default_filters: Option<Filters>,
    last_filters: Option<Filters>,
    default_skip_downloaded: Option<bool>,
    last_skip_downloaded: Option<bool>,
    default_view: Option<String>,
    download_notifications: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionStatus {
    has_saved_session: bool,
    auto_closed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueTask {
    id: String,
    resource: TextbookResource,
    content_id: String,
    title: String,
    resource_year: String,
    size_bytes: u64,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    received_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    completed_at: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueState {
    batch_id: Option<String>,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_at: Option<String>,
    tasks: Vec<QueueTask>,
    history: Vec<Value>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LibraryItem {
    content_id: String,
    title: String,
    stage: String,
    subject: String,
    grade: String,
    volume: String,
    edition: String,
    resource_year: String,
    file_name: String,
    path: String,
    size: u64,
    completed_at: String,
    exists: bool,
}

struct AppState {
    settings: Mutex<AppSettings>,
    queue: Mutex<QueueState>,
    queue_runtime: Mutex<QueueRuntime>,
    // In-memory only. The persistent copy stays in WebView2's own localStorage.
    credentials: tokio::sync::Mutex<Option<Credentials>>,
    settings_path: PathBuf,
    catalog_cache_path: PathBuf,
    library_path: PathBuf,
    queue_path: PathBuf,
}

#[derive(Default)]
struct QueueRuntime {
    worker_active: bool,
    active_signal: Option<Arc<AtomicU8>>,
}

const DOWNLOAD_RUNNING: u8 = 0;
const DOWNLOAD_PAUSED: u8 = 1;
const DOWNLOAD_CANCELED: u8 = 2;

enum DownloadFailure {
    Interrupted(u8),
    Failed(String),
}

fn now_string() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

fn attempt_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}-{}",
        now_string(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn ensure_worker_stopped(state: &AppState) -> Result<(), String> {
    if state
        .queue_runtime
        .lock()
        .map_err(|error| error.to_string())?
        .worker_active
    {
        return Err("上一项下载正在结束，请稍后重试".into());
    }
    Ok(())
}

fn iso_now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| now_string())
}

fn default_settings(default_download_directory: String) -> AppSettings {
    AppSettings {
        download_directory: String::new(),
        effective_download_directory: default_download_directory.clone(),
        default_download_directory,
        filename_template: "{学段}_{学科}_{年级}_{册次}_{版本}_{年度}_{短ID}".into(),
        startup_filter_mode: "last".into(),
        default_filters: Filters::default(),
        last_filters: Filters::default(),
        default_skip_downloaded: true,
        last_skip_downloaded: true,
        default_view: "catalog".into(),
        download_notifications: true,
    }
}

fn string_at(value: &Value, path: &[&str]) -> String {
    let mut current = value;
    for key in path {
        current = &current[*key];
    }
    current.as_str().unwrap_or_default().to_string()
}

fn infer_from_title(title: &str, values: &[&str]) -> String {
    values
        .iter()
        .find(|value| title.contains(**value))
        .copied()
        .unwrap_or_default()
        .to_string()
}

fn normalize_resource(item: &Value) -> Option<TextbookResource> {
    let content_id = string_at(item, &["id"]);
    if content_id.is_empty() {
        return None;
    }
    let tags: HashMap<String, String> = item["tag_list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tag| {
            let id = string_at(tag, &["tag_dimension_id"]);
            let name = string_at(tag, &["tag_name"]);
            (!id.is_empty() && !name.is_empty()).then_some((id, name))
        })
        .collect();
    let title = match string_at(item, &["global_title", "zh-CN"]) {
        value if value.is_empty() => content_id.clone(),
        value => value,
    };
    let grade = tags.get("zxxnj").cloned().unwrap_or_else(|| {
        infer_from_title(
            &title,
            &[
                "一年级",
                "二年级",
                "三年级",
                "四年级",
                "五年级",
                "六年级",
                "七年级",
                "八年级",
                "九年级",
            ],
        )
    });
    let subject = tags.get("zxxxk").cloned().unwrap_or_else(|| {
        infer_from_title(
            &title,
            &[
                "语文",
                "数学",
                "英语",
                "物理",
                "化学",
                "生物",
                "历史",
                "地理",
                "道德与法治",
            ],
        )
    });
    let volume = tags
        .get("zxxcc")
        .cloned()
        .unwrap_or_else(|| infer_from_title(&title, &["上册", "下册", "全一册"]));
    let stage = tags.get("zxxxd").cloned().unwrap_or_else(|| {
        if ["一年级", "二年级", "三年级", "四年级", "五年级", "六年级"].contains(&grade.as_str())
        {
            "小学".into()
        } else if ["七年级", "八年级", "九年级"].contains(&grade.as_str()) {
            "初中".into()
        } else {
            String::new()
        }
    });
    Some(TextbookResource {
        content_id,
        title,
        stage,
        subject,
        grade,
        volume,
        edition: tags.get("zxxbb").cloned().unwrap_or_default(),
        resource_year: tags.get("bknd").cloned().unwrap_or_default(),
        online_time: string_at(item, &["online_time"]),
        update_time: string_at(item, &["update_time"]),
        size_bytes: item["custom_properties"]["size"]
            .as_u64()
            .unwrap_or_default(),
        local_state: "not-downloaded".into(),
    })
}

async fn fetch_catalog() -> Result<Vec<TextbookResource>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| error.to_string())?;
    let version: Value = client
        .get(VERSION_URL)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?
        .json()
        .await
        .map_err(|error| error.to_string())?;
    let urls: Vec<String> = string_at(&version, &["urls"])
        .split(',')
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string)
        .collect();
    let parts = futures_util::future::try_join_all(urls.into_iter().map(|url| {
        let client = client.clone();
        async move {
            client
                .get(url)
                .send()
                .await
                .map_err(|error| error.to_string())?
                .error_for_status()
                .map_err(|error| error.to_string())?
                .json::<Value>()
                .await
                .map_err(|error| error.to_string())
        }
    }))
    .await?;
    let mut resources = Vec::new();
    for part in parts {
        if let Some(items) = part.as_array() {
            resources.extend(items.iter().filter_map(normalize_resource));
        }
    }
    Ok(resources)
}

fn idle_queue() -> QueueState {
    QueueState {
        batch_id: None,
        status: "idle".into(),
        created_at: None,
        tasks: vec![],
        history: vec![],
    }
}

fn persist_queue(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let Ok(queue) = state.queue.lock().map(|queue| queue.clone()) else {
        return;
    };
    if let Ok(json) = serde_json::to_string_pretty(&queue) {
        let _ = fs::write(&state.queue_path, json);
    }
}

fn emit_queue(app: &tauri::AppHandle) -> QueueState {
    let queue = app
        .state::<AppState>()
        .queue
        .lock()
        .map(|queue| queue.clone())
        .unwrap_or_else(|_| idle_queue());
    let _ = app.emit("download:queue", queue.clone());
    queue
}

fn archive_current(queue: &mut QueueState) {
    if queue.tasks.is_empty() {
        return;
    }
    let archived = serde_json::json!({
        "id": queue.batch_id.clone(),
        "status": queue.status.clone(),
        "createdAt": queue.created_at.clone(),
        "updatedAt": iso_now(),
        "tasks": queue.tasks.clone(),
    });
    queue.history.insert(0, archived);
    queue.history.truncate(5);
}

fn part_path(resource: &TextbookResource, settings: &AppSettings) -> PathBuf {
    let target = PathBuf::from(&settings.effective_download_directory)
        .join(output_filename(resource, &settings.filename_template));
    PathBuf::from(format!("{}.part", target.to_string_lossy()))
}

fn mark_downloaded(resources: &mut [TextbookResource], library_path: &PathBuf) {
    let downloaded: std::collections::HashSet<String> = fs::read_to_string(library_path)
        .ok()
        .and_then(|json| serde_json::from_str::<Vec<LibraryItem>>(&json).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|item| PathBuf::from(&item.path).is_file())
        .map(|item| item.content_id)
        .collect();
    for resource in resources {
        resource.local_state = if downloaded.contains(&resource.content_id) {
            "downloaded"
        } else {
            "not-downloaded"
        }
        .into();
    }
}

fn is_platform_url(url: &tauri::Url) -> bool {
    url.host_str().is_some_and(|host| {
        let host = host.to_ascii_lowercase();
        url.scheme() == "https"
            && (host == "smartedu.cn"
                || host.ends_with(".smartedu.cn")
                || host == "ykt.cbern.com.cn"
                || host.ends_with(".ykt.cbern.com.cn"))
    })
}

#[derive(Deserialize, Default)]
struct TokenProbe {
    #[serde(default)]
    ready: bool,
    #[serde(default)]
    tokens: Vec<Option<String>>,
}

async fn read_token_probe(window: &WebviewWindow) -> Option<TokenProbe> {
    let on_platform = window
        .url()
        .ok()
        .is_some_and(|url| url.scheme() == "https" && url.host_str() == Some("basic.smartedu.cn"));
    if !on_platform {
        return None;
    }
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let sender = Mutex::new(Some(sender));
    window
        .eval_with_callback(READ_TOKEN_SCRIPT, move |result| {
            if let Some(sender) = sender.lock().ok().and_then(|mut sender| sender.take()) {
                let _ = sender.send(result);
            }
        })
        .ok()?;
    let result = tokio::time::timeout(Duration::from_secs(5), receiver)
        .await
        .ok()?
        .ok()?;
    serde_json::from_str(&result).ok()
}

fn credentials_from(probe: &TokenProbe) -> Option<Credentials> {
    signing::best_credentials(probe.tokens.iter().flatten().map(String::as_str))
}

// Loads the platform in a hidden window and reads its login token from localStorage.
// The platform page may also renew the token while it runs.
async fn probe_platform_token(app: &tauri::AppHandle) -> Result<Option<Credentials>, String> {
    if let Some(window) = app.get_webview_window(LOGIN_WINDOW) {
        if let Some(credentials) = read_token_probe(&window)
            .await
            .as_ref()
            .and_then(credentials_from)
        {
            return Ok(Some(credentials));
        }
    }
    static NEXT_SESSION_WINDOW: AtomicU64 = AtomicU64::new(0);
    let session_number = NEXT_SESSION_WINDOW.fetch_add(1, Ordering::Relaxed);
    let window = WebviewWindowBuilder::new(
        app,
        format!("smartedu-session-{session_number}"),
        WebviewUrl::External(PLATFORM_HOME.parse().map_err(|error| format!("{error}"))?),
    )
    .title("正在检查平台登录状态")
    .visible(false)
    .focused(false)
    .skip_taskbar(true)
    .on_navigation(is_platform_url)
    .build()
    .map_err(|error| format!("无法检查登录状态：{error}"))?;
    let started = Instant::now();
    let mut ready_since: Option<Instant> = None;
    let mut found = None;
    while started.elapsed() < Duration::from_secs(20) {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let Some(probe) = read_token_probe(&window).await else {
            continue;
        };
        if let Some(credentials) = credentials_from(&probe) {
            found = Some(credentials);
            break;
        }
        if probe.ready {
            let since = *ready_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(3) {
                break;
            }
        }
    }
    let _ = window.destroy();
    Ok(found)
}

async fn current_credentials(
    app: &tauri::AppHandle,
    refresh: bool,
) -> Result<Option<Credentials>, String> {
    let state = app.state::<AppState>();
    let mut cached = state.credentials.lock().await;
    if !refresh {
        if let Some(credentials) = cached.as_ref().filter(|credentials| credentials.is_valid()) {
            return Ok(Some(credentials.clone()));
        }
    }
    *cached = probe_platform_token(app).await?;
    Ok(cached.clone())
}

fn format_expiry(credentials: &Credentials) -> Option<String> {
    let millis = credentials.expires_at_ms?;
    time::OffsetDateTime::from_unix_timestamp_nanos(millis as i128 * 1_000_000)
        .ok()?
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}

fn status_from(credentials: Option<&Credentials>, auto_closed: bool) -> SessionStatus {
    SessionStatus {
        has_saved_session: credentials.is_some(),
        auto_closed,
        expires_at: credentials.and_then(format_expiry),
    }
}

fn sanitize_filename(value: &str) -> String {
    let invalid = Regex::new(r#"[\\/:*?\"<>|\x00-\x1f]"#).expect("valid filename regex");
    let repeated = Regex::new(r"_+").expect("valid underscore regex");
    repeated
        .replace_all(&invalid.replace_all(value, "_"), "_")
        .trim()
        .trim_end_matches(&['.', ' '][..])
        .to_string()
}

fn output_filename(resource: &TextbookResource, template: &str) -> String {
    let source = if template.trim().is_empty() {
        "{学段}_{学科}_{年级}_{册次}_{版本}_{年度}_{短ID}"
    } else {
        template
    };
    let short_id = resource.content_id.chars().take(8).collect::<String>();
    let replacements = [
        ("{教材名称}", resource.title.as_str()),
        ("{学段}", resource.stage.as_str()),
        ("{学科}", resource.subject.as_str()),
        ("{年级}", resource.grade.as_str()),
        ("{册次}", resource.volume.as_str()),
        ("{版本}", resource.edition.as_str()),
        ("{年度}", resource.resource_year.as_str()),
        ("{资源ID}", resource.content_id.as_str()),
        ("{短ID}", short_id.as_str()),
    ];
    let mut rendered = source.to_string();
    for (token, value) in replacements {
        rendered = rendered.replace(token, value);
    }
    rendered = Regex::new(r"\{[^{}]+\}")
        .expect("valid template regex")
        .replace_all(&rendered, "")
        .to_string();
    rendered = sanitize_filename(&rendered);
    if rendered.is_empty() {
        rendered = format!("教材_{short_id}");
    }
    rendered = Regex::new(r"(?i)\.pdf$")
        .expect("valid extension regex")
        .replace(&rendered, "")
        .to_string();
    if !source.contains("{短ID}") && !source.contains("{资源ID}") {
        rendered.push('_');
        rendered.push_str(&short_id);
    }
    format!("{rendered}.pdf")
}

fn update_task<F>(app: &tauri::AppHandle, task_id: &str, update: F)
where
    F: FnOnce(&mut QueueTask, &mut QueueState),
{
    let state = app.state::<AppState>();
    let snapshot = {
        let mut queue = match state.queue.lock() {
            Ok(value) => value,
            Err(_) => return,
        };
        let Some(index) = queue.tasks.iter().position(|task| task.id == task_id) else {
            return;
        };
        let mut task = queue.tasks.remove(index);
        update(&mut task, &mut queue);
        task.updated_at = Some(iso_now());
        queue.tasks.insert(index, task);
        queue.clone()
    };
    let _ = app.emit("download:queue", snapshot);
}

fn report_progress(
    app: &tauri::AppHandle,
    task_id: &str,
    phase: &str,
    message: &str,
    received_bytes: Option<u64>,
    total_bytes: Option<u64>,
) {
    update_task(app, task_id, |task, _queue| {
        task.phase = Some(phase.into());
        task.message = Some(message.into());
        task.received_bytes = received_bytes;
        task.total_bytes = total_bytes;
    });
    let state = app.state::<AppState>();
    if let Ok(queue) = state.queue.lock() {
        if let Some(task) = queue.tasks.iter().find(|task| task.id == task_id) {
            let _ = app.emit(
                "download:progress",
                serde_json::json!({
                    "taskId": task.id,
                    "contentId": task.content_id,
                    "phase": phase,
                    "message": message,
                    "receivedBytes": received_bytes,
                    "totalBytes": total_bytes,
                }),
            );
        }
    };
}

async fn save_library_item(app: &tauri::AppHandle, item: LibraryItem) -> Result<(), String> {
    let path = app.state::<AppState>().library_path.clone();
    let mut items: Vec<LibraryItem> = tokio::fs::read_to_string(&path)
        .await
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    items.retain(|current| current.content_id != item.content_id);
    items.insert(0, item);
    tokio::fs::write(
        path,
        serde_json::to_vec_pretty(&items).map_err(|error| error.to_string())?,
    )
    .await
    .map_err(|error| error.to_string())
}

fn failure_message(error: DownloadError) -> DownloadFailure {
    match error {
        DownloadError::Interrupted(directive) => DownloadFailure::Interrupted(directive),
        DownloadError::Unauthorized(detail) => {
            DownloadFailure::Failed(format!("登录已失效，请重新登录后重试（{detail}）"))
        }
        DownloadError::Forbidden(detail) => {
            DownloadFailure::Failed(format!("平台拒绝访问该教材，账号可能没有权限（{detail}）"))
        }
        DownloadError::Network(detail) => {
            DownloadFailure::Failed(format!("网络中断，已保留进度，可重试继续（{detail}）"))
        }
        DownloadError::Failed(detail) => DownloadFailure::Failed(detail),
    }
}

async fn download_single(
    app: tauri::AppHandle,
    resource: TextbookResource,
    task_id: String,
    signal: Arc<AtomicU8>,
) -> Result<(PathBuf, u64), DownloadFailure> {
    report_progress(&app, &task_id, "resolving", "正在读取教材详情", None, None);
    let settings = app
        .state::<AppState>()
        .settings
        .lock()
        .map_err(|error| DownloadFailure::Failed(error.to_string()))?
        .clone();
    let directory = PathBuf::from(&settings.effective_download_directory);
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|error| DownloadFailure::Failed(error.to_string()))?;
    let target = directory.join(output_filename(&resource, &settings.filename_template));
    let part = part_path(&resource, &settings);
    let client = download::client().map_err(DownloadFailure::Failed)?;
    let mut source = download::resolve(&client, &resource.content_id)
        .await
        .map_err(failure_message)?;
    if source.size == 0 {
        source.size = resource.size_bytes;
    }
    let total = (source.size > 0).then_some(source.size);
    let mut credentials = current_credentials(&app, false)
        .await
        .map_err(DownloadFailure::Failed)?
        .ok_or_else(|| DownloadFailure::Failed(LOGIN_REQUIRED.into()))?;
    let mut refreshed = false;
    let size = loop {
        let directive = signal.load(Ordering::Relaxed);
        if directive != DOWNLOAD_RUNNING {
            return Err(DownloadFailure::Interrupted(directive));
        }
        let progress_app = app.clone();
        let progress_task = task_id.clone();
        let mut on_progress = move |received: u64, total: Option<u64>| {
            report_progress(
                &progress_app,
                &progress_task,
                "downloading",
                "正在下载",
                Some(received),
                total,
            );
        };
        let result = download::download(
            &client,
            &source,
            &credentials,
            &part,
            &signal,
            &mut on_progress,
        )
        .await;
        match result {
            Ok(size) => break size,
            Err(DownloadError::Unauthorized(_) | DownloadError::Forbidden(_)) if !refreshed => {
                // The stored token may have been renewed or revoked; re-read it once.
                refreshed = true;
                report_progress(
                    &app,
                    &task_id,
                    "resolving",
                    "正在重新确认登录状态",
                    None,
                    total,
                );
                match current_credentials(&app, true)
                    .await
                    .map_err(DownloadFailure::Failed)?
                {
                    Some(next) => credentials = next,
                    None => return Err(DownloadFailure::Failed(LOGIN_REQUIRED.into())),
                }
            }
            Err(DownloadError::Interrupted(DOWNLOAD_CANCELED)) => {
                let _ = tokio::fs::remove_file(&part).await;
                return Err(DownloadFailure::Interrupted(DOWNLOAD_CANCELED));
            }
            Err(error) => {
                if matches!(error, DownloadError::Unauthorized(_)) {
                    *app.state::<AppState>().credentials.lock().await = None;
                }
                return Err(failure_message(error));
            }
        }
    };
    report_progress(
        &app,
        &task_id,
        "verifying",
        "正在校验文件",
        Some(size),
        total.or(Some(size)),
    );
    let commit_part = part.clone();
    let commit_target = target.clone();
    let expected_size = source.size;
    let size = tauri::async_runtime::spawn_blocking(move || {
        download_file::validate_and_commit(&commit_part, &commit_target, expected_size)
    })
    .await
    .map_err(|error| DownloadFailure::Failed(error.to_string()))?
    .map_err(|error| {
        let _ = fs::remove_file(&part);
        DownloadFailure::Failed(format!("教材文件校验或保存失败：{error}"))
    })?;
    save_library_item(
        &app,
        LibraryItem {
            content_id: resource.content_id.clone(),
            title: resource.title.clone(),
            stage: resource.stage.clone(),
            subject: resource.subject.clone(),
            grade: resource.grade.clone(),
            volume: resource.volume.clone(),
            edition: resource.edition.clone(),
            resource_year: resource.resource_year.clone(),
            file_name: target
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| "教材.pdf".into()),
            path: target.to_string_lossy().into_owned(),
            size,
            completed_at: iso_now(),
            exists: true,
        },
    )
    .await
    .map_err(DownloadFailure::Failed)?;
    Ok((target, size))
}

#[tauri::command]
async fn load_catalog(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<CatalogResponse, String> {
    let cached = fs::read_to_string(&state.catalog_cache_path)
        .ok()
        .and_then(|json| serde_json::from_str::<CatalogResponse>(&json).ok())
        .filter(|response| !response.resources.is_empty());
    if let Some(mut response) = cached {
        response.source = "cache".into();
        response.warning = None;
        mark_downloaded(&mut response.resources, &state.library_path);
        let cache_path = state.catalog_cache_path.clone();
        let library_path = state.library_path.clone();
        tauri::async_runtime::spawn(async move {
            if let Ok(mut resources) = fetch_catalog().await {
                mark_downloaded(&mut resources, &library_path);
                let refreshed = CatalogResponse {
                    resources,
                    source: "official".into(),
                    cached_at: now_string(),
                    warning: None,
                };
                if let Ok(json) = serde_json::to_string(&refreshed) {
                    let _ = fs::write(cache_path, json);
                }
                let _ = app.emit("catalog:updated", refreshed);
            }
        });
        return Ok(response);
    }

    let mut resources = fetch_catalog().await?;
    mark_downloaded(&mut resources, &state.library_path);
    let response = CatalogResponse {
        resources,
        source: "official".into(),
        cached_at: now_string(),
        warning: None,
    };
    if let Ok(json) = serde_json::to_string(&response) {
        let _ = fs::write(&state.catalog_cache_path, json);
    }
    Ok(response)
}

#[tauri::command]
fn get_settings(state: tauri::State<'_, AppState>) -> Result<AppSettings, String> {
    state
        .settings
        .lock()
        .map(|settings| settings.clone())
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn update_settings(
    settings: SettingsPatch,
    state: tauri::State<'_, AppState>,
) -> Result<AppSettings, String> {
    let queue = state.queue.lock().map_err(|error| error.to_string())?;
    if settings.filename_template.is_some()
        && (queue.status == "running" || queue.status == "paused")
    {
        return Err("下载任务进行中，不能修改文件名格式".into());
    }
    let mut saved = state.settings.lock().map_err(|error| error.to_string())?;
    let mut current = saved.clone();
    if let Some(value) = settings.filename_template {
        let value = value.trim();
        current.filename_template = if value.is_empty() {
            default_settings(current.default_download_directory.clone()).filename_template
        } else {
            value.chars().take(240).collect()
        };
    }
    if let Some(value) = settings.startup_filter_mode {
        if !matches!(value.as_str(), "defaults" | "last") {
            return Err("无效的启动筛选模式".into());
        }
        current.startup_filter_mode = value;
    }
    if let Some(value) = settings.default_filters {
        current.default_filters = value;
    }
    if let Some(value) = settings.last_filters {
        current.last_filters = value;
    }
    if let Some(value) = settings.default_skip_downloaded {
        current.default_skip_downloaded = value;
    }
    if let Some(value) = settings.last_skip_downloaded {
        current.last_skip_downloaded = value;
    }
    if let Some(value) = settings.default_view {
        if !matches!(value.as_str(), "catalog" | "tasks" | "library" | "settings") {
            return Err("无效的默认页面".into());
        }
        current.default_view = value;
    }
    if let Some(value) = settings.download_notifications {
        current.download_notifications = value;
    }
    fs::write(
        &state.settings_path,
        serde_json::to_string_pretty(&current).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    *saved = current.clone();
    Ok(current)
}

#[tauri::command]
async fn session_status(app: tauri::AppHandle) -> Result<SessionStatus, String> {
    let credentials = current_credentials(&app, false).await?;
    Ok(status_from(credentials.as_ref(), false))
}

#[tauri::command]
async fn open_login(app: tauri::AppHandle) -> Result<SessionStatus, String> {
    if let Some(window) = app.get_webview_window(LOGIN_WINDOW) {
        window.set_focus().map_err(|error| error.to_string())?;
    } else {
        WebviewWindowBuilder::new(
            &app,
            LOGIN_WINDOW,
            WebviewUrl::External(PLATFORM_HOME.parse().map_err(|error| format!("{error}"))?),
        )
        .title("登录国家智慧教育平台 - 轻量版")
        .inner_size(1080.0, 760.0)
        .min_inner_size(820.0, 600.0)
        .on_navigation(is_platform_url)
        .build()
        .map_err(|error| error.to_string())?;
    }
    let mut found: Option<Credentials> = None;
    let mut stable_since = Instant::now();
    let mut auto_closed = false;
    while let Some(window) = app.get_webview_window(LOGIN_WINDOW) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let current = read_token_probe(&window)
            .await
            .as_ref()
            .and_then(credentials_from);
        if current != found {
            found = current;
            stable_since = Instant::now();
        }
        // Close only once a usable, unexpired token has settled for a moment.
        if found.is_some() && stable_since.elapsed() >= Duration::from_secs(2) {
            auto_closed = true;
            let _ = window.close();
            break;
        }
    }
    let credentials = match found {
        Some(credentials) => Some(credentials),
        None => probe_platform_token(&app).await?,
    };
    *app.state::<AppState>().credentials.lock().await = credentials.clone();
    Ok(status_from(credentials.as_ref(), auto_closed))
}

#[tauri::command]
async fn clear_session(app: tauri::AppHandle) -> Result<SessionStatus, String> {
    {
        let state = app.state::<AppState>();
        let queue = state.queue.lock().map_err(|error| error.to_string())?;
        if queue.status == "running" || queue.status == "paused" {
            return Err("请先取消下载任务，再清除登录状态".into());
        }
        ensure_worker_stopped(&state)?;
    }
    *app.state::<AppState>().credentials.lock().await = None;
    app.get_webview_window(LOGIN_WINDOW)
        .or_else(|| app.get_webview_window("main"))
        .ok_or_else(|| "未找到可用的应用窗口".to_string())?
        .clear_all_browsing_data()
        .map_err(|error| error.to_string())?;
    Ok(status_from(None, false))
}
#[tauri::command]
fn download_state(state: tauri::State<'_, AppState>) -> Result<QueueState, String> {
    state
        .queue
        .lock()
        .map(|queue| queue.clone())
        .map_err(|error| error.to_string())
}

fn ensure_queue_worker(app: tauri::AppHandle) {
    let should_start = {
        let state = app.state::<AppState>();
        let Ok(mut runtime) = state.queue_runtime.lock() else {
            return;
        };
        if runtime.worker_active {
            false
        } else {
            runtime.worker_active = true;
            true
        }
    };
    if !should_start {
        return;
    }
    tauri::async_runtime::spawn(async move {
        run_queue_worker(app.clone()).await;
        {
            let state = app.state::<AppState>();
            if let Ok(mut runtime) = state.queue_runtime.lock() {
                runtime.worker_active = false;
                runtime.active_signal = None;
            };
        }
        let restart = app
            .state::<AppState>()
            .queue
            .lock()
            .map(|queue| {
                queue.status == "running" && queue.tasks.iter().any(|task| task.status == "queued")
            })
            .unwrap_or(false);
        if restart {
            ensure_queue_worker(app);
        }
    });
}

async fn run_queue_worker(app: tauri::AppHandle) {
    loop {
        let (next, completed_batch) = {
            let state = app.state::<AppState>();
            let Ok(mut queue) = state.queue.lock() else {
                return;
            };
            if queue.status != "running" {
                (None, false)
            } else if let Some(index) = queue.tasks.iter().position(|task| task.status == "queued")
            {
                let task = &mut queue.tasks[index];
                task.status = "running".into();
                task.phase = Some("resolving".into());
                task.message = Some("正在准备教材详情".into());
                task.error = None;
                task.started_at = Some(iso_now());
                task.completed_at = None;
                task.updated_at = Some(iso_now());
                let signal = Arc::new(AtomicU8::new(DOWNLOAD_RUNNING));
                if let Ok(mut runtime) = state.queue_runtime.lock() {
                    runtime.active_signal = Some(signal.clone());
                }
                (
                    Some((task.id.clone(), task.resource.clone(), signal)),
                    false,
                )
            } else {
                queue.status = "complete".into();
                (None, true)
            }
        };
        if completed_batch {
            persist_queue(&app);
            emit_queue(&app);
            return;
        }
        let Some((task_id, resource, signal)) = next else {
            return;
        };
        persist_queue(&app);
        emit_queue(&app);

        let result = download_single(app.clone(), resource, task_id.clone(), signal).await;
        if let Ok(mut runtime) = app.state::<AppState>().queue_runtime.lock() {
            runtime.active_signal = None;
        }
        {
            let state = app.state::<AppState>();
            let Ok(mut queue) = state.queue.lock() else {
                return;
            };
            let queue_status = queue.status.clone();
            let Some(task) = queue.tasks.iter_mut().find(|task| task.id == task_id) else {
                continue;
            };
            match result {
                Ok((_path, size)) if queue_status != "canceled" => {
                    task.status = "complete".into();
                    task.phase = Some("complete".into());
                    task.message = Some("下载完成".into());
                    task.received_bytes = Some(size);
                    task.total_bytes = Some(size);
                    task.error = None;
                    task.completed_at = Some(iso_now());
                }
                Ok(_) | Err(DownloadFailure::Interrupted(DOWNLOAD_CANCELED)) => {
                    task.status = "canceled".into();
                    task.phase = Some("canceled".into());
                    task.message = Some("已取消".into());
                    task.error = None;
                    task.completed_at = Some(iso_now());
                }
                Err(DownloadFailure::Interrupted(_)) => {
                    if queue_status == "running" {
                        task.status = "queued".into();
                        task.phase = Some("queued".into());
                        task.message = Some("等待继续下载".into());
                    } else {
                        task.status = "paused".into();
                        task.phase = Some("paused".into());
                        task.message = Some("已暂停，可继续下载".into());
                    }
                }
                Err(DownloadFailure::Failed(error)) => {
                    if queue_status == "paused" {
                        task.status = "paused".into();
                        task.phase = Some("paused".into());
                        task.message = Some("已暂停，可继续下载".into());
                    } else if queue_status == "canceled" {
                        task.status = "canceled".into();
                        task.phase = Some("canceled".into());
                        task.message = Some("已取消".into());
                    } else {
                        task.status = "error".into();
                        task.phase = Some("error".into());
                        task.message = Some(error.clone());
                        task.error = Some(error);
                        task.completed_at = Some(iso_now());
                    }
                }
            }
            task.updated_at = Some(iso_now());
        }
        persist_queue(&app);
        emit_queue(&app);
    }
}

#[tauri::command]
async fn start_download(
    resources: Vec<TextbookResource>,
    app: tauri::AppHandle,
) -> Result<QueueState, String> {
    if resources.is_empty() {
        return Err("请至少选择一本教材".into());
    }
    if !session_status(app.clone()).await?.has_saved_session {
        return Err("尚未检测到平台登录档案，请先登录".into());
    }
    let created_at = iso_now();
    let state = app.state::<AppState>();
    let mut queue = state.queue.lock().map_err(|error| error.to_string())?;
    ensure_worker_stopped(&state)?;
    if queue.status == "running" || queue.status == "paused" {
        return Err("已有正在进行的下载任务，请先暂停、取消或等待其完成".into());
    }
    archive_current(&mut queue);
    let history = std::mem::take(&mut queue.history);
    let batch_stamp = attempt_id();
    *queue = QueueState {
        batch_id: Some(format!("lite-batch-{batch_stamp}")),
        status: "running".into(),
        created_at: Some(created_at.clone()),
        tasks: resources
            .into_iter()
            .enumerate()
            .map(|(index, resource)| QueueTask {
                id: format!("lite-task-{batch_stamp}-{index}"),
                content_id: resource.content_id.clone(),
                title: resource.title.clone(),
                resource_year: resource.resource_year.clone(),
                size_bytes: resource.size_bytes,
                resource,
                status: "queued".into(),
                error: None,
                phase: Some("queued".into()),
                message: Some("等待下载".into()),
                received_bytes: None,
                total_bytes: None,
                updated_at: Some(created_at.clone()),
                started_at: None,
                completed_at: None,
            })
            .collect(),
        history,
    };
    let snapshot = queue.clone();
    drop(queue);
    persist_queue(&app);
    let _ = app.emit("download:queue", snapshot.clone());
    ensure_queue_worker(app);
    Ok(snapshot)
}
#[tauri::command]
fn pause_download(app: tauri::AppHandle) -> Result<QueueState, String> {
    let state = app.state::<AppState>();
    let snapshot = {
        let mut queue = state.queue.lock().map_err(|error| error.to_string())?;
        if queue.status != "running" {
            return Ok(queue.clone());
        }
        queue.status = "paused".into();
        for task in &mut queue.tasks {
            if task.status == "queued" || task.status == "running" {
                task.status = "paused".into();
                task.phase = Some("paused".into());
                task.message = Some("已暂停".into());
                task.updated_at = Some(iso_now());
            }
        }
        queue.clone()
    };
    if let Ok(runtime) = state.queue_runtime.lock() {
        if let Some(signal) = &runtime.active_signal {
            signal.store(DOWNLOAD_PAUSED, Ordering::Relaxed);
        }
    }
    persist_queue(&app);
    let _ = app.emit("download:queue", snapshot.clone());
    Ok(snapshot)
}
#[tauri::command]
fn resume_download(app: tauri::AppHandle) -> Result<QueueState, String> {
    let snapshot = {
        let state = app.state::<AppState>();
        let mut queue = state.queue.lock().map_err(|error| error.to_string())?;
        if queue.status != "paused" {
            return Ok(queue.clone());
        }
        queue.status = "running".into();
        for task in &mut queue.tasks {
            if task.status == "paused" {
                task.status = "queued".into();
                task.phase = Some("queued".into());
                task.message = Some("等待继续下载".into());
                task.updated_at = Some(iso_now());
            }
        }
        queue.clone()
    };
    persist_queue(&app);
    let _ = app.emit("download:queue", snapshot.clone());
    ensure_queue_worker(app);
    Ok(snapshot)
}
#[tauri::command]
async fn cancel_download(app: tauri::AppHandle) -> Result<QueueState, String> {
    let state = app.state::<AppState>();
    let (snapshot, resources, settings) = {
        let mut queue = state.queue.lock().map_err(|error| error.to_string())?;
        if queue.status != "running" && queue.status != "paused" {
            return Ok(queue.clone());
        }
        queue.status = "canceled".into();
        let resources = queue
            .tasks
            .iter_mut()
            .filter_map(|task| {
                if task.status == "queued" || task.status == "paused" || task.status == "running" {
                    task.status = "canceled".into();
                    task.phase = Some("canceled".into());
                    task.message = Some("已取消".into());
                    task.completed_at = Some(iso_now());
                    task.updated_at = Some(iso_now());
                    Some(task.resource.clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        let settings = state
            .settings
            .lock()
            .map_err(|error| error.to_string())?
            .clone();
        (queue.clone(), resources, settings)
    };
    if let Ok(runtime) = state.queue_runtime.lock() {
        if let Some(signal) = &runtime.active_signal {
            signal.store(DOWNLOAD_CANCELED, Ordering::Relaxed);
        }
    }
    for resource in resources {
        let _ = tokio::fs::remove_file(part_path(&resource, &settings)).await;
    }
    persist_queue(&app);
    let _ = app.emit("download:queue", snapshot.clone());
    Ok(snapshot)
}
#[tauri::command]
fn retry_task(task_id: String, app: tauri::AppHandle) -> Result<QueueState, String> {
    let snapshot = {
        let state = app.state::<AppState>();
        let mut queue = state.queue.lock().map_err(|error| error.to_string())?;
        ensure_worker_stopped(&state)?;
        if queue.status == "running" || queue.status == "paused" {
            return Err("当前批次正在运行，无法重试".into());
        }
        let Some(task) = queue.tasks.iter_mut().find(|task| task.id == task_id) else {
            return Ok(queue.clone());
        };
        if task.status != "error" && task.status != "canceled" {
            return Ok(queue.clone());
        }
        task.status = "queued".into();
        task.phase = Some("queued".into());
        task.message = Some("等待重试".into());
        task.error = None;
        task.completed_at = None;
        task.updated_at = Some(iso_now());
        queue.status = "running".into();
        queue.clone()
    };
    persist_queue(&app);
    let _ = app.emit("download:queue", snapshot.clone());
    ensure_queue_worker(app);
    Ok(snapshot)
}
#[tauri::command]
fn retry_all_tasks(app: tauri::AppHandle) -> Result<QueueState, String> {
    let snapshot = {
        let state = app.state::<AppState>();
        let mut queue = state.queue.lock().map_err(|error| error.to_string())?;
        ensure_worker_stopped(&state)?;
        if queue.status == "running" || queue.status == "paused" {
            return Err("当前批次正在运行，无法重试".into());
        }
        let mut changed = false;
        for task in &mut queue.tasks {
            if task.status == "error" || task.status == "canceled" || task.status == "paused" {
                task.status = "queued".into();
                task.phase = Some("queued".into());
                task.message = Some("等待重试".into());
                task.error = None;
                task.completed_at = None;
                task.updated_at = Some(iso_now());
                changed = true;
            }
        }
        if !changed {
            return Ok(queue.clone());
        }
        queue.status = "running".into();
        queue.clone()
    };
    persist_queue(&app);
    let _ = app.emit("download:queue", snapshot.clone());
    ensure_queue_worker(app);
    Ok(snapshot)
}
#[tauri::command]
fn clear_finished_tasks(app: tauri::AppHandle) -> Result<QueueState, String> {
    let state = app.state::<AppState>();
    let mut queue = state.queue.lock().map_err(|error| error.to_string())?;
    ensure_worker_stopped(&state)?;
    if queue.status == "complete" || queue.status == "canceled" {
        queue.tasks.retain(|task| {
            task.status != "complete" && task.status != "error" && task.status != "canceled"
        });
        if queue.tasks.is_empty() {
            let history = std::mem::take(&mut queue.history);
            *queue = idle_queue();
            queue.history = history;
        }
    }
    let snapshot = queue.clone();
    drop(queue);
    persist_queue(&app);
    let _ = app.emit("download:queue", snapshot.clone());
    Ok(snapshot)
}
#[tauri::command]
fn clear_download_history(app: tauri::AppHandle) -> Result<QueueState, String> {
    let state = app.state::<AppState>();
    let mut queue = state.queue.lock().map_err(|error| error.to_string())?;
    queue.history.clear();
    let snapshot = queue.clone();
    drop(queue);
    persist_queue(&app);
    let _ = app.emit("download:queue", snapshot.clone());
    Ok(snapshot)
}
#[tauri::command]
async fn clear_all_task_records(app: tauri::AppHandle) -> Result<QueueState, String> {
    let state = app.state::<AppState>();
    let (resources, settings) = {
        let mut queue = state.queue.lock().map_err(|error| error.to_string())?;
        ensure_worker_stopped(&state)?;
        if queue.status == "running" || queue.status == "paused" {
            return Err("下载任务进行中，无法清除任务记录".into());
        }
        let resources = queue
            .tasks
            .iter()
            .map(|task| task.resource.clone())
            .collect::<Vec<_>>();
        let settings = state
            .settings
            .lock()
            .map_err(|error| error.to_string())?
            .clone();
        *queue = idle_queue();
        (resources, settings)
    };
    for resource in resources {
        let _ = tokio::fs::remove_file(part_path(&resource, &settings)).await;
    }
    persist_queue(&app);
    Ok(emit_queue(&app))
}
#[tauri::command]
fn list_library(state: tauri::State<'_, AppState>) -> Vec<LibraryItem> {
    let mut items: Vec<LibraryItem> = fs::read_to_string(&state.library_path)
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    for item in &mut items {
        item.exists = PathBuf::from(&item.path).is_file();
    }
    items
}
fn save_download_directory(state: &AppState, directory: String) -> Result<AppSettings, String> {
    let queue = state.queue.lock().map_err(|error| error.to_string())?;
    if queue.status == "running" || queue.status == "paused" {
        return Err("下载任务进行中，不能修改下载目录".into());
    }
    ensure_worker_stopped(state)?;
    let mut saved = state.settings.lock().map_err(|error| error.to_string())?;
    let mut current = saved.clone();
    current.download_directory = directory;
    current.effective_download_directory = if current.download_directory.is_empty() {
        current.default_download_directory.clone()
    } else {
        current.download_directory.clone()
    };
    fs::create_dir_all(&current.effective_download_directory).map_err(|error| error.to_string())?;
    fs::write(
        &state.settings_path,
        serde_json::to_vec_pretty(&current).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    *saved = current.clone();
    Ok(current)
}

#[tauri::command]
async fn choose_download_directory(app: tauri::AppHandle) -> Result<AppSettings, String> {
    use tauri_plugin_dialog::DialogExt;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_folder(move |folder| {
        let _ = sender.send(folder);
    });
    let folder = receiver.await.map_err(|error| error.to_string())?;
    let state = app.state::<AppState>();
    match folder {
        Some(folder) => save_download_directory(
            &state,
            folder
                .into_path()
                .map_err(|error| error.to_string())?
                .to_string_lossy()
                .into_owned(),
        ),
        None => get_settings(state),
    }
}

#[tauri::command]
fn reset_download_directory(state: tauri::State<'_, AppState>) -> Result<AppSettings, String> {
    save_download_directory(&state, String::new())
}

#[tauri::command]
fn open_download_directory(app: tauri::AppHandle) -> Result<String, String> {
    use tauri_plugin_opener::OpenerExt;
    let settings = get_settings(app.state::<AppState>())?;
    fs::create_dir_all(&settings.effective_download_directory)
        .map_err(|error| error.to_string())?;
    app.opener()
        .open_path(&settings.effective_download_directory, None::<&str>)
        .map_err(|error| error.to_string())?;
    Ok(String::new())
}

fn library_file(state: &AppState, file_path: &str) -> Result<PathBuf, String> {
    let items: Vec<LibraryItem> = serde_json::from_str(
        &fs::read_to_string(&state.library_path).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    if !items.iter().any(|item| item.path == file_path) {
        return Err("文件不在本地教材库中".into());
    }
    let path = PathBuf::from(file_path);
    if !path.is_file() {
        return Err("教材文件已不存在，请刷新教材库".into());
    }
    Ok(path)
}

#[tauri::command]
fn open_library_file(file_path: String, app: tauri::AppHandle) -> Result<String, String> {
    use tauri_plugin_opener::OpenerExt;
    let path = library_file(&app.state::<AppState>(), &file_path)?;
    app.opener()
        .open_path(path.to_string_lossy(), None::<&str>)
        .map_err(|error| error.to_string())?;
    Ok(String::new())
}

#[tauri::command]
fn show_library_in_folder(file_path: String, app: tauri::AppHandle) -> Result<Value, String> {
    use tauri_plugin_opener::OpenerExt;
    let path = library_file(&app.state::<AppState>(), &file_path)?;
    app.opener()
        .reveal_item_in_dir(path)
        .map_err(|error| error.to_string())?;
    Ok(serde_json::json!({"ok": true}))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            if cfg!(debug_assertions) {
                app.handle().plugin(
                    tauri_plugin_log::Builder::default()
                        .level(log::LevelFilter::Info)
                        .build(),
                )?;
            }
            let data_dir = app.path().app_data_dir()?;
            fs::create_dir_all(&data_dir)?;
            let default_download = app
                .path()
                .download_dir()?
                .join("SmartEdu Textbook Library Lite");
            let settings_path = data_dir.join("settings.json");
            let queue_path = data_dir.join("queue.json");
            let mut settings: AppSettings = fs::read_to_string(&settings_path)
                .ok()
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_else(|| {
                    default_settings(default_download.to_string_lossy().into_owned())
                });
            settings.default_download_directory = default_download.to_string_lossy().into_owned();
            settings.effective_download_directory = if settings.download_directory.is_empty() {
                settings.default_download_directory.clone()
            } else {
                settings.download_directory.clone()
            };
            let mut queue = fs::read_to_string(&queue_path)
                .ok()
                .and_then(|json| serde_json::from_str::<QueueState>(&json).ok())
                .unwrap_or_else(idle_queue);
            if queue.status == "running" {
                queue.status = "paused".into();
                for task in &mut queue.tasks {
                    if task.status == "running" || task.status == "queued" {
                        task.status = "paused".into();
                        task.phase = Some("paused".into());
                        task.message = Some("上次运行被中断，可继续下载".into());
                    }
                }
            }
            app.manage(AppState {
                settings: Mutex::new(settings),
                queue: Mutex::new(queue),
                queue_runtime: Mutex::new(QueueRuntime::default()),
                credentials: tokio::sync::Mutex::new(None),
                settings_path,
                catalog_cache_path: data_dir.join("catalog-cache.json"),
                library_path: data_dir.join("library.json"),
                queue_path,
            });
            #[cfg(windows)]
            if let Err(error) = cli::listen(app.handle().clone()) {
                if error.kind() == std::io::ErrorKind::PermissionDenied {
                    app.handle().exit(0);
                } else {
                    log::error!("Could not start the local CLI interface: {error}");
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            load_catalog,
            get_settings,
            update_settings,
            session_status,
            open_login,
            clear_session,
            download_state,
            start_download,
            pause_download,
            resume_download,
            cancel_download,
            retry_task,
            retry_all_tasks,
            clear_finished_tasks,
            clear_download_history,
            clear_all_task_records,
            list_library,
            choose_download_directory,
            reset_download_directory,
            open_download_directory,
            open_library_file,
            show_library_in_folder,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Tauri application");
}

#[cfg(test)]
mod tests {
    use super::{is_platform_url, output_filename, TextbookResource};

    fn resource() -> TextbookResource {
        TextbookResource {
            content_id: "abcdefgh-1234-5678-90ab-cdef01234567".into(),
            title: "数学/教材".into(),
            stage: "高中".into(),
            subject: "数学".into(),
            grade: "高中年级".into(),
            volume: "必修 第一册".into(),
            edition: "人教版（B版）".into(),
            resource_year: "2026年度".into(),
            online_time: String::new(),
            update_time: String::new(),
            size_bytes: 100,
            local_state: "not-downloaded".into(),
        }
    }

    #[test]
    fn login_window_stays_on_https_platform_hosts() {
        let allowed = |url: &str| is_platform_url(&url.parse().unwrap());
        assert!(allowed("https://basic.smartedu.cn/"));
        assert!(allowed("https://sso.basic.smartedu.cn/login"));
        assert!(allowed("https://s-file-2.ykt.cbern.com.cn/x.json"));
        assert!(!allowed("http://basic.smartedu.cn/"));
        assert!(!allowed("https://smartedu.cn.example.com/"));
    }

    #[test]
    fn renders_safe_unique_pdf_filename() {
        assert_eq!(
            output_filename(&resource(), "{教材名称}_{年度}"),
            "数学_教材_2026年度_abcdefgh.pdf"
        );
        assert_eq!(
            output_filename(&resource(), "{学科}_{短ID}.pdf"),
            "数学_abcdefgh.pdf"
        );
    }
    struct TestDirectory(std::path::PathBuf);
    impl TestDirectory {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("lite-regression-{}", super::attempt_id()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn state(&self) -> super::AppState {
            super::AppState {
                settings: std::sync::Mutex::new(super::default_settings(
                    self.0.join("default").to_string_lossy().into_owned(),
                )),
                queue: std::sync::Mutex::new(super::idle_queue()),
                queue_runtime: std::sync::Mutex::new(super::QueueRuntime::default()),
                credentials: tokio::sync::Mutex::new(None),
                settings_path: self.0.join("settings.json"),
                catalog_cache_path: self.0.join("catalog.json"),
                library_path: self.0.join("library.json"),
                queue_path: self.0.join("queue.json"),
            }
        }
    }
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cached_downloaded_flag_is_cleared_when_library_file_is_gone() {
        let dir = TestDirectory::new();
        let mut book = resource();
        book.local_state = "downloaded".into();
        let mut books = vec![book];
        super::mark_downloaded(&mut books, &dir.0.join("missing-library.json"));
        assert_eq!(books[0].local_state, "not-downloaded");
    }

    #[test]
    fn directory_selection_and_reset_persist_and_respect_active_worker() {
        let dir = TestDirectory::new();
        let state = dir.state();
        let custom = dir.0.join("custom").to_string_lossy().into_owned();
        let saved = super::save_download_directory(&state, custom.clone()).unwrap();
        assert_eq!(saved.effective_download_directory, custom);
        assert!(std::path::Path::new(&custom).is_dir());
        let persisted: super::AppSettings =
            serde_json::from_str(&std::fs::read_to_string(&state.settings_path).unwrap()).unwrap();
        assert_eq!(persisted.download_directory, custom);
        state.queue.lock().unwrap().status = "paused".into();
        assert!(super::save_download_directory(&state, String::new()).is_err());
        state.queue.lock().unwrap().status = "canceled".into();
        state.queue_runtime.lock().unwrap().worker_active = true;
        assert!(super::save_download_directory(&state, String::new()).is_err());
        assert!(super::ensure_worker_stopped(&state).is_err());
        state.queue_runtime.lock().unwrap().worker_active = false;
        let reset = super::save_download_directory(&state, String::new()).unwrap();
        assert!(reset.download_directory.is_empty());
        assert_eq!(
            reset.effective_download_directory,
            reset.default_download_directory
        );
    }
}
