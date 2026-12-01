use std::{
    collections::{HashMap, HashSet},
    net::TcpStream,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::{json, Value};
use tungstenite::{connect, stream::MaybeTlsStream, Message, WebSocket};
use url::Url;

use crate::{
    payload::{ActivePayload, PayloadBundle, PENDING_MEDIA_URL_KEY},
    protocol::valid_target_id,
};

const MEDIA_CHUNK_BYTES: usize = 192 * 1024;
const PENDING_MEDIA_PARTS_KEY: &str = "__BACKGROUND_STUDIO_PENDING_MEDIA_PARTS__";

const HUB_PAGE_PROBE: &str = r#"Boolean(document.documentElement && (typeof window.electronNative === 'object' || typeof window.nativeStorage === 'object' || document.querySelector('.agy-shell')))"#;

const PAGE_HAS_PAYLOAD: &str =
    r#"Boolean(window.__ANTIGRAVITY_BACKGROUND_STUDIO__?.isHealthy?.())"#;

const PLUGIN_IFRAME_HAS_PAYLOAD: &str =
    r#"Boolean(window.__ANTIGRAVITY_BACKGROUND_STUDIO_PLUGIN__?.isHealthy?.())"#;

const REMOVE_RENDERER_PAYLOAD: &str = r#"(() => {
  const state = window.__ANTIGRAVITY_BACKGROUND_STUDIO__;
  if (state?.cleanup) return state.cleanup();
  document.getElementById("antigravity-background-layer")?.remove();
  document.getElementById("antigravity-background-style")?.remove();
  document.getElementById("antigravity-background-early-transparency")?.remove();
  document.documentElement?.classList.remove(
    "antigravity-background-active", "antigravity-background-home", "antigravity-background-task",
    "antigravity-background-home-disabled", "antigravity-background-task-disabled", "antigravity-background-fit-tile"
  );
  delete window.__ANTIGRAVITY_BACKGROUND_STUDIO__;
  return true;
})()"#;

const REMOVE_PLUGIN_IFRAME_PAYLOAD: &str = r#"(() => {
  const state = window.__ANTIGRAVITY_BACKGROUND_STUDIO_PLUGIN__;
  if (state?.cleanup) return state.cleanup();
  document.getElementById("antigravity-background-plugin-style")?.remove();
  document.getElementById("antigravity-background-early-transparency")?.remove();
  document.documentElement?.classList.remove(
    "antigravity-background-plugin-active",
    "antigravity-background-plugin-scrolled"
  );
  delete window.__ANTIGRAVITY_BACKGROUND_STUDIO_PLUGIN__;
  return true;
})()"#;

const EARLY_TRANSPARENCY_SCRIPT: &str = r#"(() => {
  const insert = () => {
    if (!document.documentElement || !document.head) return false;
    if (document.getElementById("antigravity-background-early-transparency")) return true;
    const style = document.createElement("style");
    style.id = "antigravity-background-early-transparency";
    style.textContent = "html,body,#root{background:transparent!important;background-color:transparent!important}";
    document.head.appendChild(style);
    return true;
  };
  try {
    if (!insert()) {
      const observer = new MutationObserver(() => {
        if (insert()) observer.disconnect();
      });
      observer.observe(document, { childList: true, subtree: true });
      setTimeout(() => observer.disconnect(), 30000);
    }
  } catch {}
})()"#;

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CdpTarget {
    id: String,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(rename = "type")]
    target_type: String,
    url: String,
    web_socket_debugger_url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CdpVersion {
    web_socket_debugger_url: String,
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character))
}

fn validate_websocket_url(
    value: &str,
    port: u16,
    kind: &str,
    id: Option<&str>,
) -> Result<String, String> {
    let url = Url::parse(value).map_err(|_| "CDP WebSocket 地址无效。".to_string())?;
    let hostname = url.host_str().unwrap_or_default();
    let loopback = matches!(hostname, "127.0.0.1" | "localhost" | "::1");
    let expected = id
        .map(|id| format!("/devtools/{kind}/{id}"))
        .unwrap_or_else(|| format!("/devtools/{kind}/"));
    let valid_path = id.map_or_else(
        || url.path().starts_with(&expected),
        |_| url.path() == expected,
    );
    if url.scheme() != "ws"
        || !loopback
        || url.port() != Some(port)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !valid_path
    {
        return Err("CDP WebSocket 地址未通过本机回环校验。".to_string());
    }
    Ok(url.to_string())
}

