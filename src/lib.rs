use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use reqwest::blocking::{Client, Response};
use reqwest::redirect::Policy;
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha1::Sha1;
#[cfg(feature = "http-dump")]
use std::cell::RefCell;
use std::io::Read;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub mod events;
pub mod instance;
pub mod ipc;
pub mod programs;
#[cfg(target_os = "windows")]
pub mod registry;
pub mod secret;
pub mod service;
pub mod session;
pub mod shortcut;
pub mod startup;
pub mod storage;
pub mod tray;

/// 程序版本；界面与引擎分处两个进程，靠它判断是否同一次构建。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const TEACHING: &str = "https://net.szu.edu.cn";
const DORM: &str = "http://172.30.255.42";
const TEACHING_NAME: &str = "教学区 / 深澜";
const DORM_NAME: &str = "宿舍区 / Dr.COM";

/// 两个校园网认证网关。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Portal {
    /// 教学区 / 深澜。
    Teaching,
    /// 宿舍区 / Dr.COM。
    Dorm,
}

impl Portal {
    /// 自动模式下按这个顺序尝试。
    pub const ALL: [Portal; 2] = [Portal::Teaching, Portal::Dorm];

    /// 日志和界面里用的显示名。
    pub fn name(self) -> &'static str {
        match self {
            Portal::Teaching => TEACHING_NAME,
            Portal::Dorm => DORM_NAME,
        }
    }

    /// 按网关区分的固定长度数组里的下标。
    pub fn index(self) -> usize {
        match self {
            Portal::Teaching => 0,
            Portal::Dorm => 1,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    pub username: String,
    pub password: String,
    pub interval: Duration,
    pub mode: Mode,
    /// 同一区域连续登录失败多少次后进入冷却。
    pub retry_limit: u32,
    /// 冷却时长。
    pub cooldown: Duration,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    #[default]
    Auto,
    Teaching,
    Dorm,
}

impl Mode {
    /// 界面上的按钮文案。
    pub fn label(self) -> &'static str {
        match self {
            Mode::Auto => "自动",
            Mode::Teaching => "教学区",
            Mode::Dorm => "宿舍区",
        }
    }

    /// 该模式要尝试的网关，按尝试顺序。
    pub fn portals(self) -> Vec<Portal> {
        match self {
            Mode::Auto => Portal::ALL.to_vec(),
            Mode::Teaching => vec![Portal::Teaching],
            Mode::Dorm => vec![Portal::Dorm],
        }
    }
}

#[derive(Clone, Debug)]
pub struct OnlineStatus {
    pub portal: Portal,
    pub account: String,
    pub ip: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckState {
    /// 本机 IP 上已有在线会话。
    Online,
    /// 查询到入口，但没有在线记录。
    Offline,
    /// 账号需要人工处理（密码错误等），不再自动重试。
    NeedsAttention,
    /// 认证入口不可达。
    Unreachable,
}

impl CheckState {
    /// 日志和界面里用的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            CheckState::Online => "已在线",
            CheckState::Offline => "未在线",
            CheckState::NeedsAttention => "需要人工处理",
            CheckState::Unreachable => "认证入口不可达",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckResult {
    pub state: CheckState,
    pub message: String,
    pub portal: Option<Portal>,
    pub account: String,
    pub ip: String,
}

/// 下一轮检查由什么触发。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeCause {
    /// 到达检查间隔。
    Interval,
    /// 点了「立即检查」。
    Manual,
    /// 平台事件（休眠恢复 / 网络变化）。
    Event(events::Wake),
}

impl WakeCause {
    /// 日志里的一句话。
    pub fn label(self) -> &'static str {
        match self {
            WakeCause::Interval => "到达检查间隔，开始下一轮检查。",
            WakeCause::Manual => "按“立即检查”请求，开始检查。",
            WakeCause::Event(wake) => match (wake.resume, wake.network) {
                (true, true) => "系统从休眠中恢复、网络也发生变化，提前检查。",
                (true, false) => "系统从休眠中恢复，提前检查。",
                (false, true) => "网络发生变化，提前检查。",
                (false, false) => "收到系统事件，提前检查。",
            },
        }
    }
}

pub struct CheckSnapshot {
    pub result: CheckResult,
    pub internet_state: InternetState,
    /// 本次检查的过程记录（状态查询、登录尝试），供界面日志展示。
    pub trace: Vec<String>,
    /// 本轮实际提交过的登录尝试，供上层累计失败次数。
    pub attempts: Vec<LoginAttempt>,
}

/// 外网连通性探测结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum InternetState {
    /// 还没探测过。
    #[default]
    Unknown,
    Online,
    Offline,
}

impl InternetState {
    pub fn label(self) -> &'static str {
        match self {
            InternetState::Unknown => "尚未探测",
            InternetState::Online => "正常",
            InternetState::Offline => "不可用",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LoginAttempt {
    pub portal: Portal,
    pub ok: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// 网络请求没有拿到认证站点的响应，不算一次登录失败。
    Transport,
    /// 本轮失败，下一轮可以重试。
    Retryable,
    /// 需要人工处理（密码错误、账号锁定等），暂停自动重试。
    NeedsAttention,
}

#[derive(Debug)]
pub struct KeepaliveError {
    pub kind: ErrorKind,
    pub message: String,
}

type Result<T> = std::result::Result<T, KeepaliveError>;

impl std::fmt::Display for KeepaliveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for KeepaliveError {}

fn error(message: impl Into<String>) -> KeepaliveError {
    KeepaliveError {
        kind: ErrorKind::Retryable,
        message: message.into(),
    }
}

fn attention(message: impl Into<String>) -> KeepaliveError {
    KeepaliveError {
        kind: ErrorKind::NeedsAttention,
        message: message.into(),
    }
}

fn transport(message: impl Into<String>) -> KeepaliveError {
    KeepaliveError {
        kind: ErrorKind::Transport,
        message: message.into(),
    }
}

/// 请求没有完成时留下失败类别和原因（去掉 URL：登录请求的 query 里带密码）。
fn request_error(error: reqwest::Error) -> KeepaliveError {
    let kind = if error.is_timeout() {
        "超时"
    } else if error.is_dns() {
        "域名解析失败"
    } else if error.is_connect() {
        "无法连接"
    } else {
        "请求失败"
    };
    let detail = error.without_url();
    transport(format!("连接认证站点失败或超时（{kind}：{detail}）。"))
}

fn allowed_url(url: &Url) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && matches!(
            (url.scheme(), url.host_str(), url.port_or_known_default()),
            ("https", Some("net.szu.edu.cn"), Some(443))
                | ("http", Some("172.30.255.42"), Some(80 | 801))
        )
}

fn portal_client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .connect_timeout(Duration::from_secs(5))
        .cookie_store(true)
        .redirect(Policy::none())
        .build()
        .expect("valid HTTP client configuration")
}

