use crate::download_file;
use crate::signing::{self, Credentials};
use futures_util::StreamExt;
use reqwest::{header, StatusCode, Url};
use serde_json::Value;
use std::{
    path::Path,
    sync::atomic::{AtomicU8, Ordering},
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;

const DETAIL_HOSTS: [&str; 2] = [
    "https://s-file-1.ykt.cbern.com.cn",
    "https://s-file-2.ykt.cbern.com.cn",
];
const CDN_HOSTS: [&str; 3] = [
    "r1-ndr-private.ykt.cbern.com.cn",
    "r2-ndr-private.ykt.cbern.com.cn",
    "r3-ndr-private.ykt.cbern.com.cn",
];
const CS_PATH_PREFIX: &str = "cs_path:${ref-path}";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
const MAX_REDIRECTS: usize = 5;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

type Progress<'a> = &'a mut (dyn FnMut(u64, Option<u64>) + Send);

#[derive(Debug)]
pub enum DownloadError {
    Interrupted(u8),
    // 401, or an HTML page where a PDF was expected. Usually an expired or rejected token.
    Unauthorized(String),
    Forbidden(String),
    // Host-level problem; the next CDN host may still work and the .part file stays resumable.
    Network(String),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct PdfSource {
    pub urls: Vec<Url>,
    pub size: u64,
}

pub fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|error| error.without_url().to_string())
}

pub fn is_platform_host(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some_and(|host| {
            let host = host.to_ascii_lowercase();
            host.ends_with(".ykt.cbern.com.cn") || host.ends_with(".smartedu.cn")
        })
}

fn host_of(url: &Url) -> String {
    url.host_str().unwrap_or("未知主机").to_string()
}

fn describe_error(error: reqwest::Error) -> String {
    let host = error.url().map(host_of).unwrap_or_else(|| "平台".into());
    let kind = if error.is_timeout() {
        "连接超时"
    } else if error.is_connect() {
        "无法连接"
    } else if error.is_body() || error.is_decode() {
        "传输中断"
    } else {
        "网络错误"
    };
    format!("{host} {kind}")
}

fn valid_content_id(content_id: &str) -> bool {
    !content_id.is_empty()
        && content_id.len() <= 64
        && content_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

pub fn select_pdf_source(detail: &Value) -> Option<PdfSource> {
    let items = detail.get("ti_items")?.as_array()?;
    let is_pdf_source = |item: &&Value| {
        item["ti_format"]
            .as_str()
            .is_some_and(|format| format.eq_ignore_ascii_case("pdf"))
            && item["ti_file_flag"].as_str() == Some("source")
    };
    let item = items
        .iter()
        .filter(is_pdf_source)
        .find(|item| item["ti_is_source_file"].as_bool() == Some(true))
        .or_else(|| items.iter().find(is_pdf_source))?;
    let mut urls: Vec<Url> = Vec::new();
    let mut push = |candidate: Option<Url>| {
        if let Some(url) = candidate.filter(is_platform_host) {
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    };
    for storage in item["ti_storages"].as_array().into_iter().flatten() {
        push(storage.as_str().and_then(|value| Url::parse(value).ok()));
    }
    if let Some(path) = item["ti_storage"]
        .as_str()
        .and_then(|value| value.strip_prefix(CS_PATH_PREFIX))
    {
        for host in CDN_HOSTS {
            push(Url::parse(&format!("https://{host}{path}")).ok());
        }
    }
    if urls.is_empty() {
        return None;
    }
    Some(PdfSource {
        urls,
        size: number(&item["ti_size"]).unwrap_or_default(),
    })
}

pub async fn resolve(
    client: &reqwest::Client,
    content_id: &str,
) -> Result<PdfSource, DownloadError> {
    if !valid_content_id(content_id) {
        return Err(DownloadError::Failed("教材 ID 格式异常".into()));
    }
    let mut last_error = String::new();
    for host in DETAIL_HOSTS {
        let url = format!("{host}/zxx/ndrv2/resources/tch_material/details/{content_id}.json");
        let response = match client
            .get(&url)
            .timeout(Duration::from_secs(30))
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                last_error = describe_error(error);
                continue;
            }
        };
        if !response.status().is_success() {
            last_error = format!(
                "{} HTTP {}",
                host_of(response.url()),
                response.status().as_u16()
            );
            continue;
        }
        match response.json::<Value>().await {
            Ok(detail) => {
                return select_pdf_source(&detail).ok_or_else(|| {
                    DownloadError::Failed("教材详情中没有可下载的 PDF 源文件".into())
                })
            }
            Err(error) => last_error = describe_error(error),
        }
    }
    Err(DownloadError::Network(format!(
        "无法获取教材详情：{last_error}"
    )))
}