fn fetch_json<T: for<'de> Deserialize<'de>>(port: u16, resource: &str) -> Result<T, String> {
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .no_proxy()
        .build()
        .map_err(|error| error.to_string())?
        .get(format!("http://127.0.0.1:{port}{resource}"))
        .header("Cache-Control", "no-store")
        .send()
        .map_err(|error| error.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("CDP 返回 HTTP {}", status.as_u16()));
    }
    let bytes = response.bytes().map_err(|error| error.to_string())?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err("CDP HTTP 响应超过大小上限。".to_string());
    }
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

pub fn read_browser_identity(port: u16) -> Result<String, String> {
    let version: CdpVersion = fetch_json(port, "/json/version")?;
    let websocket =
        validate_websocket_url(&version.web_socket_debugger_url, port, "browser", None)?;
    let url = Url::parse(&websocket).map_err(|error| error.to_string())?;
    let id = url
        .path()
        .strip_prefix("/devtools/browser/")
        .filter(|id| valid_id(id))
        .ok_or_else(|| "CDP 浏览器身份无效。".to_string())?;
    Ok(id.to_string())
}

/// Antigravity Desktop 的 Hub UI 由本地 `language_server.exe` 托管在 `https://127.0.0.1:<动态端口>/`
/// （SSH 远程窗口也通过本地回环端口转发访问）；`curtainView` / `loadingOverlay` / `catcherView` 是 `data:text/html`，
/// `scriptJail` 是 `about:blank`，内置浏览器标签页是外部域名，均被严格排除。
pub fn is_antigravity_hub_target_url(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    if !matches!(url.scheme(), "https" | "http") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    if host != "127.0.0.1" && !host.eq_ignore_ascii_case("localhost") {
        return false;
    }
    matches!(url.port(), Some(port) if port > 0)
}

/// Antigravity Desktop 的 UI 插件面板（如右侧 Swarm 面板、Powertools、MCP Apps 等）运行在
/// 主窗口挂载的 `plugin://<plugin-host>/...` 跨源 iframe 中，只需注入轻量的透明样式，不注入媒体层。
pub fn is_antigravity_plugin_iframe_url(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    url.scheme() == "plugin" && url.host_str().is_some_and(|host| !host.is_empty())
}

struct DiscoveredTargets {
    hub_pages: Vec<CdpTarget>,
    plugin_iframes: Vec<CdpTarget>,
}

fn list_all_targets(port: u16, browser_id: &str) -> Result<DiscoveredTargets, String> {
    if read_browser_identity(port)? != browser_id {
        return Err("CDP 浏览器身份已变化，拒绝继续注入。".to_string());
    }
    let targets: Vec<CdpTarget> = fetch_json(port, "/json/list")?;
    let mut hub_pages = Vec::new();
    let mut plugin_iframes = Vec::new();
    for target in targets {
        if !valid_target_id(&target.id)
            || validate_websocket_url(
                &target.web_socket_debugger_url,
                port,
                "page",
                Some(&target.id),
            )
            .is_err()
        {
            continue;
        }
        if target.target_type == "page" && is_antigravity_hub_target_url(&target.url) {
            hub_pages.push(target);
        } else if target.target_type == "iframe"
            && is_antigravity_plugin_iframe_url(&target.url)
            && target.parent_id.as_deref().is_some_and(valid_target_id)
        {
            plugin_iframes.push(target);
        }
    }
    Ok(DiscoveredTargets {
        hub_pages,
        plugin_iframes,
    })
}

fn list_targets(port: u16, browser_id: &str) -> Result<Vec<CdpTarget>, String> {
    Ok(list_all_targets(port, browser_id)?.hub_pages)
}

enum WorkerRequest {
    Send {
        method: String,
        params: Value,
        response: mpsc::Sender<Result<Value, String>>,
    },
    Close,
}

type CdpSocket = WebSocket<MaybeTlsStream<TcpStream>>;

fn socket_command(
    socket: &mut CdpSocket,
    next_id: &mut u64,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let id = *next_id;
    *next_id += 1;
    socket
        .send(Message::Text(
            serde_json::to_string(&json!({ "id": id, "method": method, "params": params }))
                .map_err(|error| error.to_string())?
                .into(),
        ))
        .map_err(|error| error.to_string())?;
    loop {
        let message = socket.read().map_err(|error| error.to_string())?;
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        if value.get("id").and_then(Value::as_u64) != Some(id) {
            continue;
        }
        if let Some(error) = value.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("CDP 命令失败");
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
            return Err(format!("{message} ({code})"));
        }
        return Ok(value.get("result").cloned().unwrap_or(Value::Null));
    }
}