fn url_with_params(base: &str, params: &[(String, String)]) -> Result<Url> {
    let mut url = Url::parse(base).map_err(|_| error("认证网址无效。"))?;
    if !allowed_url(&url) {
        return Err(error("已拦截发往非指定认证站点的请求。"));
    }
    url.query_pairs_mut().extend_pairs(params);
    Ok(url)
}

fn response_text(mut response: Response) -> Result<(String, StatusCode, Option<String>)> {
    let status = response.status();
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(1_000_001)
        .read_to_end(&mut bytes)
        .map_err(|error| transport(format!("读取认证站点响应失败：{error}。")))?;
    if bytes.len() > 1_000_000 {
        return Err(error("认证站点响应过大，已停止解析。"));
    }
    Ok((
        String::from_utf8_lossy(&bytes).into_owned(),
        status,
        location,
    ))
}

#[derive(Clone)]
struct PortalHttp {
    client: Client,
}

impl PortalHttp {
    fn new() -> Self {
        Self {
            client: portal_client(),
        }
    }

    fn get(&self, base: &str, params: &[(&str, String)]) -> Result<(String, Url)> {
        self.request(base, params, false)
    }

    fn request(
        &self,
        base: &str,
        params: &[(&str, String)],
        contains_credentials: bool,
    ) -> Result<(String, Url)> {
        let params = params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect::<Vec<_>>();
        let mut url = url_with_params(base, &params)?;
        let mut retried = false;
        for _ in 0..5 {
            if !allowed_url(&url) {
                return Err(error("已拦截跳向非指定认证站点的请求。"));
            }
            let response = self
                .client
                .get(url.clone())
                .header(
                    reqwest::header::USER_AGENT,
                    "Mozilla/5.0 SZUCampusClient/1.0",
                )
                .header(reqwest::header::CACHE_CONTROL, "no-cache")
                .send()
                .map_err(request_error)?;
            let (text, status, location) = response_text(response)?;
            #[cfg(feature = "http-dump")]
            {
                let entry = format!("{status} {} → {text}", redacted_url(&url));
                record_http_dump(entry.clone());
                crate::storage::append_dump(&format!("\n===== {entry}\n"));
            }
            if status.is_redirection() {
                if contains_credentials {
                    return Err(error("认证请求出现重定向；已阻止转发账号信息。"));
                }
                let location = location.ok_or_else(|| error("认证站点重定向缺少目标地址。"))?;
                url = url
                    .join(&location)
                    .map_err(|_| error("认证站点返回了无效重定向。"))?;
                continue;
            }
            if status.is_server_error() && !retried {
                // 门户在会话切换时会短暂返回 5xx，隔一拍重试一次。
                retried = true;
                std::thread::sleep(Duration::from_millis(800));
                continue;
            }
            if !status.is_success() {
                return Err(error(format!(
                    "认证接口返回 HTTP {status}（{}）。",
                    redacted_url(&url)
                )));
            }
            return Ok((text, url));
        }
        Err(error("认证站点重定向次数过多。"))
    }

    fn json(&self, base: &str, params: &[(&str, String)]) -> Result<Value> {
        self.json_with_credentials(base, params, false)
    }

    fn json_credentials(&self, base: &str, params: &[(&str, String)]) -> Result<Value> {
        self.json_with_credentials(base, params, true)
    }

    fn json_with_credentials(
        &self,
        base: &str,
        params: &[(&str, String)],
        contains_credentials: bool,
    ) -> Result<Value> {
        let mut all = vec![
            ("callback", "campus_client".to_owned()),
            (
                "_",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis()
                    .to_string(),
            ),
        ];
        all.extend(params.iter().map(|(k, v)| (*k, v.clone())));
        let (text, _) = self.request(base, &all, contains_credentials)?;
        parse_jsonp(&text)
    }
}

fn parse_jsonp(text: &str) -> Result<Value> {
    let text = text.trim().trim_start_matches('\u{feff}');
    let json_text = if text.starts_with('{') {
        text
    } else {
        let open = text
            .find('(')
            .ok_or_else(|| error("认证接口返回格式无效。"))?;
        let close = text
            .rfind(')')
            .ok_or_else(|| error("认证接口返回格式无效。"))?;
        let name = text[..open].trim();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '.')
            || !text[close + 1..].trim().trim_end_matches(';').is_empty()
        {
            return Err(error("认证接口返回格式无效。"));
        }
        text[open + 1..close].trim()
    };
    let value: Value =
        serde_json::from_str(json_text).map_err(|_| error("认证接口返回的数据不完整。"))?;
    if !value.is_object() {
        return Err(error("认证接口的数据格式不符合预期。"));
    }
    Ok(value)
}

fn value_string(value: &Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_else(|| {
        if value.is_number() {
            value.to_string()
        } else {
            String::new()
        }
    })
}

fn excerpt(source: &str) -> String {
    let text = source.trim();
    let cut = text
        .char_indices()
        .nth(120)
        .map_or(text.len(), |(index, _)| index);
    text[..cut].replace(['\r', '\n', '\t'], " ")
}

fn js_string(source: &str, key: &str) -> Option<String> {
    let mut from = 0;
    while let Some(relative) = source[from..].find(key) {
        let start = from + relative;
        let before_ok = start == 0
            || !source.as_bytes()[start - 1].is_ascii_alphanumeric()
                && source.as_bytes()[start - 1] != b'_'
                && source.as_bytes()[start - 1] != b'$';
        let mut pos = start + key.len();
        let after_ok = source
            .as_bytes()
            .get(pos)
            .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_' && *b != b'$');
        if !before_ok || !after_ok {
            from = start + key.len();
            continue;
        }
        while source
            .as_bytes()
            .get(pos)
            .is_some_and(u8::is_ascii_whitespace)
        {
            pos += 1;
        }
        if !matches!(source.as_bytes().get(pos), Some(b':' | b'=')) {
            from = start + key.len();
            continue;
        }
        pos += 1;
        while source
            .as_bytes()
            .get(pos)
            .is_some_and(u8::is_ascii_whitespace)
        {
            pos += 1;
        }
        let quote = *source.as_bytes().get(pos)?;
        if quote != b'\'' && quote != b'"' {
            return None;
        }
        let value_start = pos + 1;
        let value_end = source.as_bytes()[value_start..]
            .iter()
            .position(|&c| c == quote)?
            + value_start;
        return Some(
            source[value_start..value_end]
                .replace("&amp;", "&")
                .replace("&quot;", "\"")
                .replace("&#39;", "'")
                .trim()
                .to_owned(),
        );
    }
    None
}