async fn send_signed(
    client: &reqwest::Client,
    mut url: Url,
    credentials: &Credentials,
    offset: u64,
) -> Result<reqwest::Response, DownloadError> {
    for _ in 0..=MAX_REDIRECTS {
        let mut request = client
            .get(url.clone())
            .header(header::ACCEPT, "application/pdf,*/*")
            .header(header::ORIGIN, "https://basic.smartedu.cn")
            .header(header::REFERER, "https://basic.smartedu.cn/");
        // Sign every hop for its own URL; credentials never leave platform hosts.
        if is_platform_host(&url) {
            request = request
                .header("X-Nd-Auth", signing::auth_header(credentials, &url))
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", credentials.access_token),
                );
        }
        if offset > 0 {
            request = request.header(header::RANGE, format!("bytes={offset}-"));
        }
        let response = request
            .send()
            .await
            .map_err(|error| DownloadError::Network(describe_error(error)))?;
        if !response.status().is_redirection() {
            return Ok(response);
        }
        let next = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|location| url.join(location).ok())
            .filter(|next| next.scheme() == "https");
        match next {
            Some(next) => url = next,
            None => {
                return Err(DownloadError::Network(format!(
                    "{} 返回了无效的重定向",
                    host_of(&url)
                )))
            }
        }
    }
    Err(DownloadError::Network("重定向次数过多".into()))
}

fn content_range_start(response: &reqwest::Response) -> Option<u64> {
    let value = response
        .headers()
        .get(header::CONTENT_RANGE)?
        .to_str()
        .ok()?;
    let range = value.trim().strip_prefix("bytes")?.trim();
    range.split('-').next()?.trim().parse().ok()
}

async fn file_len(path: &Path) -> u64 {
    tokio::fs::metadata(path)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or_default()
}

async fn remove(path: &Path) {
    let _ = tokio::fs::remove_file(path).await;
}

fn rejected_page(host: &str, status: StatusCode) -> DownloadError {
    DownloadError::Unauthorized(format!(
        "{host} 返回了网页而不是 PDF（HTTP {}）",
        status.as_u16()
    ))
}