struct CdpSession {
    sender: mpsc::Sender<WorkerRequest>,
    closed: Arc<AtomicBool>,
}

impl CdpSession {
    fn open(target: &CdpTarget, port: u16) -> Result<Self, String> {
        let websocket_url = validate_websocket_url(
            &target.web_socket_debugger_url,
            port,
            "page",
            Some(&target.id),
        )?;
        let (sender, receiver) = mpsc::channel();
        let (setup_sender, setup_receiver) = mpsc::channel();
        let closed = Arc::new(AtomicBool::new(false));
        let worker_closed = Arc::clone(&closed);
        thread::Builder::new()
            .name(format!("cdp-{}", target.id))
            .spawn(move || {
                let setup = (|| {
                    let (mut socket, _) =
                        connect(websocket_url.as_str()).map_err(|error| error.to_string())?;
                    if let MaybeTlsStream::Plain(stream) = socket.get_mut() {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(30)))
                            .map_err(|error| error.to_string())?;
                        stream
                            .set_write_timeout(Some(Duration::from_secs(120)))
                            .map_err(|error| error.to_string())?;
                    }
                    let mut next_id = 1;
                    socket_command(&mut socket, &mut next_id, "Runtime.enable", json!({}))?;
                    socket_command(&mut socket, &mut next_id, "Page.enable", json!({}))?;
                    Ok::<_, String>((socket, next_id))
                })();
                match setup {
                    Ok((mut socket, mut next_id)) => {
                        let _ = setup_sender.send(Ok(()));
                        while let Ok(request) = receiver.recv() {
                            match request {
                                WorkerRequest::Send {
                                    method,
                                    params,
                                    response,
                                } => {
                                    let result =
                                        socket_command(&mut socket, &mut next_id, &method, params);
                                    let _ = response.send(result);
                                }
                                WorkerRequest::Close => {
                                    let _ = socket.close(None);
                                    break;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        let _ = setup_sender.send(Err(error));
                    }
                }
                worker_closed.store(true, Ordering::Relaxed);
            })
            .map_err(|error| error.to_string())?;
        setup_receiver
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "CDP 连接超时。".to_string())??;
        Ok(Self { sender, closed })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    fn send(&self, method: &str, params: Value) -> Result<Value, String> {
        if self.is_closed() {
            return Err("CDP 会话已关闭。".to_string());
        }
        let approx_bytes = params.to_string().len() as u64;
        let timeout_secs = (20 + approx_bytes / 80_000).clamp(20, 180);
        let (response, receiver) = mpsc::channel();
        self.sender
            .send(WorkerRequest::Send {
                method: method.to_string(),
                params,
                response,
            })
            .map_err(|_| "CDP 会话已关闭。".to_string())?;
        match receiver.recv_timeout(Duration::from_secs(timeout_secs)) {
            Ok(result) => result,
            Err(_) => {
                self.closed.store(true, Ordering::Release);
                Err(format!("CDP 命令超时：{method}（已等待 {timeout_secs}s）"))
            }
        }
    }

    fn evaluate(&self, expression: &str) -> Result<Value, String> {
        let result = self.send(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "awaitPromise": true,
                "returnByValue": true,
                "userGesture": false
            }),
        )?;
        if let Some(details) = result.get("exceptionDetails") {
            let detail = details
                .pointer("/exception/description")
                .and_then(Value::as_str)
                .or_else(|| details.get("text").and_then(Value::as_str))
                .unwrap_or("未知异常");
            return Err(format!(
                "Antigravity 渲染页执行背景脚本失败：{}",
                detail.chars().take(300).collect::<String>()
            ));
        }
        Ok(result
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }
}

impl Drop for CdpSession {
    fn drop(&mut self) {
        let _ = self.sender.send(WorkerRequest::Close);
        self.closed.store(true, Ordering::Relaxed);
    }
}