fn valid_ip(text: &str) -> bool {
    match text.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => !ip.is_unspecified() && !ip.is_loopback() && !ip.is_multicast(),
        Ok(IpAddr::V6(ip)) => !ip.is_unspecified() && !ip.is_loopback() && !ip.is_multicast(),
        _ => false,
    }
}

fn quote_for_srun(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'~' | b'!' | b'*' | b'\'' | b'(' | b')' => (byte as char).to_string(),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn teaching_config_source(page: &str) -> Option<&str> {
    for (start, _) in page.match_indices("CONFIG") {
        let prefix = page[..start].trim_end();
        let preceding = ["var", "let", "const"].iter().any(|keyword| {
            prefix
                .strip_suffix(keyword)
                .is_some_and(|rest| rest.chars().last().is_none_or(char::is_whitespace))
        });
        let suffix = page[start + "CONFIG".len()..].trim_start();
        if !preceding || !suffix.starts_with('=') {
            continue;
        }
        let suffix = suffix[1..].trim_start();
        if !suffix.starts_with('{') {
            continue;
        }
        let block = &suffix[1..];
        return Some(block.split("</script>").next().unwrap_or(block));
    }
    None
}

fn parse_teaching_config(page: &str) -> Result<Map<String, Value>> {
    let block =
        teaching_config_source(page).ok_or_else(|| error("教学区页面未提供本次连接配置。"))?;
    let ip = js_string(block, "ip").unwrap_or_default();
    let acid = js_string(block, "acid").unwrap_or_default();
    if !valid_ip(&ip) || acid.is_empty() || !acid.chars().all(|c| c.is_ascii_digit()) {
        return Err(error("教学区未返回有效的当前 IP / 接入编号。"));
    }
    Ok(Map::from_iter([
        ("ip".to_owned(), json!(ip)),
        ("ac_id".to_owned(), json!(acid)),
        (
            "nas".to_owned(),
            json!(js_string(block, "nas").unwrap_or_default()),
        ),
    ]))
}

fn parse_status(portal: Portal, data: &Value) -> Option<OnlineStatus> {
    let (ok, account, ip) = if portal == Portal::Teaching {
        let ip = value_string(data.get("online_ip").unwrap_or(&Value::Null));
        let ip = if ip.is_empty() {
            value_string(data.get("user_ip").unwrap_or(&Value::Null))
        } else {
            ip
        };
        (
            data.get("error").and_then(Value::as_str) == Some("ok"),
            value_string(data.get("user_name").unwrap_or(&Value::Null)),
            ip,
        )
    } else {
        let ip = value_string(data.get("v4ip").unwrap_or(&Value::Null));
        let ip = if ip.is_empty() {
            value_string(data.get("v46ip").unwrap_or(&Value::Null))
        } else {
            ip
        };
        let ip = if ip.is_empty() {
            value_string(data.get("ss5").unwrap_or(&Value::Null))
        } else {
            ip
        };
        (
            matches!(data.get("result"), Some(Value::Number(n)) if n.as_i64() == Some(1))
                || data.get("result").and_then(Value::as_bool) == Some(true)
                || data
                    .get("result")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s == "1" || s == "ok"),
            value_string(data.get("uid").unwrap_or(&Value::Null)),
            ip,
        )
    };
    (ok && valid_ip(&ip)).then_some(OnlineStatus {
        portal,
        account,
        ip,
    })
}