async fn download_from(
    client: &reqwest::Client,
    url: &Url,
    expected: u64,
    credentials: &Credentials,
    part: &Path,
    signal: &AtomicU8,
    on_progress: Progress<'_>,
) -> Result<u64, DownloadError> {
    let mut restarted = false;
    loop {
        let mut existing = file_len(part).await;
        if expected > 0 && existing > expected {
            remove(part).await;
            existing = 0;
        }
        if expected > 0 && existing == expected {
            return Ok(existing);
        }
        let response = send_signed(client, url.clone(), credentials, existing).await?;
        let status = response.status();
        let host = host_of(response.url());
        match status {
            StatusCode::UNAUTHORIZED => {
                return Err(DownloadError::Unauthorized(format!("{host} 返回 HTTP 401")))
            }
            StatusCode::FORBIDDEN => {
                return Err(DownloadError::Forbidden(format!("{host} 返回 HTTP 403")))
            }
            StatusCode::RANGE_NOT_SATISFIABLE if existing > 0 && !restarted => {
                remove(part).await;
                restarted = true;
                continue;
            }
            status if !status.is_success() => {
                return Err(DownloadError::Network(format!(
                    "{host} 返回 HTTP {}",
                    status.as_u16()
                )))
            }
            _ => {}
        }
        // Content-Type is not trusted: the platform has served HTML labelled application/pdf.
        let html_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("text/html"));
        if html_type {
            return Err(rejected_page(&host, status));
        }
        let append = status == StatusCode::PARTIAL_CONTENT && existing > 0;
        if append && content_range_start(&response) != Some(existing) {
            if restarted {
                return Err(DownloadError::Network(format!(
                    "{host} 返回的续传范围不正确"
                )));
            }
            remove(part).await;
            restarted = true;
            continue;
        }
        let start = if append { existing } else { 0 };
        let total = if expected > 0 {
            Some(expected)
        } else {
            response.content_length().map(|length| length + start)
        };
        return stream_body(
            response,
            part,
            append,
            start,
            total,
            &host,
            status,
            signal,
            on_progress,
        )
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_body(
    response: reqwest::Response,
    part: &Path,
    append: bool,
    start: u64,
    total: Option<u64>,
    host: &str,
    status: StatusCode,
    signal: &AtomicU8,
    on_progress: Progress<'_>,
) -> Result<u64, DownloadError> {
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(part)
        .await
        .map_err(|error| DownloadError::Failed(format!("无法写入临时文件：{error}")))?;
    let mut received = start;
    let mut head: Vec<u8> = Vec::new();
    let mut head_checked = append;
    let mut reported_at = Instant::now();
    on_progress(received, total);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let directive = signal.load(Ordering::Relaxed);
        if directive != 0 {
            let _ = file.flush().await;
            return Err(DownloadError::Interrupted(directive));
        }
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                let _ = file.flush().await;
                return Err(DownloadError::Network(describe_error(error)));
            }
        };
        if !head_checked {
            head.extend_from_slice(&chunk[..chunk.len().min(64 - head.len().min(64))]);
            if head.len() >= 5 {
                head_checked = true;
                if !download_file::has_pdf_signature(&head) {
                    drop(file);
                    remove(part).await;
                    return Err(if download_file::is_html_document(&head) {
                        rejected_page(host, status)
                    } else {
                        DownloadError::Failed(format!("{host} 返回的内容不是 PDF"))
                    });
                }
            }
        }
        file.write_all(&chunk)
            .await
            .map_err(|error| DownloadError::Failed(format!("写入临时文件失败：{error}")))?;
        received += chunk.len() as u64;
        if reported_at.elapsed() >= PROGRESS_INTERVAL {
            reported_at = Instant::now();
            on_progress(received, total);
        }
    }
    file.flush()
        .await
        .map_err(|error| DownloadError::Failed(format!("写入临时文件失败：{error}")))?;
    drop(file);
    if !head_checked {
        remove(part).await;
        return Err(if download_file::is_html_document(&head) {
            rejected_page(host, status)
        } else {
            DownloadError::Failed(format!("{host} 返回了空文件"))
        });
    }
    on_progress(received, total);
    match total {
        Some(total) if received < total => Err(DownloadError::Network(format!(
            "{host} 连接提前结束（{received}/{total} 字节）"
        ))),
        Some(total) if received > total => {
            remove(part).await;
            Err(DownloadError::Failed(format!(
                "文件大小超出预期（{received}/{total} 字节）"
            )))
        }
        _ => Ok(received),
    }
}

