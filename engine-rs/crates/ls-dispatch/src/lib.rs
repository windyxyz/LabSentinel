//! ls-dispatch（T-329/L2）：告警渠道派发的 Rust 等价实现。
//!
//! 与 Python `alerts.py` 语义对齐：
//! - 厂商渠道域名白名单 + 强制 https + 不跟随重定向；业务码判定（errcode=0 等）
//! - 静默匹配 / 渠道过滤 / 投递记录（alert_deliveries）/ 重试退避 / 死信
//! - 每渠道令牌桶（20/min）+ 溢出摘要（T-305）
//! - 通用 Webhook HMAC 签名（LS_WEBHOOK_SECRET）

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};
// T-329：邮件渠道（Transport trait 供 SmtpTransport::send）
use lettre::Transport;

pub mod mqtt;

/// Bark 默认官方推送服务地址（LS-010）。
pub const DEFAULT_BARK_SERVER: &str = "https://api.day.app";

/// 渠道名（与 Python ch.name 一致，LS-010 新增 Bark）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Channel {
    Wecom,
    Dingtalk,
    Feishu,
    Serverchan,
    Pushplus,
    Qmsg,
    Email,
    Webhook,
    Bark,
}

impl Channel {
    pub fn name(self) -> &'static str {
        match self {
            Channel::Wecom => "wecom",
            Channel::Dingtalk => "dingtalk",
            Channel::Feishu => "feishu",
            Channel::Serverchan => "serverchan",
            Channel::Pushplus => "pushplus",
            Channel::Qmsg => "qmsg",
            Channel::Email => "email",
            Channel::Webhook => "webhook",
            Channel::Bark => "bark",
        }
    }
    pub fn all() -> [Channel; 9] {
        [
            Channel::Wecom,
            Channel::Dingtalk,
            Channel::Feishu,
            Channel::Serverchan,
            Channel::Pushplus,
            Channel::Qmsg,
            Channel::Email,
            Channel::Webhook,
            Channel::Bark,
        ]
    }
    /// 允许的 host（空 = 由配置 URL 白名单/防 SSRF 校验）
    pub fn allowed_hosts(self) -> &'static [&'static str] {
        match self {
            Channel::Wecom => &["qyapi.weixin.qq.com"],
            Channel::Dingtalk => &["oapi.dingtalk.com"],
            Channel::Feishu => &["open.feishu.cn"],
            Channel::Serverchan => &["sctapi.ftqq.com"],
            Channel::Pushplus => &["www.pushplus.plus"],
            Channel::Qmsg => &["qmsg.zendee.cn"],
            Channel::Email => &[],
            Channel::Webhook => &[],
            Channel::Bark => &[],
        }
    }
}

/// 渠道配置（由 settings / alert_config 传入，凭据只进内存）
#[derive(Clone, Default)]
pub struct ChannelConfig {
    pub url: String,
    pub secret: String,
    pub token: String,
    pub key: String,
    pub allow_http: bool,
    /// T-329：Qmsg 接收 QQ 号（key 走 url 路径段）
    pub qq: String,
    /// T-329：邮件渠道（SMTP）
    pub email: EmailConfig,
    /// LS-010：可选按渠道代理地址（`http://`/`https://`/`socks5://`/`socks5h://`），日志与报错严禁泄露凭据
    pub proxy_url: String,
    /// LS-010：通用 Webhook 可选自定义请求体模板（支持 `{title}`/`{content}`/`{event_type}`/`{severity}`/`{camera}`/`{ts}`/`{image_base64}`）
    pub body_template: String,
    /// LS-010：Bark 推送分组
    pub bark_group: String,
    /// LS-010：Bark 提示音
    pub bark_sound: String,
}

/// LS-010：可选结构化派发上下文（供通用 Webhook 自定义模板与富消息渲染使用）。
#[derive(Clone, Debug, Default)]
pub struct DispatchContext<'a> {
    pub title: Option<&'a str>,
    pub event_type: Option<&'a str>,
    pub severity: Option<&'a str>,
    pub camera: Option<&'a str>,
    pub ts: Option<&'a str>,
}

/// SMTP 邮件渠道配置（Python EmailChannel 同名字段；口令只进内存）
#[derive(Clone, Default)]
pub struct EmailConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
    pub to: String,
    /// ssl（默认 465）| starttls（587）| none（仅私网，T-210 F-08）
    pub security: String,
}

/// 事件行（派发所需字段，不含本地绝对路径）
#[derive(Clone)]
pub struct DispatchEvent {
    pub id: i64,
    pub camera_id: i64,
    pub type_: String,
    pub level: i64,
    pub detail: String,
    pub ts: String,
    pub camera_name: String,
    /// UX（2026-11-21）：同人判定/推送冷却键（ByteTrack 跟踪 ID；API 模式恒 0）
    pub track_id: i64,
    /// UX（2026-11-21）：异常截图落盘路径（告警随消息发图；None=无图）
    pub snapshot_path: Option<String>,
}

/// 静默规则（Python match_silence 等价：scope=all|camera|level|type）
#[derive(Clone)]
pub struct Silence {
    pub scope: String,
    pub target: String,
    pub until_ts: String,
}

pub fn match_silence(silences: &[Silence], ev: &DispatchEvent, now: &str) -> Option<usize> {
    for (i, s) in silences.iter().enumerate() {
        if s.until_ts.as_str() <= now {
            continue;
        }
        let hit = match s.scope.as_str() {
            // Python 用 "global"；旧版本文档写过 "all"，两者都接受
            "global" | "all" => true,
            "camera" => s.target == ev.camera_id.to_string(),
            "level" => s.target == ev.level.to_string(),
            "type" => s.target == ev.type_,
            _ => false,
        };
        if hit {
            return Some(i);
        }
    }
    None
}

/// 渠道过滤（Python channel_filtered 等价：min_level / types 列表）
pub fn channel_filtered(
    ch: Channel,
    ev: &DispatchEvent,
    filters: &HashMap<String, Value>,
) -> Option<String> {
    let f = filters.get(ch.name())?;
    if let Some(min) = f.get("min_level").and_then(|v| v.as_i64()) {
        if ev.level < min {
            return Some(format!("level {}<{}", ev.level, min));
        }
    }
    if let Some(types) = f.get("types").and_then(|v| v.as_array()) {
        if !types.iter().any(|t| t.as_str() == Some(ev.type_.as_str())) {
            return Some(format!("type {} 不在白名单", ev.type_));
        }
    }
    None
}

/// URL 安全校验：https（或显式 allow_http）+ host 白名单 / 防 SSRF（防凭据外泄）。
pub fn check_url(ch: Channel, url: &str, allow_http: bool) -> Result<(), String> {
    let (scheme, host) = split_url(url);
    let effective_allow_http = allow_http && ch != Channel::Bark;
    if scheme != "https" && !(effective_allow_http && scheme == "http") {
        return Err(format!("{}: 仅允许 https", ch.name()));
    }
    if host.is_empty() || host.contains('@') {
        return Err(format!("{}: URL host 非法或含 userinfo", ch.name()));
    }
    let hosts = ch.allowed_hosts();
    if !hosts.is_empty() && !hosts.iter().any(|h| host.eq_ignore_ascii_case(h)) {
        return Err(format!("{}: host {} 不在白名单", ch.name(), host));
    }
    if ch == Channel::Bark && is_ssrf_host(&host) {
        return Err(format!("{}: 拒绝内网/回环地址 {}", ch.name(), host));
    }
    Ok(())
}