#[cfg(feature = "http-dump")]
thread_local! {
    static HTTP_DUMP: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

#[cfg(feature = "http-dump")]
fn record_http_dump(line: String) {
    HTTP_DUMP.with(|dump| dump.borrow_mut().push(line));
}

#[cfg(feature = "http-dump")]
fn take_http_dump() -> Vec<String> {
    HTTP_DUMP.with(|dump| std::mem::take(&mut *dump.borrow_mut()))
}

/// 认证请求的 query 里可能直接带密码，写进日志前先盖掉。
fn redacted_url(url: &Url) -> String {
    const SECRET_PARAMS: [&str; 5] = ["user_password", "upass", "password", "passwd", "DDDDD"];
    let mut copy = url.clone();
    let pairs = copy
        .query_pairs()
        .map(|(key, value)| {
            let value = if SECRET_PARAMS.contains(&key.as_ref()) {
                "***".into()
            } else {
                value.into_owned()
            };
            (key.into_owned(), value)
        })
        .collect::<Vec<_>>();
    copy.query_pairs_mut().clear().extend_pairs(pairs);
    copy.to_string()
}

fn auth_failure(data: &Value) -> KeepaliveError {
    let mut fragments = Vec::new();
    for key in [
        "error_msg",
        "msg",
        "suc_msg",
        "error",
        "res",
        "ret_code",
        "ecode",
    ] {
        if let Some(value) = data.get(key) {
            let value = value_string(value);
            if !value.is_empty() && value != "ok" {
                fragments.push(value);
            }
        }
    }
    let text = fragments.join(" ");
    for (code, meaning) in [
        ("E2531", "用户不存在"),
        ("E2533", "密码错误次数超限"),
        ("E2534", "认证系统暂时禁用该连接"),
        ("E2535", "认证系统已禁用"),
        ("E2536", "授权已过期"),
        ("E2553", "账号或密码错误"),
        ("E2606", "用户已禁用"),
        ("E2607", "产品已禁用"),
        ("E2611", "设备与账号绑定不匹配"),
    ] {
        if text.to_uppercase().contains(code) {
            return attention(format!("{code}：{meaning}；自动重试已暂停。"));
        }
    }
    let lower = text.to_lowercase();
    if [
        "password",
        "passwd",
        "captcha",
        "密码",
        "验证码",
        "账号不存在",
        "用户不存在",
        "账户锁定",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        return attention("认证提示账号、密码或验证问题；自动重试已暂停。请到认证网页确认。");
    }
    error("认证失败；本轮不会重复提交密码。")
}

fn meta_redirect(page: &str, page_url: &Url) -> Option<Result<Url>> {
    let lower = page.to_ascii_lowercase();
    let mut offset = 0;
    while let Some(relative) = lower[offset..].find("<meta") {
        let start = offset + relative;
        let end = lower[start..].find('>')? + start;
        let tag = &page[start..end];
        let lower_tag = &lower[start..end];
        let mut content_at = 0;
        while let Some(relative) = lower_tag[content_at..].find("content") {
            let key = content_at + relative;
            let mut pos = key + "content".len();
            while tag.as_bytes().get(pos).is_some_and(u8::is_ascii_whitespace) {
                pos += 1;
            }
            if tag.as_bytes().get(pos) != Some(&b'=') {
                content_at = key + "content".len();
                continue;
            }
            pos += 1;
            while tag.as_bytes().get(pos).is_some_and(u8::is_ascii_whitespace) {
                pos += 1;
            }
            let quote = *tag.as_bytes().get(pos)?;
            if quote != b'\'' && quote != b'"' {
                content_at = key + "content".len();
                continue;
            }
            let value_start = pos + 1;
            let value_end = tag.as_bytes()[value_start..]
                .iter()
                .position(|&value| value == quote)?
                + value_start;
            let content = &tag[value_start..value_end];
            let lower_content = content.to_ascii_lowercase();
            if let Some(url_at) = lower_content.find("url=") {
                let target = content[url_at + 4..].trim();
                if !target.is_empty() {
                    return Some(
                        page_url
                            .join(target)
                            .map_err(|_| error("教学区跳转地址无效。")),
                    );
                }
            }
            content_at = value_end;
        }
        offset = end + 1;
    }
    None
}

fn teaching_discover(http: &PortalHttp) -> Result<(Map<String, Value>, String, Url)> {
    let (mut page, mut page_url) = http.get(&(TEACHING.to_owned() + "/"), &[])?;
    for _ in 0..3 {
        if teaching_config_source(&page).is_some() {
            return Ok((parse_teaching_config(&page)?, page, page_url));
        }
        let target = if let Some(target) = meta_redirect(&page, &page_url) {
            target?
        } else {
            Url::parse(&(TEACHING.to_owned() + "/srun_portal_pc")).unwrap()
        };
        if !allowed_url(&target) {
            return Err(error("已拦截跳向非指定教学区页面的请求。"));
        }
        (page, page_url) = http.get(target.as_str(), &[])?;
    }
    Err(error("无法从教学区页面取得当前接入配置。"))
}

fn teaching_status(http: &PortalHttp) -> Result<Option<OnlineStatus>> {
    let data = http.json(&(TEACHING.to_owned() + "/cgi-bin/rad_user_info"), &[])?;
    Ok(parse_status(Portal::Teaching, &data))
}

fn teaching_script_source(page: &str) -> Option<&str> {
    let mut rest = page;
    while let Some(relative) = rest.find("<script") {
        rest = &rest[relative + "<script".len()..];
        let end = rest.find('>')?;
        let attributes = &rest[..end];
        if let Some(relative) = attributes.find("src=") {
            let value = attributes[relative + 4..].trim_start_matches([' ', '\'', '"']);
            let end = value.find(['\'', '"', ' ', '>']).unwrap_or(value.len());
            if value[..end].contains("creater.js") {
                return Some(&value[..end]);
            }
        }
        rest = &rest[end + 1..];
    }
    None
}

fn teaching_crypto_flag(source: &str) -> Option<bool> {
    for (start, _) in source.match_indices("cryptography") {
        let before_ok = start == 0
            || !source.as_bytes()[start - 1].is_ascii_alphanumeric()
                && source.as_bytes()[start - 1] != b'_'
                && source.as_bytes()[start - 1] != b'$';
        if !before_ok {
            continue;
        }
        let suffix = source[start + "cryptography".len()..].trim_start();
        if let Some(value) = suffix.strip_prefix(':').map(str::trim_start) {
            if value.starts_with("true") {
                return Some(true);
            }
            if value.starts_with("false") {
                return Some(false);
            }
        }
    }
    None
}

fn teaching_login(http: &PortalHttp, username: &str, password: &str) -> Result<()> {
    let (mut config, page, page_url) = teaching_discover(http)?;
    let src = teaching_script_source(&page)
        .ok_or_else(|| error("教学区页面缺少密码处理配置，未提交登录。"))?;
    let creator_url = page_url
        .join(src)
        .map_err(|_| error("教学区密码配置地址无效。"))?;
    let (creator, _) = http.get(creator_url.as_str(), &[])?;
    let crypto = teaching_crypto_flag(&creator)
        .ok_or_else(|| error("教学区密码处理配置已变化，请使用网页登录。"))?;

    let ip = value_string(config.get("ip").unwrap());
    let challenge = http.json(
        &(TEACHING.to_owned() + "/cgi-bin/get_challenge"),
        &[("username", username.to_owned()), ("ip", ip)],
    )?;
    let token = challenge
        .get("challenge")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| auth_failure(&challenge))?
        .to_owned();
    if challenge.get("error").and_then(Value::as_str) != Some("ok") {
        return Err(auth_failure(&challenge));
    }
    if let Some(client_ip) = challenge
        .get("client_ip")
        .and_then(Value::as_str)
        .filter(|ip| valid_ip(ip))
    {
        config.insert("ip".to_owned(), json!(client_ip));
    }
    let mut auth_password = password.to_owned();
    if crypto {
        auth_password = BASE64.encode(quote_for_srun(password).as_bytes());
    }
    let params = srun_parameters(username, &auth_password, &config, &token);
    let query_params = params
        .iter()
        .map(|(key, value)| (key.as_str(), value.clone()))
        .collect::<Vec<_>>();
    let result = http.json_credentials(
        &(TEACHING.to_owned() + "/cgi-bin/srun_portal"),
        &query_params,
    )?;
    if result.get("error").and_then(Value::as_str) != Some("ok") {
        return Err(auth_failure(&result));
    }
    Ok(())
}

fn srun_parameters(
    username: &str,
    password: &str,
    config: &Map<String, Value>,
    token: &str,
) -> Vec<(String, String)> {
    let ip = value_string(config.get("ip").unwrap());
    let acid = value_string(config.get("ac_id").unwrap());
    let digest = {
        let mut mac = Hmac::<Md5>::new_from_slice(token.as_bytes()).unwrap();
        mac.update(password.as_bytes());
        format!("{:x}", mac.finalize().into_bytes())
    };
    let info_json = format!(
        "{{\"username\":{},\"password\":{},\"ip\":{},\"acid\":{},\"enc_ver\":\"srun_bx1\"}}",
        serde_json::to_string(username).unwrap(),
        serde_json::to_string(password).unwrap(),
        serde_json::to_string(&ip).unwrap(),
        serde_json::to_string(&acid).unwrap(),
    );
    let info = srun_encode(&info_json, token);
    let checksum_source = [username, &digest, &acid, &ip, "200", "1", &info]
        .iter()
        .map(|value| format!("{token}{value}"))
        .collect::<String>();
    let mut sha = Sha1::new();
    sha.update(checksum_source.as_bytes());
    let checksum = format!("{:x}", sha.finalize());
    vec![
        ("action".into(), "login".into()),
        ("username".into(), username.into()),
        ("password".into(), format!("{{MD5}}{digest}")),
        ("os".into(), "Windows NT".into()),
        ("name".into(), "Windows".into()),
        (
            "nas_ip".into(),
            value_string(config.get("nas").unwrap_or(&Value::Null)),
        ),
        ("double_stack".into(), "0".into()),
        ("chksum".into(), checksum),
        ("info".into(), info),
        ("ac_id".into(), acid),
        ("ip".into(), ip),
        ("n".into(), "200".into()),
        ("type".into(), "1".into()),
    ]
}