fn clear_pending_media(session: &CdpSession, revoke_url: bool) {
    let parts_key = serde_json::to_string(PENDING_MEDIA_PARTS_KEY).expect("key is serializable");
    let url_key = serde_json::to_string(PENDING_MEDIA_URL_KEY).expect("key is serializable");
    let revoke = if revoke_url {
        format!(
            "const url=window[{url_key}];if(typeof url==='string'&&url.startsWith('blob:'))URL.revokeObjectURL(url);"
        )
    } else {
        String::new()
    };
    let _ = session.evaluate(&format!(
        "(()=>{{{revoke}delete window[{parts_key}];delete window[{url_key}];return true;}})()"
    ));
}

fn upload_media(session: &CdpSession, payload: &ActivePayload) -> Result<(), String> {
    let parts_key =
        serde_json::to_string(PENDING_MEDIA_PARTS_KEY).map_err(|error| error.to_string())?;
    let url_key =
        serde_json::to_string(PENDING_MEDIA_URL_KEY).map_err(|error| error.to_string())?;
    session.evaluate(&format!(
        "(()=>{{const url=window[{url_key}];if(typeof url==='string'&&url.startsWith('blob:'))URL.revokeObjectURL(url);window[{url_key}]=undefined;window[{parts_key}]=[];return true;}})()"
    ))?;
    for chunk in payload.media_bytes.chunks(MEDIA_CHUNK_BYTES) {
        let encoded =
            serde_json::to_string(&STANDARD.encode(chunk)).map_err(|error| error.to_string())?;
        session.evaluate(&format!(
            "(()=>{{const binary=atob({encoded});const bytes=new Uint8Array(binary.length);for(let i=0;i<binary.length;i+=1)bytes[i]=binary.charCodeAt(i);window[{parts_key}].push(bytes);return bytes.length;}})()"
        ))?;
    }
    let mime =
        serde_json::to_string(&payload.media_mime_type).map_err(|error| error.to_string())?;
    session.evaluate(&format!(
        "(()=>{{const parts=window[{parts_key}];if(!Array.isArray(parts))throw new Error('背景媒体分块状态丢失');window[{url_key}]=URL.createObjectURL(new Blob(parts,{{type:{mime}}}));delete window[{parts_key}];return window[{url_key}];}})()"
    ))?;
    Ok(())
}