fn is_cgnat_v4(v4: std::net::Ipv4Addr) -> bool {
    let oct = v4.octets();
    oct[0] == 100 && (oct[1] & 0b1100_0000) == 64
}

fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || is_cgnat_v4(v4)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_non_public_ip(IpAddr::V4(v4));
            }
            let s0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s0 & 0xfe00) == 0xfc00
                || (s0 & 0xffc0) == 0xfe80
        }
    }
}

fn is_ssrf_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty()
        || h == "localhost"
        || h == "ip6-localhost"
        || h == "ip6-loopback"
        || h == "metadata.google.internal"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return is_non_public_ip(ip);
    }
    false
}

fn check_bark_dns_ssrf(url: &str) -> Result<(), String> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Err("bark: URL 解析失败".into());
    };
    let Some(host) = parsed.host_str() else {
        return Err("bark: URL host 非法".into());
    };
    if is_ssrf_host(host) {
        return Err(format!("bark: 拒绝内网/回环地址 {host}"));
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    use std::net::ToSocketAddrs;
    if let Ok(addrs) = (host, port).to_socket_addrs() {
        for addr in addrs {
            if is_non_public_ip(addr.ip()) {
                return Err(format!("bark: 域名 {host} 解析到内网/回环地址，已拒绝"));
            }
        }
    }
    Ok(())
}

/// LS-010：校验按渠道代理 URL（仅允许 `http://`/`https://`/`socks5://`/`socks5h://`，错误中不回显明文凭据）。
pub fn validate_proxy_url(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let Some((scheme, _)) = trimmed.split_once("://") else {
        return Err("代理 URL 必须以 http://、https://、socks5:// 或 socks5h:// 开头".into());
    };
    let scheme_lc = scheme.to_ascii_lowercase();
    if !matches!(scheme_lc.as_str(), "http" | "https" | "socks5" | "socks5h") {
        return Err("代理协议仅支持 http、https、socks5 或 socks5h".into());
    }
    let proxy = ureq::Proxy::new(trimmed)
        .map_err(|_| "代理 URL 格式非法（请检查主机、端口及凭据编码）".to_string())?;
    if proxy.host().trim().is_empty() {
        return Err("代理 URL 缺少主机名".into());
    }
    Ok(())
}

/// LS-010：代理 URL 脱敏显示（剥离用户名、密码、路径与查询串，永不泄露代理凭据）。
pub fn sanitize_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(proxy) = ureq::Proxy::new(trimmed) else {
        return "***".into();
    };
    let scheme = match proxy.protocol() {
        ureq::ProxyProtocol::Http => "http",
        ureq::ProxyProtocol::Https => "https",
        ureq::ProxyProtocol::Socks4 => "socks4",
        ureq::ProxyProtocol::Socks4A => "socks4a",
        ureq::ProxyProtocol::Socks5 => "socks5",
        ureq::ProxyProtocol::Socks5h => "socks5h",
        _ => "proxy",
    };
    let host = proxy.host();
    if host.trim().is_empty() {
        return "***".into();
    }
    format!("{scheme}://{host}:{}", proxy.port())
}

fn redact_proxy_credentials(msg: &str, raw_proxy: &str) -> String {
    let trimmed = raw_proxy.trim();
    if trimmed.is_empty() {
        return msg.to_string();
    }
    let safe_proxy = sanitize_proxy_url(trimmed);
    let mut out = msg.replace(trimmed, &safe_proxy);
    if let Ok(proxy) = ureq::Proxy::new(trimmed) {
        let uri_str = proxy.uri().to_string();
        if !uri_str.is_empty() {
            out = out.replace(&uri_str, &safe_proxy);
        }
        if let Some(pass) = proxy.password().filter(|p| !p.is_empty()) {
            out = out.replace(pass, "***");
            let enc = percent_encode(pass);
            if !enc.is_empty() {
                out = out.replace(&enc, "***");
            }
        }
        if let Some(user) = proxy.username().filter(|u| u.len() >= 2) {
            out = out.replace(user, "***");
            let enc = percent_encode(user);
            if enc.len() >= 2 {
                out = out.replace(&enc, "***");
            }
        }
    }
    out
}

/// LS-010：构造 Bark `/push` 接口地址（留空回退 `DEFAULT_BARK_SERVER`）。
pub fn bark_push_url(server_url: &str) -> String {
    let base = if server_url.trim().is_empty() {
        DEFAULT_BARK_SERVER
    } else {
        server_url.trim()
    }
    .trim_end_matches('/');
    if base.ends_with("/push") {
        base.to_string()
    } else {
        format!("{base}/push")
    }
}

fn split_url(raw: &str) -> (String, String) {
    match url::Url::parse(raw) {
        Ok(u) => {
            if !u.username().is_empty() || u.password().is_some() {
                return (u.scheme().to_string(), format!("{}@invalid", u.username()));
            }
            let host = u
                .host_str()
                .unwrap_or("")
                .trim_matches(['[', ']'])
                .to_string();
            (u.scheme().to_string(), host)
        }
        Err(_) => (String::new(), String::new()),
    }
}

/// 厂商响应业务码判定：自定义 Webhook 仅判 HTTP 2xx，避免业务 JSON 误触发重试。
pub fn is_ok(ch: Channel, status: u16, body: &str) -> bool {
    if !(200..300).contains(&status) {
        return false;
    }
    if ch == Channel::Webhook {
        return true;
    }
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(code) = v.get("errcode").and_then(|x| x.as_i64()) {
            return code == 0;
        }
        if let Some(code) = v.get("code").and_then(|x| x.as_i64()) {
            return code == 0 || code == 200;
        }
        if let Some(ok) = v.get("success").and_then(|x| x.as_bool()) {
            return ok;
        }
    }
    true
}

/// 全仓唯一单遍告警模板渲染器：逐字符扫描 `{key}` 一次替换，绝不发生链式 `.replace()` 二次替换。
pub const DEFAULT_ALERT_TEMPLATE: &str =
    "【LabSentinel·{severity}】{type_text}\n摄像头：{camera}\n{detail}";