fn srun_encode(text: &str, token: &str) -> String {
    let units = text.encode_utf16().collect::<Vec<_>>();
    if units.is_empty() {
        return String::new();
    }
    let mut words = units
        .chunks(4)
        .map(|chunk| {
            chunk
                .iter()
                .enumerate()
                .fold(0u32, |word, (i, value)| word | ((*value as u32) << (i * 8)))
        })
        .collect::<Vec<_>>();
    words.push(units.len() as u32);
    let mut key = token
        .encode_utf16()
        .collect::<Vec<_>>()
        .chunks(4)
        .map(|chunk| {
            chunk
                .iter()
                .enumerate()
                .fold(0u32, |word, (i, value)| word | ((*value as u32) << (i * 8)))
        })
        .collect::<Vec<_>>();
    key.resize(key.len().max(4), 0);
    let n = words.len() - 1;
    let mut z = words[n];
    let mut sum = 0u32;
    for _ in 0..(6 + 52 / words.len()) {
        sum = sum.wrapping_add(0x9E3779B9);
        let e = (sum >> 2) & 3;
        for p in 0..=n {
            let y = if p < n { words[p + 1] } else { words[0] };
            let mix = (z >> 5) ^ (y << 2);
            let mix = mix.wrapping_add((y >> 3) ^ (z << 4) ^ (sum ^ y));
            let mix = mix.wrapping_add(key[(p & 3) ^ (e as usize)] ^ z);
            z = words[p].wrapping_add(mix);
            words[p] = z;
        }
    }
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    let alphabet = "LVoJPiCN2R8G90yg+hmFHuacZ1OWMnrsSTXkYpUq/3dlbfKwv6xztjI7DeBE45QA";
    let standard = BASE64.encode(bytes);
    let encoded = standard
        .bytes()
        .map(|b| {
            if b == b'=' {
                '='
            } else {
                let index = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
                    .iter()
                    .position(|&v| v == b)
                    .unwrap();
                alphabet.as_bytes()[index] as char
            }
        })
        .collect::<String>();
    format!("{{SRBX1}}{encoded}")
}

fn dorm_discover(http: &PortalHttp) -> Result<Map<String, Value>> {
    let (page, final_url) = http.get(&(DORM.to_owned() + "/a79.htm"), &[])?;
    let query = final_url.query_pairs().into_owned().collect::<Vec<_>>();
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| {
                query
                    .iter()
                    .find(|(name, value)| name == key && !value.is_empty())
                    .map(|(_, value)| value.clone())
            })
            .unwrap_or_default()
    };
    let ip = ["wlanuserip", "client_ip", "userip", "ip"]
        .iter()
        .find_map(|key| {
            query
                .iter()
                .find(|(name, value)| name == key && !value.is_empty())
                .map(|(_, value)| value.clone())
        })
        .or_else(|| js_string(&page, "v46ip"))
        .or_else(|| js_string(&page, "ss5"))
        .unwrap_or_default();
    if !valid_ip(&ip) {
        return Err(error("宿舍区页面没有提供有效的当前 IP。"));
    }
    let mac = ["wlanusermac", "usermac", "umac", "mac"]
        .iter()
        .find_map(|key| {
            query
                .iter()
                .find(|(name, value)| name == key && !value.is_empty())
                .map(|(_, value)| value.clone())
        })
        .or_else(|| js_string(&page, "ss4"))
        .unwrap_or_else(|| "000000000000".into())
        .replace([':', '-'], "");
    let acip = pick(&["wlanacip", "acip", "nasip"]);
    let encoded = |s: &str| BASE64.encode(s.as_bytes());
    let params = vec![
        ("program_index", String::new()),
        (
            "wlan_vlan_id",
            js_string(&page, "vlanid").unwrap_or_else(|| "0".into()),
        ),
        ("wlan_user_ip", encoded(&ip)),
        ("wlan_user_ipv6", String::new()),
        ("wlan_user_ssid", pick(&["ssid", "essid"])),
        ("wlan_user_areaid", String::new()),
        ("wlan_ac_ip", encoded(&acip)),
        ("wlan_ap_mac", "000000000000".into()),
        ("gw_id", "000000000000".into()),
    ];
    let params = params.into_iter().collect::<Vec<_>>();
    let config = http.json(
        &(DORM.to_owned() + ":801/eportal/portal/page/loadConfig"),
        &params
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect::<Vec<_>>(),
    )?;
    let config = config
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| error("宿舍区没有返回有效登录配置。"))?;
    if config.get("login_method").is_none() {
        return Err(error("宿舍区没有返回有效登录方式。"));
    }
    Ok(Map::from_iter([
        ("ip".into(), json!(ip)),
        ("mac".into(), json!(mac)),
        ("acip".into(), json!(acip)),
        ("acname".into(), json!(pick(&["wlanacname"]))),
        ("config".into(), json!(config)),
    ]))
}

fn dorm_status(http: &PortalHttp) -> Result<Option<OnlineStatus>> {
    let data = http.json(&(DORM.to_owned() + "/drcom/chkstatus"), &[])?;
    Ok(parse_status(Portal::Dorm, &data))
}

