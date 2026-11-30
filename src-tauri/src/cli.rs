use crate::{download_state, list_library, load_catalog, session_status, start_download};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{ffi::c_void, io, mem::size_of, ptr, time::Duration};
use tauri::Manager;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    time::timeout,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        },
        GetTokenInformation, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

const MAX_REQUEST_BYTES: u64 = 4096;
const SEARCH_LIMIT: usize = 25;

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Version,
    Search { terms: Vec<String> },
    Session,
    QueueAdd { ids: Vec<String> },
    Task { id: String },
}

fn user_sid() -> io::Result<String> {
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut size = 0;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut size);
        let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        let success = GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        );
        let error = io::Error::last_os_error();
        CloseHandle(token);
        if success == 0 {
            return Err(error);
        }
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut sid = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid) == 0 {
            return Err(io::Error::last_os_error());
        }
        let length = (0..).find(|offset| *sid.add(*offset) == 0).unwrap();
        let result = String::from_utf16_lossy(std::slice::from_raw_parts(sid, length));
        LocalFree(sid.cast());
        Ok(result)
    }
}

fn create_pipe(sid: &str, first: bool) -> io::Result<NamedPipeServer> {
    let name = format!(r"\\.\pipe\smartedu-library-lite-v1-{sid}");
    let sddl: Vec<_> = format!("D:P(A;;GA;;;{sid})\0").encode_utf16().collect();
    unsafe {
        let mut descriptor = ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let result = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                name,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
            );
        LocalFree(descriptor);
        result
    }
}

pub(super) fn listen(app: tauri::AppHandle) -> io::Result<()> {
    let sid = user_sid()?;
    let runtime = tauri::async_runtime::handle();
    let _runtime_guard = runtime.inner().enter();
    let mut server = create_pipe(&sid, true)?;
    tauri::async_runtime::spawn(async move {
        loop {
            if let Err(error) = server.connect().await {
                log::error!("Could not accept a local CLI connection: {error}");
                return;
            }
            let connected = server;
            server = match create_pipe(&sid, false) {
                Ok(next) => next,
                Err(error) => {
                    log::error!("Could not create the next local CLI listener: {error}");
                    return;
                }
            };
            let _ = serve(connected, &app).await;
        }
    });
    Ok(())
}

async fn serve(pipe: NamedPipeServer, app: &tauri::AppHandle) -> io::Result<()> {
    let mut pipe = BufReader::new(pipe);
    let mut input = Vec::new();
    timeout(
        Duration::from_secs(3),
        (&mut pipe)
            .take(MAX_REQUEST_BYTES)
            .read_until(b'\n', &mut input),
    )
    .await??;
    let result = if input.last() == Some(&b'\n') {
        match serde_json::from_slice(&input) {
            Ok(request) => handle_request(app, request).await,
            Err(_) => Err("CLI 请求格式无效".into()),
        }
    } else {
        Err("CLI 请求过长或不完整".into())
    };
    let reply = match result {
        Ok(data) => json!({ "ok": true, "data": data }),
        Err(error) => json!({ "ok": false, "error": error }),
    };
    let mut bytes = serde_json::to_vec(&reply)?;
    bytes.push(b'\n');
    timeout(Duration::from_secs(3), pipe.get_mut().write_all(&bytes)).await??;
    let _ = timeout(Duration::from_secs(3), pipe.read_u8()).await;
    Ok(())
}

async fn handle_request(app: &tauri::AppHandle, request: Request) -> Result<Value, String> {
    match request {
        Request::Version => Ok(json!({ "protocol": 1, "liteVersion": env!("CARGO_PKG_VERSION") })),
        Request::Search { terms } => {
            let terms: Vec<_> = terms
                .iter()
                .flat_map(|term| term.split_whitespace())
                .map(str::to_lowercase)
                .collect();
            if terms.is_empty() || terms.len() > 12 {
                return Err("请输入 1 至 12 个查询词".into());
            }
            let catalog = load_catalog(app.clone(), app.state())
                .await
                .map_err(|_| "暂时无法加载官方教材目录")?;
            let mut matches: Vec<_> = catalog
                .resources
                .into_iter()
                .filter(|book| {
                    let text = format!(
                        "{} {} {} {} {} {} {} {}",
                        book.title,
                        book.stage,
                        book.subject,
                        book.grade,
                        book.volume,
                        book.edition,
                        book.resource_year,
                        book.content_id
                    )
                    .to_lowercase();
                    terms.iter().all(|term| text.contains(term))
                })
                .collect();
            let total = matches.len();
            matches.truncate(SEARCH_LIMIT);
            Ok(json!({ "total": total, "resources": matches, "source": catalog.source }))
        }
        Request::Session => Ok(json!(session_status(app.clone()).await?)),
        Request::QueueAdd { ids } => {
            if ids.is_empty() || ids.len() > 20 {
                return Err("每批请选择 1 至 20 本教材".into());
            }
            let catalog = load_catalog(app.clone(), app.state())
                .await
                .map_err(|_| "暂时无法加载官方教材目录")?;
            let mut selected = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for id in ids {
                if !seen.insert(id.clone()) {
                    continue;
                }
                let book = catalog
                    .resources
                    .iter()
                    .find(|book| book.content_id == id)
                    .ok_or("未找到指定教材，请使用查询结果中的完整 contentId")?;
                if book.local_state == "downloaded" {
                    return Err("所选教材已下载，可在 Lite 本地资料中打开".into());
                }
                selected.push(book.clone());
            }
            let queue = start_download(selected, app.clone()).await?;
            Ok(json!({ "batchId": queue.batch_id, "tasks": queue.tasks }))
        }
        Request::Task { id } => {
            let queue = download_state(app.state())?;
            let task = queue
                .tasks
                .into_iter()
                .find(|task| task.id == id)
                .or_else(|| {
                    queue
                        .history
                        .iter()
                        .filter_map(|batch| batch["tasks"].as_array())
                        .flatten()
                        .find(|task| task["id"].as_str() == Some(id.as_str()))
                        .and_then(|task| serde_json::from_value(task.clone()).ok())
                })
                .ok_or("未找到指定下载任务")?;
            let file = (task.status == "complete")
                .then(|| {
                    list_library(app.state())
                        .into_iter()
                        .find(|item| item.content_id == task.content_id && item.exists)
                })
                .flatten();
            Ok(json!({ "task": task, "path": file.map(|item| item.path) }))
        }
    }
}