pub fn render_alert_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 64);
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if let Some(rel_end) = template[i + 1..].find('}') {
                let key = &template[i + 1..i + 1 + rel_end];
                if let Some((_, val)) = vars.iter().find(|(k, _)| *k == key) {
                    out.push_str(val);
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// UX（2026-11-21 用户实测反馈）：事件类型中文名——告警文案不再出现内部
/// 标识符（occupancy_over 等）。与前端 TYPE_TEXT 同口径，未知类型回退原值。
pub fn type_text(type_: &str) -> String {
    match type_ {
        "occupancy_over" => "在场人数超限".to_string(),
        "enter_no_ppe" => "有人未穿实验服进入监控区".to_string(),
        "ppe_policy" => "防护穿戴不符合当前区域策略".to_string(),
        "hood_lean" => "疑似探身进入通风橱".to_string(),
        "sash_limit" => "通风橱拉门高于安全基准".to_string(),
        "person_fall" => "疑似跌倒".to_string(),
        "thermal_overheat" => "温度传感器超限".to_string(),
        "incubator_door_open" => "培养箱门持续开启".to_string(),
        "spill_or_leak" => "疑似泼洒或泄漏".to_string(),
        "glove_contamination" => "疑似手套交叉污染".to_string(),
        "enter" => "有人进入监控区".to_string(),
        "exit" => "有人离开监控区".to_string(),
        "alert_resolved" => "违规已恢复".to_string(),
        "stranger" => "陌生人进入".to_string(),
        "no_gloves" => "未戴手套".to_string(),
        "no_goggles" => "未戴护目镜".to_string(),
        "no_mask" => "未戴口罩".to_string(),
        "face_match" => "识别到已录入人员".to_string(),
        "solo_after_hours" => "单人留守超时".to_string(),
        "camera_offline" => "摄像头断流".to_string(),
        "camera_recovered" => "摄像头恢复".to_string(),
        "camera_tamper" => "摄像头画面异常".to_string(),
        other => other.to_string(),
    }
}

/// 告警级别中文标签（与 ls-jobs 统一口径）。
pub fn level_severity(level: i64) -> &'static str {
    match level {
        3 => "严重",
        2 => "警告",
        _ => "提示",
    }
}

/// 告警标题（Python alert_title 等价：LS_ALERT_TEMPLATE_TITLE 模板，{level} 替换；
/// 未知占位符按 Python SafeDict 语义原样保留）
pub fn alert_title(level: i64) -> String {
    let tpl = env_str("LS_ALERT_TEMPLATE_TITLE");
    let tpl = if tpl.is_empty() {
        "LabSentinel 级别{level}告警".to_string()
    } else {
        tpl
    };
    tpl.replace("{level}", &level.to_string())
}

/// LS-010：钉钉自定义机器人 HMAC-SHA256 加签（返回 URL 编码后的 Base64 签名）。
/// 官方规范：`urlencode(base64(HMAC-SHA256(secret, "{timestamp_ms}\n{secret}")))`。
pub fn dingtalk_sign(secret: &str, timestamp_ms: u64) -> String {
    let string_to_sign = format!("{timestamp_ms}\n{secret}");
    let digest = hmac_sha256_bytes(secret.as_bytes(), string_to_sign.as_bytes());
    let b64 = base64::engine::general_purpose::STANDARD.encode(digest);
    percent_encode(&b64)
}

/// LS-010：在钉钉 Webhook URL 上追加 `timestamp` 与 `sign` 查询参数（secret 为空时原样返回）。
pub fn dingtalk_signed_url(url: &str, secret: &str, timestamp_ms: u64) -> String {
    let sec = secret.trim();
    if sec.is_empty() {
        return url.to_string();
    }
    let sign = dingtalk_sign(sec, timestamp_ms);
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}timestamp={timestamp_ms}&sign={sign}")
}

/// LS-010：飞书自定义机器人 HMAC-SHA256 加签（返回 Base64 签名）。
/// 官方规范：`base64(HMAC-SHA256(key="{timestamp_sec}\n{secret}", msg=""))`。
pub fn feishu_sign(secret: &str, timestamp_sec: u64) -> String {
    let key = format!("{timestamp_sec}\n{secret}");
    let digest = hmac_sha256_bytes(key.as_bytes(), b"");
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// LS-010：构造飞书交互卡片载荷（`msg_type: "interactive"`，配置 secret 时附带 `timestamp`/`sign`）。
pub fn build_feishu_card_body(
    level: i64,
    title: &str,
    text: &str,
    secret: &str,
    timestamp_sec: u64,
) -> Value {
    let header_tpl = match level {
        l if l >= 3 => "red",
        2 => "orange",
        _ => "blue",
    };
    let mut body = json!({
        "msg_type": "interactive",
        "card": {
            "config": { "wide_screen_mode": true },
            "header": {
                "template": header_tpl,
                "title": { "tag": "plain_text", "content": title }
            },
            "elements": [
                {
                    "tag": "div",
                    "text": { "tag": "lark_md", "content": text }
                }
            ]
        }
    });
    attach_feishu_sign(&mut body, secret, timestamp_sec);
    body
}

/// LS-010：构造飞书纯文本回退载荷（`msg_type: "text"`，配置 secret 时附带 `timestamp`/`sign`）。
pub fn build_feishu_text_body(text: &str, secret: &str, timestamp_sec: u64) -> Value {
    let mut body = json!({
        "msg_type": "text",
        "content": { "text": text }
    });
    attach_feishu_sign(&mut body, secret, timestamp_sec);
    body
}

fn attach_feishu_sign(body: &mut Value, secret: &str, timestamp_sec: u64) {
    let sec = secret.trim();
    if sec.is_empty() {
        return;
    }
    if let Value::Object(map) = body {
        map.insert("timestamp".into(), json!(timestamp_sec.to_string()));
        map.insert("sign".into(), json!(feishu_sign(sec, timestamp_sec)));
    }
}

fn json_escape_str(s: &str) -> String {
    let quoted = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
    quoted[1..quoted.len() - 1].to_string()
}

/// LS-010：通用 Webhook 自定义模板单遍渲染（所有变量按 JSON 字符串字面量安全转义，防注入/破坏语法）。
pub fn render_webhook_template(
    template: &str,
    level: i64,
    text: &str,
    image: Option<&[u8]>,
    ctx: &DispatchContext<'_>,
) -> String {
    let default_title = alert_title(level);
    let title = ctx
        .title
        .filter(|s| !s.is_empty())
        .unwrap_or(&default_title);
    let event_type = ctx.event_type.unwrap_or("alert");
    let severity = ctx.severity.unwrap_or_else(|| level_severity(level));
    let camera = ctx.camera.unwrap_or("");
    let ts = ctx.ts.unwrap_or("");
    let image_b64 = image
        .filter(|d| !d.is_empty())
        .map(|d| base64::engine::general_purpose::STANDARD.encode(d))
        .unwrap_or_default();

    let e_title = json_escape_str(title);
    let e_content = json_escape_str(text);
    let e_event_type = json_escape_str(event_type);
    let e_severity = json_escape_str(severity);
    let e_camera = json_escape_str(camera);
    let e_ts = json_escape_str(ts);
    render_alert_template(
        template,
        &[
            ("title", &e_title),
            ("content", &e_content),
            ("event_type", &e_event_type),
            ("severity", &e_severity),
            ("camera", &e_camera),
            ("ts", &e_ts),
            ("image_base64", &image_b64),
        ],
    )
}

/// 构造请求体（与 Python 各渠道 payload 等价；LS-010 升级钉钉 Markdown、飞书交互卡片+加签、Bark JSON）。
pub fn build_body(ch: Channel, level: i64, text: &str, cfg: &ChannelConfig) -> Value {
    match ch {
        Channel::Wecom => json!({"msgtype": "text", "text": {"content": text}}),
        Channel::Dingtalk => {
            let title = alert_title(level);
            let md_text = format!("### {title}\n\n{}", text.replace('\n', "  \n"));
            json!({
                "msgtype": "markdown",
                "markdown": {
                    "title": title,
                    "text": md_text,
                }
            })
        }
        Channel::Feishu => {
            let title = alert_title(level);
            build_feishu_card_body(level, &title, text, &cfg.secret, unix_secs())
        }
        Channel::Serverchan => json!({"text": "LabSentinel", "desp": text}),
        Channel::Pushplus => json!({
            "token": cfg.token,
            "title": alert_title(level),
            "content": text,
            "template": "txt",
        }),
        Channel::Qmsg => json!({"msg": text}),
        Channel::Bark => {
            let bark_level = match level {
                l if l >= 3 => "timeSensitive",
                2 => "active",
                _ => "passive",
            };
            let mut obj = serde_json::Map::new();
            obj.insert("device_key".into(), json!(cfg.key.trim()));
            obj.insert("title".into(), json!(alert_title(level)));
            obj.insert("body".into(), json!(text));
            obj.insert("level".into(), json!(bark_level));
            if !cfg.bark_group.trim().is_empty() {
                obj.insert("group".into(), json!(cfg.bark_group.trim()));
            }
            if !cfg.bark_sound.trim().is_empty() {
                obj.insert("sound".into(), json!(cfg.bark_sound.trim()));
            }
            Value::Object(obj)
        }
        Channel::Email | Channel::Webhook => json!({"text": text}),
    }
}

/// 每渠道令牌桶（T-305：20/min，超限累计摘要）
pub struct RateLimiter {
    inner: Mutex<HashMap<&'static str, (VecDeque<Instant>, u64)>>,
}
impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        RateLimiter {
            inner: Mutex::new(HashMap::new()),
        }
    }
    /// 返回 (放行?, 待合并数)
    pub fn gate(&self, ch: Channel) -> (bool, u64) {
        let mut m = self.inner.lock().unwrap();
        let (q, pending) = m.entry(ch.name()).or_insert_with(|| (VecDeque::new(), 0));
        let now = Instant::now();
        while q
            .front()
            .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60))
        {
            q.pop_front();
        }
        if q.len() < 20 {
            q.push_back(now);
            let n = *pending;
            *pending = 0;
            (true, n)
        } else {
            *pending += 1;
            (false, *pending)
        }
    }
    pub fn pending_count(&self, ch: Channel) -> u64 {
        self.inner
            .lock()
            .unwrap()
            .get(ch.name())
            .map(|(_, p)| *p)
            .unwrap_or(0)
    }
}