fn dorm_login(http: &PortalHttp, username: &str, password: &str) -> Result<()> {
    let found = dorm_discover(http)?;
    let config = found.get("config").unwrap();
    let method = config
        .get("login_method")
        .and_then(Value::as_i64)
        .or_else(|| {
            config
                .get("login_method")
                .and_then(Value::as_str)
                .and_then(|s| s.parse().ok())
        })
        .ok_or_else(|| error("宿舍区登录方式无效。"))?;
    let mut params: Vec<(String, String)> = vec![
        ("terminal_type".into(), "1".into()),
        ("lang".into(), "zh-cn".into()),
    ];
    let endpoint = if method == 0 {
        let md5_enabled = value_string(config.get("en_md5").unwrap_or(&Value::Null)) == "1";
        let auth_password = if md5_enabled {
            let (source, _) = http.get(&(DORM.to_owned() + "/a43.js"), &[])?;
            let pid =
                js_string(&source, "PID").ok_or_else(|| error("宿舍区密码摘要配置无法读取。"))?;
            let calg =
                js_string(&source, "CALG").ok_or_else(|| error("宿舍区密码摘要配置无法读取。"))?;
            format!(
                "{:x}{calg}{pid}",
                Md5::digest(format!("{pid}{password}{calg}").as_bytes())
            )
        } else {
            password.to_owned()
        };
        params.extend([
            ("DDDDD".into(), username.into()),
            ("upass".into(), auth_password),
            ("0MKKey".into(), "123456".into()),
            ("R1".into(), String::new()),
            ("R2".into(), if md5_enabled { "1" } else { "" }.into()),
            ("R3".into(), "0".into()),
            ("R6".into(), "0".into()),
            ("para".into(), "00".into()),
            ("v6ip".into(), String::new()),
        ]);
        DORM.to_owned() + "/drcom/login"
    } else if method == 1 || method == 9 {
        let version = match config
            .get("jsVersion")
            .map(value_string)
            .filter(|version| !version.is_empty())
        {
            Some(version) => version,
            None => {
                let (source, url) = http.get(&(DORM.to_owned() + "/a59.js"), &[])?;
                js_string(&source, "jsVersion").ok_or_else(|| {
                    error(format!(
                        "宿舍区未返回当前页面协议版本（login_method={method}，{url} 返回：{}）。",
                        excerpt(&source)
                    ))
                })?
            }
        };
        let mut account = username.to_owned();
        let account_prefix = config
            .get("account_prefix")
            .map(value_string)
            .unwrap_or_else(|| "1".into());
        if account_prefix == "1" {
            account = format!(
                "{}{}",
                if value_string(config.get("custom_perceive").unwrap_or(&Value::Null)) == "1" {
                    ",b,"
                } else {
                    ",0,"
                },
                username
            );
        }
        params.extend([
            ("login_method".into(), method.to_string()),
            ("user_account".into(), account),
            ("user_password".into(), password.into()),
            (
                "wlan_user_ip".into(),
                value_string(found.get("ip").unwrap()),
            ),
            ("wlan_user_ipv6".into(), String::new()),
            (
                "wlan_user_mac".into(),
                value_string(found.get("mac").unwrap()),
            ),
            (
                "wlan_ac_ip".into(),
                value_string(found.get("acip").unwrap()),
            ),
            (
                "wlan_ac_name".into(),
                value_string(found.get("acname").unwrap()),
            ),
            ("jsVersion".into(), version),
        ]);
        DORM.to_owned() + ":801/eportal/portal/login"
    } else {
        return Err(error(format!(
            "宿舍区登录方式 {method} 尚未适配，请使用认证网页。"
        )));
    };
    let query_params = params
        .iter()
        .map(|(key, value)| (key.as_str(), value.clone()))
        .collect::<Vec<_>>();
    let result = http.json_credentials(&endpoint, &query_params)?;
    let success = matches!(result.get("result"), Some(Value::Number(n)) if n.as_i64() == Some(1))
        || result
            .get("result")
            .and_then(Value::as_str)
            .is_some_and(|s| s == "1" || s == "ok");
    if !success {
        return Err(auth_failure(&result));
    }
    Ok(())
}

pub fn check(
    settings: &Settings,
    allow_login: bool,
    stopped: &AtomicBool,
    login_order: &[Portal],
    wait_for_network: bool,
) -> Result<(CheckResult, Vec<String>, Vec<LoginAttempt>)> {
    #[cfg_attr(not(feature = "http-dump"), allow(unused_mut))]
    let mut outcome = check_inner(
        settings,
        allow_login,
        stopped,
        login_order,
        wait_for_network,
    );
    #[cfg(feature = "http-dump")]
    if let Ok((_, trace, _)) = &mut outcome {
        trace.append(&mut take_http_dump());
    }
    outcome
}