pub fn main_page_ready(port: u16, browser_id: &str) -> Result<bool, String> {
    let targets = list_targets(port, browser_id)?;
    for target in targets {
        if let Ok(session) = CdpSession::open(&target, port) {
            if session
                .evaluate(HUB_PAGE_PROBE)
                .ok()
                .and_then(|value| value.as_bool())
                == Some(true)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

struct ManagedSession {
    session: CdpSession,
    early_script_id: Option<String>,
    revision: Option<String>,
}

struct ManagedPluginIframeSession {
    parent_id: String,
    session: CdpSession,
    early_script_id: Option<String>,
    revision: Option<String>,
}

struct InjectorInner {
    port: u16,
    browser_id: String,
    sessions: HashMap<String, ManagedSession>,
    plugin_iframe_sessions: HashMap<String, ManagedPluginIframeSession>,
    bundle: Option<PayloadBundle>,
    paused: bool,
    target_ids: Vec<String>,
}

fn early_payload_for(payload: &str, revision: &str) -> String {
    let safe_revision = serde_json::to_string(revision).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(() => {{
  const revision = {safe_revision};
  const run = () => {{
    if (!document.documentElement || !document.head) return false;
    try {{ {payload}; return true; }} catch {{ return false; }}
  }};
  if (!run()) {{
    const observer = new MutationObserver(() => {{
      if (run()) observer.disconnect();
    }});
    observer.observe(document, {{ childList: true, subtree: true }});
    setTimeout(() => observer.disconnect(), 30000);
  }}
  return revision;
}})()"#
    )
}

fn remove_from_session(managed: &mut ManagedSession) {
    if let Some(identifier) = managed.early_script_id.take() {
        let _ = managed.session.send(
            "Page.removeScriptToEvaluateOnNewDocument",
            json!({ "identifier": identifier }),
        );
    }
    let _ = managed.session.evaluate(REMOVE_RENDERER_PAYLOAD);
    managed.revision = None;
}

fn remove_from_plugin_iframe_session(managed: &mut ManagedPluginIframeSession) {
    if let Some(identifier) = managed.early_script_id.take() {
        let _ = managed.session.send(
            "Page.removeScriptToEvaluateOnNewDocument",
            json!({ "identifier": identifier }),
        );
    }
    let _ = managed.session.evaluate(REMOVE_PLUGIN_IFRAME_PAYLOAD);
    managed.revision = None;
}

fn page_has_payload(session: &CdpSession) -> bool {
    session
        .evaluate(PAGE_HAS_PAYLOAD)
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

fn plugin_iframe_has_payload(session: &CdpSession) -> bool {
    session
        .evaluate(PLUGIN_IFRAME_HAS_PAYLOAD)
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

fn apply_to_plugin_iframe_session(
    managed: &mut ManagedPluginIframeSession,
    payload: &ActivePayload,
) -> Result<(), String> {
    let revision = &payload.plugin_iframe_revision;
    if managed.revision.is_some() && !plugin_iframe_has_payload(&managed.session) {
        managed.revision = None;
    }
    if managed.revision.as_deref() == Some(revision) {
        return Ok(());
    }
    if let Some(identifier) = managed.early_script_id.take() {
        let _ = managed.session.send(
            "Page.removeScriptToEvaluateOnNewDocument",
            json!({ "identifier": identifier }),
        );
    }
    managed
        .session
        .send("Page.setBypassCSP", json!({ "enabled": true }))?;
    let early_source = early_payload_for(&payload.plugin_iframe_script, revision);
    let early = managed.session.send(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": early_source }),
    )?;
    managed.early_script_id = early
        .get("identifier")
        .and_then(Value::as_str)
        .map(str::to_string);
    managed.session.evaluate(&payload.plugin_iframe_script)?;
    managed.revision = Some(revision.to_string());
    Ok(())
}

fn apply_to_session(managed: &mut ManagedSession, payload: &ActivePayload) -> Result<(), String> {
    let revision = &payload.revision;
    if managed.revision.is_some() && !page_has_payload(&managed.session) {
        managed.revision = None;
    }
    if managed.revision.as_deref() == Some(revision) {
        return Ok(());
    }
    if let Some(identifier) = managed.early_script_id.take() {
        let _ = managed.session.send(
            "Page.removeScriptToEvaluateOnNewDocument",
            json!({ "identifier": identifier }),
        );
    }
    managed
        .session
        .send("Page.setBypassCSP", json!({ "enabled": true }))?;
    let early_source = payload
        .early_script
        .as_deref()
        .map(|script| early_payload_for(script, revision))
        .unwrap_or_else(|| EARLY_TRANSPARENCY_SCRIPT.to_string());
    let early = managed.session.send(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": early_source }),
    )?;
    managed.early_script_id = early
        .get("identifier")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Err(error) = upload_media(&managed.session, payload)
        .and_then(|_| managed.session.evaluate(&payload.script).map(|_| ()))
    {
        clear_pending_media(&managed.session, true);
        return Err(error);
    }
    clear_pending_media(&managed.session, false);
    managed.revision = Some(revision.to_string());
    Ok(())
}

fn sync_inner(inner: &Arc<Mutex<InjectorInner>>, active_count: &AtomicUsize, force: bool) {
    let Ok(mut inner) = inner.lock() else {
        return;
    };
    let Ok(discovered_targets) = list_all_targets(inner.port, &inner.browser_id) else {
        let applied = inner
            .sessions
            .values()
            .filter(|managed| managed.revision.is_some())
            .count();
        active_count.store(applied, Ordering::Relaxed);
        return;
    };
    let target_ids_set = discovered_targets
        .hub_pages
        .iter()
        .map(|target| target.id.as_str())
        .collect::<HashSet<_>>();
    inner
        .sessions
        .retain(|id, managed| target_ids_set.contains(id.as_str()) && !managed.session.is_closed());
    for target in discovered_targets.hub_pages {
        if inner.sessions.contains_key(&target.id) {
            continue;
        }
        let Ok(session) = CdpSession::open(&target, inner.port) else {
            continue;
        };
        let is_hub = session
            .evaluate(HUB_PAGE_PROBE)
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if is_hub {
            inner.sessions.insert(
                target.id,
                ManagedSession {
                    session,
                    early_script_id: None,
                    revision: None,
                },
            );
        }
    }

    let hub_ids_set = inner.sessions.keys().cloned().collect::<HashSet<_>>();
    let plugin_iframe_ids_set = discovered_targets
        .plugin_iframes
        .iter()
        .filter(|target| {
            target
                .parent_id
                .as_ref()
                .is_some_and(|parent_id| hub_ids_set.contains(parent_id))
        })
        .map(|target| target.id.as_str())
        .collect::<HashSet<_>>();
    inner.plugin_iframe_sessions.retain(|id, managed| {
        plugin_iframe_ids_set.contains(id.as_str())
            && hub_ids_set.contains(&managed.parent_id)
            && !managed.session.is_closed()
    });
    for target in discovered_targets.plugin_iframes {
        let Some(parent_id) = target
            .parent_id
            .clone()
            .filter(|parent_id| hub_ids_set.contains(parent_id))
        else {
            continue;
        };
        if inner.plugin_iframe_sessions.contains_key(&target.id) {
            continue;
        }
        let Ok(session) = CdpSession::open(&target, inner.port) else {
            continue;
        };
        inner.plugin_iframe_sessions.insert(
            target.id,
            ManagedPluginIframeSession {
                parent_id,
                session,
                early_script_id: None,
                revision: None,
            },
        );
    }

    let mut discovered = inner.sessions.keys().cloned().collect::<Vec<_>>();
    discovered.sort();
    inner.target_ids = discovered;

    if !inner.paused {
        let bundle = inner.bundle.clone();
        if let Some(bundle) = bundle {
            for (target_id, managed) in &mut inner.sessions {
                if let Some(payload) = bundle.payload_for(target_id) {
                    if force {
                        managed.revision = None;
                    }
                    if let Err(error) = apply_to_session(managed, payload) {
                        eprintln!("CDP 注入失败 ({target_id}): {error}");
                    }
                }
            }
            for (target_id, managed) in &mut inner.plugin_iframe_sessions {
                if let Some(payload) = bundle.payload_for(&managed.parent_id) {
                    if force {
                        managed.revision = None;
                    }
                    if let Err(error) = apply_to_plugin_iframe_session(managed, payload) {
                        eprintln!("CDP 插件侧栏注入失败 ({target_id}): {error}");
                    }
                }
            }
        }
    }

    let applied = inner
        .sessions
        .values()
        .filter(|managed| managed.revision.is_some())
        .count();
    active_count.store(applied, Ordering::Relaxed);
}

pub struct InjectorEngine {
    inner: Arc<Mutex<InjectorInner>>,
    active_count: Arc<AtomicUsize>,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl InjectorEngine {
    pub fn new(port: u16, browser_id: String) -> Self {
        Self {
            inner: Arc::new(Mutex::new(InjectorInner {
                port,
                browser_id,
                sessions: HashMap::new(),
                plugin_iframe_sessions: HashMap::new(),
                bundle: None,
                paused: false,
                target_ids: Vec::new(),
            })),
            active_count: Arc::new(AtomicUsize::new(0)),
            stopping: Arc::new(AtomicBool::new(false)),
            thread: None,
        }
    }

    pub fn start(&mut self, bundle: PayloadBundle) -> Result<(), String> {
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "CDP 注入状态锁已损坏。".to_string())?;
            inner.bundle = Some(bundle);
            inner.paused = false;
        }
        sync_inner(&self.inner, &self.active_count, false);
        if self.thread.is_none() {
            let inner = Arc::clone(&self.inner);
            let count = Arc::clone(&self.active_count);
            let stopping = Arc::clone(&self.stopping);
            self.thread = Some(
                thread::Builder::new()
                    .name("antigravity-cdp-sync".to_string())
                    .spawn(move || {
                        while !stopping.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(1200));
                            if !stopping.load(Ordering::Relaxed) {
                                sync_inner(&inner, &count, false);
                            }
                        }
                    })
                    .map_err(|error| error.to_string())?,
            );
        }
        Ok(())
    }

    pub fn update(&self, bundle: PayloadBundle) -> Result<(), String> {
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "CDP 注入状态锁已损坏。".to_string())?;
            inner.bundle = Some(bundle);
            inner.paused = false;
        }
        // 只对修订号变化的窗口重新注入，保证独立窗口模式下修改单窗口不影响其他窗口。
        sync_inner(&self.inner, &self.active_count, false);
        Ok(())
    }

    pub fn pause(&self) -> Result<(), String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "CDP 注入状态锁已损坏。".to_string())?;
        inner.paused = true;
        for managed in inner.sessions.values_mut() {
            remove_from_session(managed);
        }
        for managed in inner.plugin_iframe_sessions.values_mut() {
            remove_from_plugin_iframe_session(managed);
        }
        self.active_count.store(0, Ordering::Relaxed);
        Ok(())
    }

    /// 仅停止后台同步线程并断开 CDP 连接，保留目标程序与当前已注入效果（用于 `shutdown` 与 `Drop`）。
    pub fn detach(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Ok(mut inner) = self.inner.lock() {
            inner.sessions.clear();
            inner.plugin_iframe_sessions.clear();
            inner.target_ids.clear();
        }
        self.active_count.store(0, Ordering::Relaxed);
    }

    pub fn stop(&mut self) -> Result<(), String> {
        self.stopping.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "CDP 注入状态锁已损坏。".to_string())?;
        inner.paused = true;
        for managed in inner.sessions.values_mut() {
            remove_from_session(managed);
            let _ = managed
                .session
                .send("Page.setBypassCSP", json!({ "enabled": false }));
        }
        for managed in inner.plugin_iframe_sessions.values_mut() {
            remove_from_plugin_iframe_session(managed);
            let _ = managed
                .session
                .send("Page.setBypassCSP", json!({ "enabled": false }));
        }
        inner.sessions.clear();
        inner.plugin_iframe_sessions.clear();
        inner.target_ids.clear();
        self.active_count.store(0, Ordering::Relaxed);
        Ok(())
    }

    pub fn active_targets(&self) -> u32 {
        self.active_count.load(Ordering::Relaxed) as u32
    }

    pub fn target_ids(&self) -> Vec<String> {
        self.inner
            .lock()
            .map(|inner| inner.target_ids.clone())
            .unwrap_or_default()
    }

    pub fn is_connected(&self) -> bool {
        let Ok(inner) = self.inner.lock() else {
            return false;
        };
        match read_browser_identity(inner.port) {
            Ok(id) => id == inner.browser_id,
            Err(_) => false,
        }
    }
}