/// 派发结果（供投递记录：ok / failed + attempts）
pub struct Delivery {
    pub ok: bool,
    pub attempts: u32,
    pub error: Option<String>,
    pub receipt_code: Option<u16>,
    pub receipt_summary: Option<String>,
    pub acceptance_uncertain: bool,
}

/// 单渠道投递（真实 HTTP；失败按 Python RETRY_BACKOFF=[1,4,15] 重试）。
/// Email 渠道不走 HTTP，转 `deliver_email`（由派发层路由）。
pub fn deliver(ch: Channel, cfg: &ChannelConfig, level: i64, text: &str) -> Delivery {
    deliver_with_image(ch, cfg, level, text, None)
}

/// UX（2026-11-21）/ LS-010：带异常截图投递——wecom 发 image 消息（base64+md5）、
/// webhook JSON 附 image_base64（或自定义模板渲染）、email 附带 `snapshot.jpg` 附件。
pub fn deliver_with_image(
    ch: Channel,
    cfg: &ChannelConfig,
    level: i64,
    text: &str,
    image: Option<&[u8]>,
) -> Delivery {
    deliver_with_backoff(ch, cfg, level, text, image, &[1, 4, 15])
}

/// N-34/R2-505：退避可注入（测试用 `[0,0,0]` 消除 20s 真实等待与桩计数竞态窗口）。
pub fn deliver_with_backoff(
    ch: Channel,
    cfg: &ChannelConfig,
    level: i64,
    text: &str,
    image: Option<&[u8]>,
    backoff_secs: &[u64],
) -> Delivery {
    deliver_http_or_email(
        ch,
        cfg,
        level,
        text,
        image,
        backoff_secs,
        None,
        &DispatchContext::default(),
    )
}

/// LS-010：携带结构化事件上下文的退避投递（供通用 Webhook 自定义模板填充字段）。
#[allow(clippy::too_many_arguments)]
pub fn deliver_with_context(
    ch: Channel,
    cfg: &ChannelConfig,
    level: i64,
    text: &str,
    image: Option<&[u8]>,
    backoff_secs: &[u64],
    ctx: &DispatchContext<'_>,
) -> Delivery {
    deliver_http_or_email(ch, cfg, level, text, image, backoff_secs, None, ctx)
}

pub fn deliver_outbox(
    ch: Channel,
    cfg: &ChannelConfig,
    level: i64,
    text: &str,
    image: Option<&[u8]>,
    key: &str,
) -> Delivery {
    deliver_http_or_email(
        ch,
        cfg,
        level,
        text,
        image,
        &[],
        Some(key),
        &DispatchContext::default(),
    )
}

/// LS-010：携带结构化事件上下文的 outbox 单次投递。
pub fn deliver_outbox_with_context(
    ch: Channel,
    cfg: &ChannelConfig,
    level: i64,
    text: &str,
    image: Option<&[u8]>,
    key: &str,
    ctx: &DispatchContext<'_>,
) -> Delivery {
    deliver_http_or_email(ch, cfg, level, text, image, &[], Some(key), ctx)
}

fn build_http_agent(proxy_url: &str) -> Result<ureq::Agent, String> {
    let trimmed = proxy_url.trim();
    if trimmed.is_empty() {
        static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
        return Ok(AGENT
            .get_or_init(|| {
                ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(5)))
                    .http_status_as_error(false)
                    .max_redirects(0)
                    .build()
                    .into()
            })
            .clone());
    }
    validate_proxy_url(trimmed)?;
    let proxy = ureq::Proxy::new(trimmed)
        .map_err(|_| "代理 URL 构造失败（请检查协议、主机与端口）".to_string())?;
    Ok(ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .http_status_as_error(false)
        .max_redirects(0)
        .proxy(Some(proxy))
        .build()
        .into())
}