fn check_inner(
    settings: &Settings,
    allow_login: bool,
    stopped: &AtomicBool,
    login_order: &[Portal],
    wait_for_network: bool,
) -> Result<(CheckResult, Vec<String>, Vec<LoginAttempt>)> {
    let mut trace = Vec::new();
    let mut attempts = Vec::new();
    if stopped.load(Ordering::Relaxed) {
        return Err(error("已停止。"));
    }
    let teaching_http = PortalHttp::new();
    let dorm_http = PortalHttp::new();
    let selected = settings.mode.portals();
    let mut retry = 0usize;
    let (available, online) = loop {
        let mut available = Vec::new();
        let mut online = Vec::new();
        let mut transport_only = true;
        for &portal in &selected {
            if stopped.load(Ordering::Relaxed) {
                return Err(error("已停止。"));
            }
            let result = match portal {
                Portal::Teaching => teaching_status(&teaching_http),
                Portal::Dorm => dorm_status(&dorm_http),
            };
            match result {
                Ok(status) => {
                    transport_only = false;
                    available.push(portal);
                    if let Some(status) = status {
                        trace.push(format!(
                            "{}：在线用户 {}，IP {}",
                            portal.name(),
                            status.account,
                            status.ip
                        ));
                        online.push(status);
                    } else {
                        trace.push(format!("{}：当前未发现在线记录。", portal.name()));
                    }
                }
                Err(problem) => {
                    if problem.kind != ErrorKind::Transport {
                        transport_only = false;
                    }
                    trace.push(format!("{}：状态查询失败：{problem}", portal.name()));
                }
            }
        }
        if !available.is_empty()
            || !wait_for_network
            || !transport_only
            || retry == WAKE_RETRY_DELAYS.len()
        {
            break (available, online);
        }
        let delay = WAKE_RETRY_DELAYS[retry];
        trace.push(format!(
            "认证站点尚未就绪，{} 秒后重试（{}/{}）。",
            delay.as_secs(),
            retry + 1,
            WAKE_RETRY_DELAYS.len()
        ));
        retry += 1;
        if !sleep_unless_stopped(delay, stopped) {
            return Err(error("已停止。"));
        }
    };
    // 状态接口按请求来源返回本机会话；借道别的设备（热点共享）时同样说明本机
    // 已有可用出口，所以只要有记录就当在线，不再区分这条会话是不是本机登录的。
    if let Some(status) = online.first() {
        return Ok((
            CheckResult {
                state: CheckState::Online,
                message: format!("本机已有在线会话（IP {}）。", status.ip),
                portal: Some(status.portal),
                account: status.account.clone(),
                ip: status.ip.clone(),
            },
            trace,
            attempts,
        ));
    }
    if !allow_login {
        return Ok((
            CheckResult {
                state: if available.is_empty() {
                    CheckState::Unreachable
                } else {
                    CheckState::Offline
                },
                message: "未发现当前账号的在线记录。".into(),
                portal: None,
                account: String::new(),
                ip: String::new(),
            },
            trace,
            attempts,
        ));
    }
    if allow_login && (settings.username.is_empty() || settings.password.is_empty()) {
        return Ok((
            CheckResult {
                state: CheckState::NeedsAttention,
                message: "请输入账号密码后再开始保活。".into(),
                portal: None,
                account: String::new(),
                ip: String::new(),
            },
            trace,
            attempts,
        ));
    }
    let had_available = !available.is_empty();
    for portal in available {
        if stopped.load(Ordering::Relaxed) {
            return Err(error("已停止。"));
        }
        if !login_order.contains(&portal) {
            trace.push(format!("{}：本轮跳过登录（冷却中）。", portal.name()));
            continue;
        }
        let login = match portal {
            Portal::Teaching => {
                teaching_login(&teaching_http, &settings.username, &settings.password)
            }
            Portal::Dorm => dorm_login(&dorm_http, &settings.username, &settings.password),
        };
        if let Err(problem) = login {
            trace.push(format!("{} 登录未完成：{problem}", portal.name()));
            if problem.kind != ErrorKind::Transport {
                attempts.push(LoginAttempt { portal, ok: false });
            }
            if problem.kind == ErrorKind::NeedsAttention {
                return Ok((
                    CheckResult {
                        state: CheckState::NeedsAttention,
                        message: problem.to_string(),
                        portal: Some(portal),
                        account: String::new(),
                        ip: String::new(),
                    },
                    trace,
                    attempts,
                ));
            }
            continue;
        }
        let mut reason = String::from("在线状态接口没有返回在线记录");
        let mut transport_only = true;
        for _ in 0..3 {
            for _ in 0..10 {
                if stopped.load(Ordering::Relaxed) {
                    return Err(error("已停止。"));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let status = match portal {
                Portal::Teaching => teaching_status(&teaching_http),
                Portal::Dorm => dorm_status(&dorm_http),
            };
            match status {
                Ok(Some(status)) => {
                    attempts.push(LoginAttempt { portal, ok: true });
                    return Ok((
                        CheckResult {
                            state: CheckState::Online,
                            message: "登录成功。".into(),
                            portal: Some(portal),
                            account: status.account,
                            ip: status.ip,
                        },
                        trace,
                        attempts,
                    ));
                }
                Ok(None) => {
                    transport_only = false;
                    reason = String::from("在线状态接口没有返回在线记录");
                }
                Err(problem) => {
                    if problem.kind != ErrorKind::Transport {
                        transport_only = false;
                    }
                    reason = format!("在线状态查询失败：{problem}");
                }
            }
        }
        trace.push(format!(
            "{} 未能通过在线接口确认登录结果（{reason}）。",
            portal.name()
        ));
        if !transport_only {
            attempts.push(LoginAttempt { portal, ok: false });
        }
    }
    Ok((
        CheckResult {
            state: if had_available {
                CheckState::Offline
            } else {
                CheckState::Unreachable
            },
            message: "未能确认登录结果；请检查网络或打开认证网页。".into(),
            portal: None,
            account: String::new(),
            ip: String::new(),
        },
        trace,
        attempts,
    ))
}

fn internet_probe() -> InternetState {
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(4))
        .connect_timeout(Duration::from_secs(2))
        .redirect(Policy::none())
        .build()
        .expect("valid connectivity probe client");
    for (url, expected, body) in [
        (
            "http://www.msftconnecttest.com/connecttest.txt",
            StatusCode::OK,
            b"Microsoft Connect Test".as_slice(),
        ),
        (
            "http://firefox-portal-detection.com/generate_204",
            StatusCode::NO_CONTENT,
            b"".as_slice(),
        ),
    ] {
        if let Ok(mut response) = client.get(url).send()
            && response.status() == expected
        {
            let mut bytes = Vec::new();
            if response
                .by_ref()
                .take(body.len() as u64 + 1)
                .read_to_end(&mut bytes)
                .is_ok()
                && bytes == body
            {
                return InternetState::Online;
            }
        }
    }
    InternetState::Offline
}

/// 平台事件往往连着来（一次重连会依次触发链路、地址、路由多次变化，唤醒后的
/// 事件也会分散在几秒里）：从第一个事件起攒 10 秒，窗口内的事件合并成一次提前检查。
const EVENT_SETTLE: Duration = Duration::from_secs(10);

/// 唤醒或网络变化后的检查在认证站点完全没有响应时的退避间隔：
/// 线性增大到 20 秒后保持，到 20 秒档最多再重试 2 次（连同 20 秒档共 6 次重试）。
const WAKE_RETRY_DELAYS: [Duration; 6] = [
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(15),
    Duration::from_secs(20),
    Duration::from_secs(20),
    Duration::from_secs(20),
];

fn manual_check(check_now: Option<&AtomicBool>) -> bool {
    check_now.is_some_and(|signal| signal.swap(false, Ordering::Relaxed))
}

/// 等一段时间；中途被要求停止就立刻返回 false。
fn sleep_unless_stopped(duration: Duration, stopped: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    while !stopped.load(Ordering::Relaxed) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
    false
}

fn sleep_until_check(
    interval: Duration,
    stopped: &AtomicBool,
    check_now: Option<&AtomicBool>,
) -> Option<WakeCause> {
    let start = Instant::now();
    let deadline = start + interval;
    let mut pending: Option<events::Wake> = None;
    let mut settle_at: Option<Instant> = None;
    let mut previous_mono = start;
    let mut previous_wall = SystemTime::now();
    while !stopped.load(Ordering::Relaxed) {
        if manual_check(check_now) {
            return Some(WakeCause::Manual);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Some(match pending {
                Some(wake) => WakeCause::Event(wake),
                None => WakeCause::Interval,
            });
        }
        std::thread::sleep(remaining.min(Duration::from_millis(500)));
        if stopped.load(Ordering::Relaxed) {
            return None;
        }
        if manual_check(check_now) {
            return Some(WakeCause::Manual);
        }
        if let Some(wake) = events::take_wake() {
            pending = Some(pending.map_or(wake, |pending| pending.merge(wake)));
            settle_at.get_or_insert_with(|| Instant::now() + EVENT_SETTLE);
        }
        // 休眠期间单调钟不走、墙钟照走，两者差值突然变大就说明系统刚睡醒。
        let mono = Instant::now();
        let wall = SystemTime::now();
        if wall.duration_since(previous_wall).unwrap_or_default()
            > mono.duration_since(previous_mono) + Duration::from_secs(20)
        {
            pending = Some(pending.unwrap_or_default().merge(events::Wake::RESUME));
            settle_at.get_or_insert_with(|| Instant::now() + EVENT_SETTLE);
        }
        previous_mono = mono;
        previous_wall = wall;
        if let (Some(wake), Some(at)) = (pending, settle_at)
            && Instant::now() >= at
        {
            return Some(WakeCause::Event(wake));
        }
    }
    None
}

pub fn wait_for_next_check(
    interval: Duration,
    stopped: &AtomicBool,
    check_now: &AtomicBool,
) -> Option<WakeCause> {
    sleep_until_check(interval, stopped, Some(check_now))
}

pub fn check_once(
    settings: &Settings,
    allow_login: bool,
    stopped: &AtomicBool,
    login_order: &[Portal],
    wait_for_network: bool,
) -> std::result::Result<CheckSnapshot, KeepaliveError> {
    let (result, trace, attempts) = check(
        settings,
        allow_login,
        stopped,
        login_order,
        wait_for_network,
    )?;
    if stopped.load(Ordering::Relaxed) {
        return Err(error("已停止。"));
    }
    let internet_state = internet_probe();
    Ok(CheckSnapshot {
        result,
        internet_state,
        trace,
        attempts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xencode_matches_portal_known_vectors() {
        let token = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            srun_encode("test-password", token),
            "{SRBX1}nDmE/0mHmQrfhBeNLI948ZLMVRt="
        );
        assert_eq!(srun_encode("密码🔑", token), "{SRBX1}FK5VYHqZKUZ=");
    }

    #[test]
    fn teaching_srun_parameters_match_vendor_protocol() {
        let config = Map::from_iter([
            ("ip".into(), json!("172.31.1.2")),
            ("ac_id".into(), json!("12")),
            ("nas".into(), json!("")),
        ]);
        let params = srun_parameters(
            "test",
            "test-password",
            &config,
            "0123456789abcdef0123456789abcdef",
        );
        let value = |key: &str| {
            params
                .iter()
                .find(|(name, _)| name == key)
                .unwrap()
                .1
                .as_str()
        };
        assert_eq!(value("password"), "{MD5}7da7d72e92213fc0f6a611e30401dea0");
        assert_eq!(
            value("info"),
            "{SRBX1}o5RKrtnDRJDQRkB3J+xbTO+C48F4KXh81M3yezU/vIOcrnlgoacNRlOZyi+4VCiYDw63IFlqhUjrHtUlmR4svji4CdZX1TDnvvbxmMhVbzdVZeYX6IIpILxPI1SQIefBKT2KGbM4qT+="
        );
        assert_eq!(value("chksum"), "d18cd07528230b6a4f198bc8b357440cc6ba965b");
    }

    #[test]
    fn srun_password_quoting_matches_javascript_encode_uri_component() {
        assert_eq!(
            quote_for_srun("a b+c~!*'()汉字"),
            "a%20b%2Bc~!*'()%E6%B1%89%E5%AD%97"
        );
    }

    #[test]
    fn jsonp_requires_single_json_object_wrapper() {
        assert_eq!(
            parse_jsonp(" cb_1({\"error\":\"ok\"}); ").unwrap()["error"],
            "ok"
        );
        assert!(parse_jsonp("cb({}); alert(1)").is_err());
    }

    #[test]
    fn online_status_requires_success_and_valid_ip() {
        assert!(
            parse_status(
                Portal::Teaching,
                &json!({"error":"ok","user_name":"test","online_ip":"172.31.1.2"})
            )
            .is_some()
        );
        assert!(
            parse_status(
                Portal::Teaching,
                &json!({"error":"ok","user_name":"test","online_ip":"127.0.0.1"})
            )
            .is_none()
        );
        assert!(
            parse_status(
                Portal::Dorm,
                &json!({"result":1,"uid":"test","v4ip":"172.31.1.2"})
            )
            .is_some()
        );
    }

    #[test]
    fn online_status_requires_valid_ip() {
        assert!(
            parse_status(
                Portal::Dorm,
                &json!({"result":1,"uid":"6220012345","v4ip":"172.30.34.70"})
            )
            .is_some()
        );
        assert!(
            parse_status(
                Portal::Dorm,
                &json!({"result":1,"uid":"6220012345","v4ip":"10.0.0.1"})
            )
            .is_some()
        );
        assert!(
            parse_status(
                Portal::Dorm,
                &json!({"result":0,"uid":"x","v4ip":"172.30.34.70"})
            )
            .is_none()
        );
    }

    #[test]
    fn second_instance_is_refused() {
        let first = instance::acquire().expect("应拿到实例锁");
        assert!(instance::acquire().is_none(), "第二个实例应该被拒绝");
        drop(first);
        assert!(instance::acquire().is_some(), "锁释放后应能再次拿到");
    }

    #[test]
    fn endpoint_allowlist_is_exact() {
        assert!(allowed_url(&Url::parse("https://net.szu.edu.cn/").unwrap()));
        assert!(!allowed_url(
            &Url::parse("https://net.szu.edu.cn.evil.example/").unwrap()
        ));
        assert!(!allowed_url(
            &Url::parse("https://user:pw@net.szu.edu.cn/").unwrap()
        ));
    }
}

#[cfg(test)]
mod ipc_tests {
    use std::time::Duration;

    use crate::ipc::{Client, Server};
    use crate::session::{Command, Session, State};

    fn recv_within(client: &Client) -> State {
        smol::block_on(async {
            let received = smol::future::or(async { client.states.recv().await.ok() }, async {
                smol::Timer::after(Duration::from_secs(5)).await;
                None
            })
            .await;
            received.expect("5 秒内应当收到状态").as_ref().clone()
        })
    }

    #[test]
    fn engine_and_client_exchange_state() {
        let session = Session::start();
        let server = std::sync::Arc::new(Server::bind().expect("绑定端口"));
        server.spawn(session.sender());
        let changes = session.changes.clone();
        let broadcast = server.clone();
        std::thread::spawn(move || {
            while let Ok(state) = changes.recv_blocking() {
                broadcast.publish(state);
            }
        });

        let client = Client::connect().expect("连上引擎");
        let first = recv_within(&client);
        assert_eq!(first.logs.len(), 1, "连上就收到当前状态");
        assert_eq!(first.version, crate::VERSION, "状态里带引擎版本");

        client
            .send(Command::Note("来自界面".to_owned()))
            .expect("命令要发得出去");
        let mut found = false;
        for _ in 0..5 {
            let state = recv_within(&client);
            if state.logs.last().map(|entry| entry.text.as_str()) == Some("来自界面") {
                found = true;
                break;
            }
        }
        assert!(found, "界面发的命令应当回到状态里");
    }
}