impl Drop for InjectorEngine {
    fn drop(&mut self) {
        self.detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_loopback_websocket_urls() {
        assert!(validate_websocket_url(
            "ws://127.0.0.1:9257/devtools/page/522DA9C7A61E19DBD57DD65B0BEB8909",
            9257,
            "page",
            Some("522DA9C7A61E19DBD57DD65B0BEB8909")
        )
        .is_ok());
        for value in [
            "ws://192.168.1.2:9257/devtools/page/page-1",
            "wss://127.0.0.1:9257/devtools/page/page-1",
            "ws://127.0.0.1:9258/devtools/page/page-1",
            "ws://user@127.0.0.1:9257/devtools/page/page-1",
        ] {
            assert!(validate_websocket_url(value, 9257, "page", Some("page-1")).is_err());
        }
    }

    #[test]
    fn injects_only_antigravity_loopback_hub_urls() {
        assert!(is_antigravity_hub_target_url("https://127.0.0.1:51693/"));
        assert!(is_antigravity_hub_target_url(
            "https://127.0.0.1:51693/#t=ea30f5890fb3114b"
        ));
        assert!(is_antigravity_hub_target_url("http://localhost:5173/"));
        assert!(!is_antigravity_hub_target_url(
            "data:text/html,<!doctype html><html></html>"
        ));
        assert!(!is_antigravity_hub_target_url("about:blank"));
        assert!(!is_antigravity_hub_target_url("https://google.com/"));
        assert!(!is_antigravity_hub_target_url(
            "plugin://swarm--swarm_board-51750/"
        ));
        assert!(!is_antigravity_hub_target_url(
            "devtools://devtools/bundled/inspector.html"
        ));
        assert!(!is_antigravity_hub_target_url("https://127.0.0.1/"));
    }

    #[test]
    fn injects_only_antigravity_plugin_iframe_urls() {
        assert!(is_antigravity_plugin_iframe_url(
            "plugin://swarm--swarm_board-63190/?token=abc&conversationId=123"
        ));
        assert!(is_antigravity_plugin_iframe_url(
            "plugin://agy-powertools--inspector-60066/"
        ));
        assert!(!is_antigravity_plugin_iframe_url("plugin:///empty-host"));
        assert!(!is_antigravity_plugin_iframe_url(
            "https://127.0.0.1:51693/"
        ));
        assert!(!is_antigravity_plugin_iframe_url("about:blank"));
        assert!(!is_antigravity_plugin_iframe_url("https://google.com/"));
        assert!(!is_antigravity_plugin_iframe_url(
            "devtools://devtools/bundled/inspector.html"
        ));
    }
}