fn delivery_err(msg: String) -> Delivery {
    Delivery {
        ok: false,
        attempts: 0,
        error: Some(msg),
        receipt_code: None,
        receipt_summary: None,
        acceptance_uncertain: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn deliver_http_or_email(
    ch: Channel,
    cfg: &ChannelConfig,
    level: i64,
    text: &str,
    image: Option<&[u8]>,
    backoff_secs: &[u64],
    key: Option<&str>,
    ctx: &DispatchContext<'_>,
) -> Delivery {
    if ch == Channel::Email {
        return deliver_email_with_image(cfg, level, text, image);
    }
    let target_url = if ch == Channel::Bark {
        if cfg.key.trim().is_empty() {
            return delivery_err("bark 未配置 device_key".into());
        }
        bark_push_url(&cfg.url)
    } else {
        cfg.url.clone()
    };
    if let Err(e) = check_url(ch, &target_url, cfg.allow_http) {
        return delivery_err(e);
    }
    if ch == Channel::Bark && cfg.proxy_url.trim().is_empty() {
        if let Err(e) = check_bark_dns_ssrf(&target_url) {
            return delivery_err(e);
        }
    }
    let agent = match build_http_agent(&cfg.proxy_url) {
        Ok(a) => a,
        Err(e) => return delivery_err(e),
    };
    let mut error = None;
    let mut receipt_code = None;
    let mut receipt_summary = None;
    let mut acceptance_uncertain = false;
    // 报文、Base64 与 MD5 仅在重试循环外构建一次（飞书含秒级签名每轮现签）
    let prepared_bodies: Vec<String> = if matches!(ch, Channel::Qmsg | Channel::Feishu) {
        Vec::new()
    } else if ch == Channel::Webhook && !cfg.body_template.trim().is_empty() {
        vec![render_webhook_template(
            cfg.body_template.trim(),
            level,
            text,
            image,
            ctx,
        )]
    } else {
        let mut body = build_body(ch, level, text, cfg);
        let extra_image_body: Option<String> =
            image.filter(|d| !d.is_empty()).and_then(|d| match ch {
                Channel::Wecom => {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(d);
                    let md5_hex = format!("{:x}", md5::compute(d));
                    Some(
                        json!({"msgtype": "image",
                               "image": {"base64": b64, "md5": md5_hex}})
                        .to_string(),
                    )
                }
                Channel::Webhook => {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(d);
                    if let Value::Object(m) = &mut body {
                        m.insert("image_base64".into(), json!(b64));
                        m.insert("image_bytes".into(), json!(d.len()));
                    }
                    None
                }
                _ => None,
            });
        let mut bodies = vec![body.to_string()];
        if let Some(eb) = extra_image_body {
            bodies.push(eb);
        }
        bodies
    };
    let max_attempts = backoff_secs.len().min(3) as u32 + 1;
    let feishu_title = ctx
        .title
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| alert_title(level));
    for attempt in 0..max_attempts {
        let send_url = if ch == Channel::Dingtalk {
            dingtalk_signed_url(&target_url, &cfg.secret, unix_millis())
        } else {
            target_url.clone()
        };
        let (status, resp_body) = match ch {
            Channel::Qmsg => {
                let req = agent.post(&send_url);
                resp_body(req.send_form([("qq", cfg.qq.as_str()), ("msg", text)]))
            }
            Channel::Feishu => {
                let card_body =
                    build_feishu_card_body(level, &feishu_title, text, &cfg.secret, unix_secs())
                        .to_string();
                let first = resp_body(
                    agent
                        .post(&send_url)
                        .header("Content-Type", "application/json")
                        .send(card_body.as_str()),
                );
                let should_fallback_text = !is_ok(ch, first.0, &first.1)
                    && matches!(first.0, 200 | 400)
                    && !first.1.to_ascii_lowercase().contains("sign")
                    && !first.1.contains("19021");
                if should_fallback_text {
                    let text_body =
                        build_feishu_text_body(text, &cfg.secret, unix_secs()).to_string();
                    resp_body(
                        agent
                            .post(&send_url)
                            .header("Content-Type", "application/json")
                            .send(text_body.as_str()),
                    )
                } else {
                    first
                }
            }
            _ => {
                let mut last: (u16, String) = (200, String::new());
                for (index, body) in prepared_bodies.iter().enumerate() {
                    let req = agent
                        .post(&send_url)
                        .header("Content-Type", "application/json");
                    let req = if ch == Channel::Webhook {
                        let ts = unix_secs().to_string();
                        let r = if let Some(key) = key {
                            req.header("Idempotency-Key", key)
                        } else {
                            req
                        };
                        let r = r
                            .header("X-LS-Event", "alert")
                            .header("X-LS-Timestamp", &ts);
                        if !cfg.secret.is_empty() {
                            let sig =
                                format!("sha256={}", hmac_sha256_hex(&cfg.secret, body.as_bytes()));
                            r.header("X-LS-Signature", &sig)
                        } else {
                            r
                        }
                    } else {
                        req
                    };
                    last = resp_body(req.send(body.as_str()));
                    if !is_ok(ch, last.0, &last.1) {
                        acceptance_uncertain |= index > 0;
                        break;
                    }
                }
                last
            }
        };
        let resp_body = redact_proxy_credentials(&resp_body, &cfg.proxy_url);
        receipt_code = (status > 0).then_some(status);
        receipt_summary = response_codes(&resp_body);
        acceptance_uncertain |= status == 0;
        if is_ok(ch, status, &resp_body) {
            return Delivery {
                ok: true,
                attempts: attempt + 1,
                error: None,
                receipt_code,
                receipt_summary,
                acceptance_uncertain: false,
            };
        }
        error = Some(if key.is_none() {
            format!(
                "HTTP {}: {}",
                status,
                resp_body.chars().take(120).collect::<String>()
            )
        } else if acceptance_uncertain {
            "渠道请求结束时未能确认是否完整接收".to_owned()
        } else {
            format!("渠道拒绝请求（HTTP {status}）")
        });
        if attempt + 1 < max_attempts {
            // 退避可注入（N-34）：越界/0 值不等待
            if let Some(&s) = backoff_secs.get(attempt as usize) {
                if s > 0 {
                    std::thread::sleep(Duration::from_secs(s));
                }
            }
        }
    }
    Delivery {
        ok: false,
        attempts: max_attempts,
        error,
        receipt_code,
        receipt_summary,
        acceptance_uncertain,
    }
}

// 保留可核对的业务码，避免渠道响应回显配置或发送内容。
fn response_codes(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let mut codes = serde_json::Map::new();
    for key in ["errcode", "code", "success"] {
        if let Some(code) = value
            .get(key)
            .filter(|field| field.is_number() || field.is_boolean())
        {
            codes.insert(key.into(), code.clone());
        }
    }
    (!codes.is_empty()).then(|| Value::Object(codes).to_string())
}

fn resp_body(r: Result<http::Response<ureq::Body>, ureq::Error>) -> (u16, String) {
    match r {
        Ok(mut resp) => {
            let st = resp.status().as_u16();
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            (st, body)
        }
        Err(ureq::Error::StatusCode(code)) => (code, String::new()),
        Err(e) => (0, e.to_string()),
    }
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 邮件正文/信头构造（Python EmailChannel 同口径：MIME plain utf-8、
/// 主题 `[LabSentinel] 级别{level}告警`、From=smtp_user、To=alert_email_to）。
pub fn build_email(level: i64, text: &str, cfg: &EmailConfig) -> Result<lettre::Message, String> {
    build_email_with_image(level, text, cfg, None)
}

/// LS-010：邮件构造——有截图字节时采用 `MultiPart::mixed()` 附带 `snapshot.jpg`（`image/jpeg`）；无图保持纯文本。
pub fn build_email_with_image(
    level: i64,
    text: &str,
    cfg: &EmailConfig,
    image: Option<&[u8]>,
) -> Result<lettre::Message, String> {
    let from = if cfg.user.is_empty() {
        "labsentinel@localhost".to_string()
    } else {
        cfg.user.clone()
    };
    let builder = lettre::Message::builder()
        .from(from.parse().map_err(|e| format!("from 地址非法: {e}"))?)
        .to(cfg.to.parse().map_err(|e| format!("to 地址非法: {e}"))?)
        .subject(format!("[LabSentinel] 级别{level}告警"));
    if let Some(jpeg) = image.filter(|d| !d.is_empty()) {
        use lettre::message::header::ContentType;
        use lettre::message::{Attachment, MultiPart, SinglePart};
        let jpeg_ct =
            ContentType::parse("image/jpeg").map_err(|e| format!("MIME 类型非法: {e}"))?;
        let attachment = Attachment::new("snapshot.jpg".to_string()).body(jpeg.to_vec(), jpeg_ct);
        let multipart = MultiPart::mixed()
            .singlepart(SinglePart::plain(text.to_string()))
            .singlepart(attachment);
        builder
            .multipart(multipart)
            .map_err(|e| format!("带图邮件构造失败: {e}"))
    } else {
        builder
            .body(text.to_string())
            .map_err(|e| format!("邮件构造失败: {e}"))
    }
}

/// T-210（F-08）：security=none 仅允许私网/回环 SMTP（明文口令风险）。
/// Python ipaddress.is_private 的 IPv4 语义 + IPv6 ULA fc00::/7。
fn is_private_host(host: &str) -> bool {
    use std::net::ToSocketAddrs;
    let Ok(mut addrs) = (host, 0u16).to_socket_addrs() else {
        return false; // 解析失败按不允许处理（与 Python gethostbyname 抛错路径等价）
    };
    addrs.any(|a| match a.ip() {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback(),
        std::net::IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
    })
}

/// 邮件渠道投递（单次尝试，与 Python 无重试同口径；超时 10s）。
pub fn deliver_email(cfg: &ChannelConfig, level: i64, text: &str) -> Delivery {
    deliver_email_with_image(cfg, level, text, None)
}

/// LS-010：邮件渠道带截图投递（无图退化纯文本，有图附带 `snapshot.jpg`）。
pub fn deliver_email_with_image(
    cfg: &ChannelConfig,
    level: i64,
    text: &str,
    image: Option<&[u8]>,
) -> Delivery {
    let ec = &cfg.email;
    if ec.host.is_empty() || ec.to.is_empty() {
        return delivery_err("email 未配置（host/to 缺失）".into());
    }
    let email = match build_email_with_image(level, text, ec, image) {
        Ok(m) => m,
        Err(e) => return delivery_err(e),
    };
    let build = |f: Result<
        lettre::transport::smtp::SmtpTransportBuilder,
        lettre::transport::smtp::Error,
    >| { f.map(|b| b.port(ec.port)).map_err(|e| format!("{e}")) };
    let builder = match ec.security.to_ascii_lowercase().as_str() {
        "ssl" => build(lettre::SmtpTransport::relay(&ec.host)),
        "starttls" => build(lettre::SmtpTransport::starttls_relay(&ec.host)),
        "none" => {
            if !is_private_host(&ec.host) {
                return Delivery {
                    ok: false,
                    attempts: 0,
                    error: Some("LS_SMTP_SECURITY=none 仅允许私网 SMTP（明文口令风险）".into()),
                    receipt_code: None,
                    receipt_summary: None,
                    acceptance_uncertain: false,
                };
            }
            Ok(lettre::SmtpTransport::builder_dangerous(&ec.host).port(ec.port))
        }
        other => {
            return Delivery {
                ok: false,
                attempts: 0,
                error: Some(format!("未知 LS_SMTP_SECURITY: {other}")),
                receipt_code: None,
                receipt_summary: None,
                acceptance_uncertain: false,
            }
        }
    };
    let builder = match builder {
        Ok(b) => b,
        Err(e) => {
            return Delivery {
                ok: false,
                attempts: 0,
                error: Some(format!("SMTP 传输构造失败: {e}")),
                receipt_code: None,
                receipt_summary: None,
                acceptance_uncertain: false,
            }
        }
    };
    let builder = if !ec.user.is_empty() {
        builder.credentials(lettre::transport::smtp::authentication::Credentials::new(
            ec.user.clone(),
            ec.pass.clone(),
        ))
    } else {
        builder
    };
    let transport = builder.timeout(Some(Duration::from_secs(10))).build();
    match transport.send(&email) {
        Ok(_) => Delivery {
            ok: true,
            attempts: 1,
            error: None,
            receipt_code: None,
            receipt_summary: None,
            acceptance_uncertain: false,
        },
        Err(e) => Delivery {
            ok: false,
            attempts: 1,
            error: Some(format!("send failed: {e}")),
            receipt_code: None,
            receipt_summary: None,
            acceptance_uncertain: e.status().is_none(),
        },
    }
}

fn hmac_sha256_bytes(key: &[u8], body: &[u8]) -> [u8; 32] {
    use hmac::Mac;
    type HmacSha256 = hmac::Hmac<sha2::Sha256>;
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(body);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

/// 对原始请求体字节做 HMAC-SHA256（Python GenericWebhookChannel 同口径）。
fn hmac_sha256_hex(secret: &str, body: &[u8]) -> String {
    hmac_sha256_bytes(secret.as_bytes(), body)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn env_str(key: &str) -> String {
    std::env::var(key).unwrap_or_default()
}

/// 从环境变量构造已配置渠道（与 Python settings 同名；LS-010 补充加签/模板/Bark/代理）。
pub fn channels_from_env() -> Vec<(Channel, ChannelConfig)> {
    let mut out = Vec::new();
    push_url(
        &mut out,
        Channel::Wecom,
        &env_str("LS_WECOM_WEBHOOK"),
        false,
        "",
        &env_str("LS_WECOM_PROXY_URL"),
        "",
    );
    push_url(
        &mut out,
        Channel::Dingtalk,
        &env_str("LS_DINGTALK_WEBHOOK"),
        false,
        &env_str("LS_DINGTALK_SECRET"),
        &env_str("LS_DINGTALK_PROXY_URL"),
        "",
    );
    push_url(
        &mut out,
        Channel::Feishu,
        &env_str("LS_FEISHU_WEBHOOK"),
        false,
        &env_str("LS_FEISHU_SECRET"),
        &env_str("LS_FEISHU_PROXY_URL"),
        "",
    );
    let sendkey = env_str("LS_SERVERCHAN_SENDKEY");
    if !sendkey.trim().is_empty() {
        push_url(
            &mut out,
            Channel::Serverchan,
            &format!("https://sctapi.ftqq.com/{}.send", sendkey.trim()),
            false,
            "",
            &env_str("LS_SERVERCHAN_PROXY_URL"),
            "",
        );
    }
    let pushplus = env_str("LS_PUSHPLUS_TOKEN");
    if !pushplus.trim().is_empty() {
        out.push((
            Channel::Pushplus,
            ChannelConfig {
                url: "https://www.pushplus.plus/send".into(),
                token: pushplus.trim().to_string(),
                proxy_url: env_str("LS_PUSHPLUS_PROXY_URL").trim().to_string(),
                ..Default::default()
            },
        ));
    }
    let (qkey, qqq) = (env_str("LS_QMSG_KEY"), env_str("LS_QMSG_QQ"));
    if !qkey.trim().is_empty() && !qqq.trim().is_empty() {
        out.push((
            Channel::Qmsg,
            ChannelConfig {
                url: format!("https://qmsg.zendee.cn/send/{}", percent_encode(&qkey)),
                qq: qqq.trim().to_string(),
                proxy_url: env_str("LS_QMSG_PROXY_URL").trim().to_string(),
                ..Default::default()
            },
        ));
    }
    let eh = env_str("LS_SMTP_HOST");
    let eto = env_str("LS_ALERT_EMAIL_TO");
    if !eh.trim().is_empty() && !eto.trim().is_empty() {
        let port = env_str("LS_SMTP_PORT").trim().parse::<u16>().unwrap_or(465); // Python settings.smtp_port 默认 465
        let security = {
            let s = env_str("LS_SMTP_SECURITY").trim().to_ascii_lowercase();
            if s.is_empty() {
                "ssl".to_string()
            } else {
                s
            }
        };
        out.push((
            Channel::Email,
            ChannelConfig {
                email: EmailConfig {
                    host: eh.trim().to_string(),
                    port,
                    user: env_str("LS_SMTP_USER").trim().to_string(),
                    pass: env_str("LS_SMTP_PASS"),
                    to: eto.trim().to_string(),
                    security,
                },
                ..Default::default()
            },
        ));
    }
    let allow_http = matches!(
        env_str("LS_WEBHOOK_ALLOW_HTTP")
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    );
    push_url(
        &mut out,
        Channel::Webhook,
        &env_str("LS_WEBHOOK_URL"),
        allow_http,
        &env_str("LS_WEBHOOK_SECRET"),
        &env_str("LS_WEBHOOK_PROXY_URL"),
        &env_str("LS_WEBHOOK_BODY_TEMPLATE"),
    );
    let bark_key = env_str("LS_BARK_DEVICE_KEY");
    if !bark_key.trim().is_empty() {
        let bark_server = env_str("LS_BARK_SERVER_URL");
        out.push((
            Channel::Bark,
            ChannelConfig {
                url: if bark_server.trim().is_empty() {
                    DEFAULT_BARK_SERVER.into()
                } else {
                    bark_server.trim().to_string()
                },
                key: bark_key.trim().to_string(),
                bark_group: env_str("LS_BARK_GROUP").trim().to_string(),
                bark_sound: env_str("LS_BARK_SOUND").trim().to_string(),
                proxy_url: env_str("LS_BARK_PROXY_URL").trim().to_string(),
                ..Default::default()
            },
        ));
    }
    out
}

fn push_url(
    out: &mut Vec<(Channel, ChannelConfig)>,
    ch: Channel,
    url: &str,
    allow_http: bool,
    secret: &str,
    proxy_url: &str,
    body_template: &str,
) {
    let url = url.trim();
    if url.is_empty() {
        return;
    }
    out.push((
        ch,
        ChannelConfig {
            url: url.to_string(),
            secret: secret.trim().to_string(),
            allow_http,
            proxy_url: proxy_url.trim().to_string(),
            body_template: body_template.trim().to_string(),
            ..Default::default()
        },
    ));
}

/// Qmsg key 的路径段编码（Python `quote(key, safe='')` 等价：RFC 3986 保留集外全编码）。
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_whitelist_blocks_ssrf() {
        assert!(check_url(Channel::Wecom, "https://qyapi.weixin.qq.com/x", false).is_ok());
        assert!(check_url(Channel::Wecom, "http://qyapi.weixin.qq.com/x", false).is_err());
        assert!(check_url(Channel::Wecom, "https://evil.example/x", false).is_err());
    }

    #[test]
    fn business_code_semantics() {
        assert!(is_ok(Channel::Wecom, 200, "{\"errcode\":0}"));
        assert!(!is_ok(Channel::Wecom, 200, "{\"errcode\":40001}"));
        assert!(!is_ok(Channel::Wecom, 500, ""));
    }

    #[test]
    fn silence_and_filter_equivalent() {
        let ev = DispatchEvent {
            id: 1,
            camera_id: 3,
            type_: "enter".into(),
            level: 2,
            detail: String::new(),
            ts: String::new(),
            camera_name: String::new(),
            track_id: 0,
            snapshot_path: None,
        };
        let sil = vec![Silence {
            scope: "camera".into(),
            target: "3".into(),
            until_ts: "9999".into(),
        }];
        assert_eq!(match_silence(&sil, &ev, "2026-01-01"), Some(0));
        let mut f = HashMap::new();
        f.insert("wecom".to_string(), json!({"min_level": 3}));
        assert!(channel_filtered(Channel::Wecom, &ev, &f).is_some());
    }

    #[test]
    fn rate_limiter_merges_overflow() {
        let rl = RateLimiter::new();
        for _ in 0..20 {
            assert!(rl.gate(Channel::Wecom).0);
        }
        let (allowed, pending) = rl.gate(Channel::Wecom);
        assert!(!allowed && pending == 1);
        assert_eq!(rl.pending_count(Channel::Wecom), 1);
    }

    #[test]
    fn dingtalk_hmac_sign_and_markdown_body() {
        let secret = "SECtest123456";
        let ts_ms = 1_700_000_000_123u64;
        let expected_raw =
            hmac_sha256_bytes(secret.as_bytes(), format!("{ts_ms}\n{secret}").as_bytes());
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(expected_raw);
        let expected_enc = percent_encode(&expected_b64);
        assert_eq!(dingtalk_sign(secret, ts_ms), expected_enc);

        let signed = dingtalk_signed_url(
            "https://oapi.dingtalk.com/robot/send?access_token=tok",
            secret,
            ts_ms,
        );
        assert_eq!(
            signed,
            format!(
                "https://oapi.dingtalk.com/robot/send?access_token=tok&timestamp={ts_ms}&sign={expected_enc}"
            )
        );
        let unsigned = dingtalk_signed_url(
            "https://oapi.dingtalk.com/robot/send?access_token=tok",
            "",
            ts_ms,
        );
        assert_eq!(
            unsigned,
            "https://oapi.dingtalk.com/robot/send?access_token=tok"
        );

        let body = build_body(
            Channel::Dingtalk,
            3,
            "第一行\n第二行",
            &ChannelConfig::default(),
        );
        assert_eq!(body["msgtype"], "markdown");
        assert!(body["markdown"]["title"].as_str().unwrap().contains('3'));
        assert!(body["markdown"]["text"]
            .as_str()
            .unwrap()
            .contains("第一行  \n第二行"));
    }

    #[test]
    fn feishu_hmac_sign_interactive_card_and_text_fallback() {
        let secret = "feishu-secret-key";
        let ts_sec = 1_700_000_000u64;
        let expected_raw = hmac_sha256_bytes(format!("{ts_sec}\n{secret}").as_bytes(), b"");
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(expected_raw);
        assert_eq!(feishu_sign(secret, ts_sec), expected_b64);

        let card = build_feishu_card_body(3, "严重告警", "未穿实验服", secret, ts_sec);
        assert_eq!(card["msg_type"], "interactive");
        assert_eq!(card["timestamp"], ts_sec.to_string());
        assert_eq!(card["sign"], expected_b64);
        assert_eq!(card["card"]["header"]["template"], "red");
        assert_eq!(card["card"]["header"]["title"]["content"], "严重告警");
        assert_eq!(card["card"]["elements"][0]["text"]["content"], "未穿实验服");

        let card_l2 = build_feishu_card_body(2, "警告", "详情", "", ts_sec);
        assert_eq!(card_l2["card"]["header"]["template"], "orange");
        assert!(card_l2.get("sign").is_none());

        let fallback = build_feishu_text_body("纯文本回退", secret, ts_sec);
        assert_eq!(fallback["msg_type"], "text");
        assert_eq!(fallback["content"]["text"], "纯文本回退");
        assert_eq!(fallback["timestamp"], ts_sec.to_string());
        assert_eq!(fallback["sign"], expected_b64);
    }

    #[test]
    fn webhook_custom_body_template_escapes_json_and_supports_all_placeholders() {
        let tpl = r#"{"title":"{title}","content":"{content}","type":"{event_type}","severity":"{severity}","camera":"{camera}","ts":"{ts}","img":"{image_base64}"}"#;
        let ctx = DispatchContext {
            title: Some("实验室\"A区\"告警"),
            event_type: Some("enter_no_ppe"),
            severity: Some("严重"),
            camera: Some("东门\\通道1"),
            ts: Some("2026-12-17T10:15:00"),
        };
        let raw_text = "未穿实验服\n注意 \"引号\" 与 {ts} 不二次替换";
        let rendered = render_webhook_template(tpl, 3, raw_text, Some(b"\xff\xd8\xff\xd9"), &ctx);
        let parsed: Value = serde_json::from_str(&rendered).expect("转义后必须是合法 JSON");
        assert_eq!(parsed["title"], "实验室\"A区\"告警");
        assert_eq!(parsed["content"], raw_text);
        assert_eq!(parsed["type"], "enter_no_ppe");
        assert_eq!(parsed["severity"], "严重");
        assert_eq!(parsed["camera"], "东门\\通道1");
        assert_eq!(parsed["ts"], "2026-12-17T10:15:00");
        assert_eq!(
            parsed["img"],
            base64::engine::general_purpose::STANDARD.encode(b"\xff\xd8\xff\xd9")
        );
    }

    #[test]
    fn email_with_image_attaches_jpeg_and_plain_without_image() {
        let ec = EmailConfig {
            host: "smtp.lab.local".into(),
            port: 465,
            user: "bot@lab.local".into(),
            pass: "p".into(),
            to: "duty@lab.local".into(),
            security: "ssl".into(),
        };
        let plain = build_email_with_image(2, "纯文本告警", &ec, None).unwrap();
        let plain_raw = String::from_utf8_lossy(&plain.formatted()).to_string();
        assert!(!plain_raw.to_ascii_lowercase().contains("multipart/mixed"));

        let fake_jpeg = [0xffu8, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0xff, 0xd9];
        let with_img = build_email_with_image(3, "带图告警正文", &ec, Some(&fake_jpeg)).unwrap();
        let img_raw = String::from_utf8_lossy(&with_img.formatted()).to_string();
        let lower = img_raw.to_ascii_lowercase();
        assert!(lower.contains("multipart/mixed"));
        assert!(lower.contains("image/jpeg"));
        assert!(lower.contains("snapshot.jpg"));
    }

    #[test]
    fn bark_payload_url_ssrf_and_proxy_redaction() {
        assert!(Channel::all().contains(&Channel::Bark));
        assert_eq!(Channel::Bark.name(), "bark");
        assert_eq!(bark_push_url(""), "https://api.day.app/push");
        assert_eq!(
            bark_push_url("https://bark.example.com/"),
            "https://bark.example.com/push"
        );
        assert_eq!(
            bark_push_url("https://bark.example.com/push"),
            "https://bark.example.com/push"
        );

        assert!(check_url(Channel::Bark, "https://api.day.app/push", false).is_ok());
        assert!(check_url(Channel::Bark, "https://bark.example.com/push", false).is_ok());
        assert!(check_url(Channel::Bark, "http://api.day.app/push", true).is_err());
        assert!(check_url(Channel::Bark, "https://127.0.0.1/push", false).is_err());
        assert!(check_url(Channel::Bark, "https://localhost/push", false).is_err());
        assert!(check_url(Channel::Bark, "https://10.0.0.8/push", false).is_err());
        assert!(check_url(Channel::Bark, "https://169.254.169.254/latest", false).is_err());
        assert!(check_url(Channel::Bark, "https://[::1]/push", false).is_err());
        assert!(check_url(Channel::Bark, "https://[::ffff:127.0.0.1]/push", false).is_err());
        assert!(is_ok(
            Channel::Bark,
            200,
            r#"{"code":200,"message":"success"}"#
        ));
        assert!(!is_ok(
            Channel::Bark,
            200,
            r#"{"code":400,"message":"bad key"}"#
        ));

        let cfg = ChannelConfig {
            url: "https://api.day.app".into(),
            key: "bark-device-key".into(),
            bark_group: "LabAlerts".into(),
            bark_sound: "alarm".into(),
            ..Default::default()
        };
        let body = build_body(Channel::Bark, 3, "未穿实验服", &cfg);
        assert_eq!(body["device_key"], "bark-device-key");
        assert_eq!(body["body"], "未穿实验服");
        assert_eq!(body["group"], "LabAlerts");
        assert_eq!(body["sound"], "alarm");
        assert_eq!(body["level"], "timeSensitive");

        // Bark 缺 device_key 快速失败
        let missing =
            deliver_with_backoff(Channel::Bark, &ChannelConfig::default(), 2, "hi", None, &[]);
        assert!(!missing.ok && missing.attempts == 0);
        assert!(missing.error.as_deref().unwrap().contains("device_key"));

        // 代理校验与脱敏：凭据绝不泄露
        assert!(validate_proxy_url("http://proxy.example:8080").is_ok());
        assert!(validate_proxy_url("https://u:p@proxy.example:8443").is_ok());
        assert!(validate_proxy_url("socks5://user:s3cr3t@127.0.0.1:1080").is_ok());
        assert!(validate_proxy_url("socks5h://127.0.0.1:1080").is_ok());
        let bad = validate_proxy_url("ftp://user:mysecretpass@proxy.example:21").unwrap_err();
        assert!(!bad.contains("mysecretpass"));
        assert_eq!(
            sanitize_proxy_url("socks5://alice:topsecret@proxy.lab.example:1080"),
            "socks5://proxy.lab.example:1080"
        );
        let leaked = redact_proxy_credentials(
            "connect via http://alice:topsecret@127.0.0.1:1 failed for topsecret",
            "http://alice:topsecret@127.0.0.1:1",
        );
        assert!(!leaked.contains("topsecret"));
        assert!(!leaked.contains("alice"));
    }
}