// Tries each mirror in order. Auth failures stop immediately; network failures move on
// and the next mirror resumes from the existing .part file.
pub async fn download(
    client: &reqwest::Client,
    source: &PdfSource,
    credentials: &Credentials,
    part: &Path,
    signal: &AtomicU8,
    on_progress: Progress<'_>,
) -> Result<u64, DownloadError> {
    let mut last_error = DownloadError::Failed("没有可用的下载地址".into());
    for url in &source.urls {
        match download_from(
            client,
            url,
            source.size,
            credentials,
            part,
            signal,
            on_progress,
        )
        .await
        {
            Err(DownloadError::Network(message)) => last_error = DownloadError::Network(message),
            result => return result,
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    fn credentials() -> Credentials {
        Credentials {
            access_token: "token".into(),
            mac_key: "key".into(),
            diff_ms: 0,
            expires_at_ms: None,
        }
    }

    #[test]
    fn selects_source_pdf_from_platform_detail() {
        let detail = serde_json::json!({
            "ti_items": [
                { "ti_format": "txt", "ti_file_flag": "ebook_mapping", "ti_is_source_file": false,
                  "ti_storages": ["https://r1-ndr-private.ykt.cbern.com.cn/a.pkg/map.txt"] },
                { "ti_format": "jpg", "ti_file_flag": "thumbnail_1", "ti_is_source_file": false,
                  "ti_storages": ["https://r1-ndr-private.ykt.cbern.com.cn/a.pkg/1.jpg"] },
                { "ti_format": "pdf", "ti_file_flag": "source", "ti_is_source_file": true, "ti_size": 22372171,
                  "ti_storage": "cs_path:${ref-path}/edu_product/esp/assets/a.pkg/教材 上册.pdf",
                  "ti_storages": [
                    "https://r2-ndr-private.ykt.cbern.com.cn/edu_product/esp/assets/a.pkg/教材 上册.pdf",
                    "https://evil.example.com/steal.pdf"
                  ] }
            ]
        });
        let source = select_pdf_source(&detail).unwrap();
        assert_eq!(source.size, 22372171);
        let hosts: Vec<_> = source
            .urls
            .iter()
            .map(|url| url.host_str().unwrap())
            .collect();
        assert_eq!(
            hosts,
            [
                "r2-ndr-private.ykt.cbern.com.cn",
                "r1-ndr-private.ykt.cbern.com.cn",
                "r3-ndr-private.ykt.cbern.com.cn"
            ]
        );
        assert!(source.urls[0].path().ends_with(".pdf"));
    }

    #[test]
    fn rejects_detail_without_pdf_and_odd_content_ids() {
        let detail = serde_json::json!({ "ti_items": [
            { "ti_format": "jpg", "ti_file_flag": "source", "ti_storages": ["https://r1-ndr-private.ykt.cbern.com.cn/1.jpg"] }
        ]});
        assert!(select_pdf_source(&detail).is_none());
        assert!(valid_content_id("8c419b19-b3a9-4dbf-a8b4-546b7d337528"));
        assert!(!valid_content_id("../x"));
        assert!(!valid_content_id(""));
    }

    struct Reply {
        status: &'static str,
        headers: Vec<String>,
        body: Vec<u8>,
    }

    // Minimal HTTP/1.1 server; the handler sees (path, range header) for each request.
    fn serve(
        handler: impl Fn(&str, Option<&str>) -> Reply + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<(String, Option<String>, bool)>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                let mut range = None;
                let mut signed = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(value) = lower.strip_prefix("range:") {
                        range = Some(value.trim().to_string());
                    }
                    signed |= lower.starts_with("x-nd-auth:");
                }
                log.lock()
                    .unwrap()
                    .push((path.clone(), range.clone(), signed));
                let reply = handler(&path, range.as_deref());
                let mut head = format!(
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.status,
                    reply.body.len()
                );
                for header in reply.headers {
                    head.push_str(&header);
                    head.push_str("\r\n");
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&reply.body);
            }
        });
        (base, seen)
    }

    fn pdf_bytes() -> Vec<u8> {
        let mut bytes = b"%PDF-1.7\n".to_vec();
        bytes.extend((0..400_000u32).map(|value| (value % 251) as u8));
        bytes
    }

    fn part_file(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "smartedu-native-{}-{name}.part",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn run(
        source: &PdfSource,
        part: &Path,
    ) -> (Result<u64, DownloadError>, Vec<(u64, Option<u64>)>) {
        let signal = AtomicU8::new(0);
        let mut progress = Vec::new();
        let client = client().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(download(
            &client,
            source,
            &credentials(),
            part,
            &signal,
            &mut |received, total| progress.push((received, total)),
        ));
        (result, progress)
    }

    #[test]
    fn resumes_partial_file_with_range() {
        let bytes = pdf_bytes();
        let served = bytes.clone();
        let (base, seen) = serve(move |_path, range| match range {
            Some(range) => {
                let start: usize = range
                    .trim_start_matches("bytes=")
                    .trim_end_matches('-')
                    .parse()
                    .unwrap();
                Reply {
                    status: "206 Partial Content",
                    headers: vec![
                        "Content-Type: application/pdf".into(),
                        format!(
                            "Content-Range: bytes {start}-{}/{}",
                            served.len() - 1,
                            served.len()
                        ),
                    ],
                    body: served[start..].to_vec(),
                }
            }
            None => Reply {
                status: "200 OK",
                headers: vec!["Content-Type: application/pdf".into()],
                body: served.clone(),
            },
        });
        let part = part_file("resume");
        std::fs::write(&part, &bytes[..100_000]).unwrap();
        let source = PdfSource {
            urls: vec![Url::parse(&format!("{base}/book.pdf")).unwrap()],
            size: bytes.len() as u64,
        };
        let (result, progress) = run(&source, &part);
        assert_eq!(result.unwrap(), bytes.len() as u64);
        assert_eq!(std::fs::read(&part).unwrap(), bytes);
        assert_eq!(progress.first().unwrap().0, 100_000);
        let requests = seen.lock().unwrap();
        assert_eq!(requests[0].1.as_deref(), Some("bytes=100000-"));
        assert!(
            !requests[0].2,
            "credentials must not be sent to non-platform hosts"
        );
        let _ = std::fs::remove_file(part);
    }

    #[test]
    fn server_ignoring_range_restarts_from_zero() {
        let bytes = pdf_bytes();
        let served = bytes.clone();
        let (base, _seen) = serve(move |_, _| Reply {
            status: "200 OK",
            headers: vec![],
            body: served.clone(),
        });
        let part = part_file("restart");
        std::fs::write(&part, b"%PDF-stale").unwrap();
        let source = PdfSource {
            urls: vec![Url::parse(&format!("{base}/book.pdf")).unwrap()],
            size: bytes.len() as u64,
        };
        assert_eq!(run(&source, &part).0.unwrap(), bytes.len() as u64);
        assert_eq!(std::fs::read(&part).unwrap(), bytes);
        let _ = std::fs::remove_file(part);
    }

    #[test]
    fn html_labelled_as_pdf_is_rejected_as_auth_failure() {
        let (base, _seen) = serve(|_, _| Reply {
            status: "200 OK",
            headers: vec!["Content-Type: application/pdf".into()],
            body: b"<!doctype html>\n<html>denied</html>".to_vec(),
        });
        let part = part_file("html");
        let source = PdfSource {
            urls: vec![Url::parse(&format!("{base}/book.pdf")).unwrap()],
            size: 0,
        };
        let error = run(&source, &part).0.unwrap_err();
        assert!(
            matches!(error, DownloadError::Unauthorized(ref message) if message.contains("HTTP 200"))
        );
        assert!(!part.exists());
    }

    #[test]
    fn unauthorized_stops_without_trying_other_hosts() {
        let (base, seen) = serve(|_, _| Reply {
            status: "401 Unauthorized",
            headers: vec!["Content-Type: text/html".into()],
            body: b"<html>401</html>".to_vec(),
        });
        let part = part_file("401");
        let source = PdfSource {
            urls: vec![
                Url::parse(&format!("{base}/a.pdf")).unwrap(),
                Url::parse(&format!("{base}/b.pdf")).unwrap(),
            ],
            size: 10,
        };
        assert!(matches!(
            run(&source, &part).0,
            Err(DownloadError::Unauthorized(_))
        ));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn failed_host_falls_back_to_next_mirror() {
        let bytes = pdf_bytes();
        let served = bytes.clone();
        let (base, seen) = serve(move |path, _| {
            if path == "/down.pdf" {
                Reply {
                    status: "502 Bad Gateway",
                    headers: vec![],
                    body: vec![],
                }
            } else {
                Reply {
                    status: "200 OK",
                    headers: vec![],
                    body: served.clone(),
                }
            }
        });
        let part = part_file("mirror");
        let source = PdfSource {
            urls: vec![
                Url::parse(&format!("{base}/down.pdf")).unwrap(),
                Url::parse(&format!("{base}/up.pdf")).unwrap(),
            ],
            size: bytes.len() as u64,
        };
        assert_eq!(run(&source, &part).0.unwrap(), bytes.len() as u64);
        assert_eq!(seen.lock().unwrap().len(), 2);
        let _ = std::fs::remove_file(part);
    }

    #[test]
    fn truncated_body_keeps_part_for_resume() {
        let bytes = pdf_bytes();
        let served = bytes[..1000].to_vec();
        let (base, _seen) = serve(move |_, _| Reply {
            status: "200 OK",
            headers: vec![],
            body: served.clone(),
        });
        let part = part_file("short");
        let source = PdfSource {
            urls: vec![Url::parse(&format!("{base}/book.pdf")).unwrap()],
            size: bytes.len() as u64,
        };
        assert!(matches!(
            run(&source, &part).0,
            Err(DownloadError::Network(_))
        ));
        assert_eq!(std::fs::metadata(&part).unwrap().len(), 1000);
        let _ = std::fs::remove_file(part);
    }

    #[test]
    fn platform_host_check_requires_https_platform_domain() {
        assert!(is_platform_host(
            &Url::parse("https://r1-ndr-private.ykt.cbern.com.cn/a").unwrap()
        ));
        assert!(!is_platform_host(
            &Url::parse("http://r1-ndr-private.ykt.cbern.com.cn/a").unwrap()
        ));
        assert!(!is_platform_host(
            &Url::parse("https://ykt.cbern.com.cn.evil.com/a").unwrap()
        ));
    }
}
