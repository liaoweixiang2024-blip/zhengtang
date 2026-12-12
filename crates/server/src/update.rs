//! 面板在线自更新：下载 release 包 → sha256 校验 → 原子替换自身 → exec 热切换。
//!
//! 设计要点：
//! - run 必须带显式版本号：镜像 CDN 的 latest 会回旧缓存（实测 ghfast），
//!   显式 /download/vX.Y.Z/ 路径可靠；latest 只用于 check 展示
//! - check 用「禁跟随重定向取 302 Location」的技巧解析最新 tag——
//!   不依赖 api.github.com（国内直连不通），镜像直接 200 回源时返回 None，
//!   前端转「手动输入版本号更新」
//! - 下载在独立后台任务里跑，与请求生命周期解耦：关页面、反代读超时都
//!   不会中断下载；请求只负责触发，进度与结果由前端轮询 status
//! - 更新锁由 RAII 在任务退出时释放（含 panic 展开）——不能在请求 handler
//!   里置位/复位：客户端一断开 handler 就被丢弃，锁永远不复位
//! - 替换：拷贝到当前二进制同目录 .staged 再 rename（同分区原子；正在运行的
//!   旧 inode 不受影响，Linux/macOS 均可）
//! - exec 自身热切换：PID 不变、systemd 无感知、HTTP 闪断 <2s
//! - tar 解包只取文件名为 zhengtang-server 的条目读进内存，不按包内路径
//!   落盘——无路径穿越面

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::state::AppState;

pub static UPDATING: AtomicBool = AtomicBool::new(false);
/// 进行中任务的目标版本与阶段描述（如「镜像 gh-proxy.com：下载中 42%」），前端轮询展示
static RUN: Mutex<Option<(String, String)>> = Mutex::new(None);
/// 最近一次未走到热切换的结果；成功即 exec，静态变量随旧进程镜像一起消失
static LAST: Mutex<Option<LastRun>> = Mutex::new(None);

#[derive(Clone, serde::Serialize)]
pub struct LastRun {
    pub version: String,
    pub error: String,
}

#[derive(serde::Serialize)]
pub struct UpdateStatus {
    pub updating: bool,
    /// 进行中任务的目标版本
    pub version: Option<String>,
    pub stage: Option<String>,
    pub last: Option<LastRun>,
}

pub fn status() -> UpdateStatus {
    let run = RUN.lock().unwrap_or_else(PoisonError::into_inner);
    let last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    UpdateStatus {
        updating: UPDATING.load(Ordering::Relaxed),
        version: run.as_ref().map(|(v, _)| v.clone()),
        stage: run.as_ref().map(|(_, s)| s.clone()),
        last: last.clone(),
    }
}

/// 占用更新锁；已有任务在跑则返回 false。
fn begin(version: &str) -> bool {
    if UPDATING.swap(true, Ordering::Relaxed) {
        return false;
    }
    *RUN.lock().unwrap_or_else(PoisonError::into_inner) = Some((version.to_string(), "开始下载".into()));
    *LAST.lock().unwrap_or_else(PoisonError::into_inner) = None;
    true
}

fn set_stage(stage: impl Into<String>) {
    let mut run = RUN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, s)) = run.as_mut() {
        *s = stage.into();
    }
}

/// 任务退出（含 panic 展开）即释放更新锁。
struct ReleaseOnDrop;

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        *RUN.lock().unwrap_or_else(PoisonError::into_inner) = None;
        UPDATING.store(false, Ordering::Relaxed);
    }
}

/// 执行一次更新直到热切换或失败。须在独立 tokio 任务里调用（见模块文档）。
pub async fn run(state: Arc<AppState>, version: String) {
    let _guard = ReleaseOnDrop;
    let error = match download(&state, &version).await {
        Ok(path) => {
            set_stage("下载校验完成，准备热切换");
            // 成功时 exec 替换进程镜像，本 future 不会被再次轮询
            match tokio::task::spawn_blocking(move || replace_and_exec(&path)).await {
                Ok(Err(e)) => Some(format!("热切换失败：{e}")),
                Ok(Ok(())) => Some("热切换未生效（当前平台不支持）".to_string()),
                Err(e) => Some(format!("热切换任务异常：{e}")),
            }
        }
        Err(e) => Some(e),
    };
    if let Some(e) = &error {
        tracing::warn!(version, error = %e, "在线更新未完成，旧版本继续运行");
    }
    *LAST.lock().unwrap_or_else(PoisonError::into_inner) =
        error.map(|error| LastRun { version, error });
}

/// 请求前置校验：平台 + 版本号格式。返回下载用的 target triple。
pub fn check_request(version: &str) -> Result<&'static str, String> {
    let target = build_target().ok_or_else(|| "当前平台不支持在线更新（请用安装脚本升级）".to_string())?;
    if !valid_version(version) {
        return Err("版本号格式应为 vX.Y.Z（如 v0.3.9）".into());
    }
    Ok(target)
}

#[derive(Debug, PartialEq)]
pub enum StartError {
    /// 平台不支持 / 版本号格式不合法
    Invalid(String),
    /// 已有更新在进行
    Busy,
}

/// 触发一次更新；校验失败或已有任务在跑时不占锁。
/// 通过后由后台任务执行，调用方立即返回。
pub fn start(state: &Arc<AppState>, version: &str) -> Result<(), StartError> {
    check_request(version).map_err(StartError::Invalid)?;
    if !begin(version) {
        return Err(StartError::Busy);
    }
    tokio::spawn(run(state.clone(), version.to_string()));
    Ok(())
}

pub const DEFAULT_BASE: &str = "https://github.com/liaoweixiang2024-blip/zhengtang/releases";

/// 官方直连失败时依次重试的镜像前缀（国内 NAS 直连 GitHub 常超时/极慢），
/// 拼接形式 {镜像前缀}/{官方完整 releases 地址}。
/// sha256 校验文件与包同源拉取——镜像属第三方，理论上可同时篡改两者；
/// 仅在官方源失败后才触达镜像，自托管面板接受该取舍。
/// 各镜像可用性轮换（实测 ghfast 与 gh-proxy 轮流超时），故并列两个候选。
const MIRROR_PREFIXES: &[&str] = &["https://ghfast.top/", "https://gh-proxy.com/"];
/// 单源总时限（包 + sha256 合计）：官方源快速判死切镜像，镜像放宽。
const OFFICIAL_TIMEOUT_SECS: u64 = 45;
const MIRROR_TIMEOUT_SECS: u64 = 90;
/// 连接时限（含 TLS 握手）：国内到 GitHub 及各镜像 TCP 连接仅几毫秒，但握手实测 2~16s，
/// 给短了会把能用的源误判成死的；只在源整体无响应时才判死。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// 安装包体积上限（实际 2-5MB）；Content-Length 来自镜像，不可信，防其声明超大长度撑爆内存
const MAX_PACKAGE_BYTES: usize = 64 * 1024 * 1024;

/// 阶段展示用的源名称：官方源 / 镜像 gh-proxy.com / 更新源 example.com
fn source_label(base: &str) -> String {
    if base == DEFAULT_BASE {
        return "官方源".into();
    }
    let host = base.strip_prefix("https://").and_then(|r| r.split('/').next()).unwrap_or(base);
    if base.ends_with(DEFAULT_BASE) { format!("镜像 {host}") } else { format!("更新源 {host}") }
}

/// reqwest 错误的可读摘要（去掉冗长的镜像 URL）
fn brief(e: reqwest::Error) -> String {
    match (e.is_timeout(), e.is_connect()) {
        (true, true) => "连接超时".into(),
        (true, false) => "超时".into(),
        (false, true) => "连接失败".into(),
        _ => e.without_url().to_string(),
    }
}

/// 本机构建 target triple（与 CI release 产物命名一致；非 release 目标不支持）
pub fn build_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH, cfg!(target_env = "musl")) {
        ("linux", "x86_64", true) => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64", true) => Some("aarch64-unknown-linux-musl"),
        ("macos", "x86_64", _) => Some("x86_64-apple-darwin"),
        ("macos", "aarch64", _) => Some("aarch64-apple-darwin"),
        _ => None,
    }
}

/// 更新源（settings.update_base 非空则用之——国内可填 ghfast 镜像前缀）
pub fn update_base(state: &AppState) -> String {
    let b = state.settings().update_base;
    if b.is_empty() {
        DEFAULT_BASE.to_string()
    } else {
        b.trim_end_matches('/').to_string()
    }
}

/// 探测最新版本：请求 latest/download（禁跟随），从 302 Location 解析 vTag。
/// 任何一步不合预期都返回 None（调用方引导手动输入版本号，而不是报错）。
pub async fn latest_version(base: &str, target: &str) -> Option<String> {
    let url = format!("{base}/latest/download/zhengtang-server-{target}.tar.gz");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        // 只取响应头，但握手本身可达十几秒：时限必须覆盖握手，否则国内永远"探测不到"
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(25))
        .build()
        .ok()?;
    let resp = client.get(&url).send().await.ok()?;
    if resp.status() != reqwest::StatusCode::FOUND {
        return None;
    }
    let loc = resp.headers().get("location")?.to_str().ok()?.to_string();
    // .../releases/download/v0.2.3/zhengtang-server-....tar.gz → v0.2.3
    let tag = loc.split("/download/").nth(1)?.split('/').next()?.to_string();
    valid_version(&tag).then_some(tag)
}

/// 版本串形如 vX.Y.Z
pub fn valid_version(v: &str) -> bool {
    let rest = v.strip_prefix('v').unwrap_or("");
    let mut parts = rest.split('.');
    let mut n = 0;
    for p in parts.by_ref() {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        n += 1;
    }
    n == 3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_format() {
        assert!(valid_version("v0.2.3"));
        assert!(valid_version("v10.20.30"));
        // 无 v 前缀 / 段数不对 / 非数字，一律拒绝（这些会拼进下载 URL）
        for bad in ["0.2.3", "v0.2", "v0.2.3.4", "v0.2.x", "v..", "", "latest", "v0.2.3-rc1"] {
            assert!(!valid_version(bad), "{bad} 不应通过");
        }
    }

    #[test]
    fn source_label_shape() {
        assert_eq!(source_label(DEFAULT_BASE), "官方源");
        assert_eq!(source_label("https://gh-proxy.com/https://github.com/liaoweixiang2024-blip/zhengtang/releases"), "镜像 gh-proxy.com");
        assert_eq!(source_label("https://example.com/releases"), "更新源 example.com");
    }

    async fn wait_idle() {
        tokio::time::timeout(Duration::from_secs(60), async {
            while status().updating {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("更新任务未在预期时间内结束");
    }

    /// 更新在独立任务里跑，失败后必须释放锁并留下结果——
    /// 否则面板会永久卡在「已有一次更新在进行中」
    #[tokio::test]
    async fn run_releases_lock_and_reports_failure() {
        let mut dir = std::env::temp_dir();
        dir.push(format!("zt-update-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(crate::store::Store::open(&dir.join("test.db")).unwrap());
        let state = Arc::new(AppState::new(store, dir.clone(), 3).unwrap());
        let mut s = state.settings();
        s.update_base = "https://127.0.0.1:9/releases".into(); // 本机无此服务：连接被拒
        state.set_settings(&s);

        // 平台无关的核心路径：占锁 → run 失败 → 锁释放且留下结果
        assert!(begin("v9.9.9"));
        assert!(!begin("v9.9.9"));
        run(state.clone(), "v9.9.9".into()).await;
        let done = status();
        assert!(!done.updating && done.version.is_none());
        let last = done.last.unwrap();
        assert_eq!(last.version, "v9.9.9");
        assert!(!last.error.is_empty());
        // 发布目标平台：走完整入口 start，后台任务自行跑完并释放锁
        if build_target().is_some() {
            assert!(start(&state, "v9.9.9").is_ok());
            assert_eq!(status().version.as_deref(), Some("v9.9.9"));
            assert_eq!(start(&state, "v9.9.9").unwrap_err(), StartError::Busy);
            wait_idle().await;
            assert!(!status().updating);
        }
        // 非法版本号：直接报错，不占锁
        assert!(matches!(start(&state, "not-a-version"), Err(StartError::Invalid(_))));
        assert!(!status().updating);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn target_triple_present() {
        // 发布目标是 musl-linux 与 macOS；CI 的 test job 跑在 linux-gnu（开发口径）
        // ——按设计返回 None（不支持在线更新，避免下载错包），两边都验证到
        if cfg!(target_os = "macos") || (cfg!(target_os = "linux") && cfg!(target_env = "musl")) {
            assert!(build_target().is_some(), "release 目标平台必须支持在线更新");
        } else {
            assert!(build_target().is_none(), "非发布目标应返回 None 而非匹配到错误三元组");
        }
    }

    #[test]
    fn mirror_url_shape() {
        // 镜像 base = 前缀 + 官方完整地址；拼 /download/vX/ 后必须是
        // gh-proxy 类镜像可代理的完整 GitHub URL
        for prefix in MIRROR_PREFIXES {
            let base = format!("{prefix}{}", DEFAULT_BASE.trim_end_matches('/'));
            assert!(base.starts_with("https://"));
            let url = format!("{base}/download/v0.3.7/zhengtang-server-x.tar.gz");
            assert!(
                url.contains("https://github.com/liaoweixiang2024-blip/zhengtang/releases/download/"),
                "镜像 URL 应内嵌官方完整地址：{url}"
            );
        }
    }
}

/// 下载 + sha256 校验 + 解包，返回暂存的二进制路径（data_dir/update/…）。
///
/// 源选择：settings.update_base 显式配置时只用该源（用户选择，不自动兜底）；
/// 未配置时官方源短超时快速判死，失败自动依次切镜像。
async fn download(state: &AppState, version: &str) -> Result<PathBuf, String> {
    let target = check_request(version)?;
    let file = format!("zhengtang-server-{target}.tar.gz");

    let explicit = state.settings().update_base;
    if !explicit.is_empty() {
        let base = explicit.trim_end_matches('/').to_string();
        // 兜底拦截历史设置里已存的 http:// 源：sha256 与二进制同源下载，
        // 明文源上中间人可同时替换两者使校验失效（设置侧已禁录新值）
        if base.starts_with("http://") {
            return Err("更新源必须使用 https://（站点设置里把源改为 https 前缀后重试）".into());
        }
        return fetch_package(&base, version, &file, MIRROR_TIMEOUT_SECS, &state.data_dir).await;
    }

    let mut errors = Vec::new();
    let official = DEFAULT_BASE.to_string();
    let mirrors = MIRROR_PREFIXES.iter().map(|p| (format!("{p}{}", DEFAULT_BASE.trim_end_matches('/')), MIRROR_TIMEOUT_SECS));
    for (base, timeout) in std::iter::once((official, OFFICIAL_TIMEOUT_SECS)).chain(mirrors) {
        match fetch_package(&base, version, &file, timeout, &state.data_dir).await {
            Ok(p) => return Ok(p),
            Err(e) => {
                tracing::warn!("更新源下载失败，尝试下一源：{e}");
                errors.push(e);
            }
        }
    }
    Err(format!("所有源均下载失败。{}", errors.join("；")))
}

/// 从单个源下载安装包 + sha256 同源校验 + 解包暂存（返回暂存二进制路径）。
async fn fetch_package(
    base: &str,
    version: &str,
    file: &str,
    timeout_secs: u64,
    data_dir: &Path,
) -> Result<PathBuf, String> {
    let label = source_label(base);
    // 包与 sha256 合计共用一个截止时间
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|_| "构建 HTTP 客户端失败".to_string())?;
    let timed_out = |_| format!("{label}：下载超时（{timeout_secs}s 内未完成，源不可达或过慢）");

    let url = format!("{base}/download/{version}/{file}");
    set_stage(format!("{label}：连接中"));
    let resp = tokio::time::timeout_at(deadline, client.get(&url).send())
        .await
        .map_err(timed_out)?
        .map_err(|e| format!("{label}：下载失败（{}）", brief(e)))?;
    let resp = resp.error_for_status().map_err(|e| format!("{label}：下载失败（{e}）"))?;
    let total = resp.content_length();
    if total.is_some_and(|t| t as usize > MAX_PACKAGE_BYTES) {
        return Err(format!("{label}：安装包体积异常（超过 64MB），已中止").into());
    }
    let mut resp = resp;
    let mut bytes = Vec::with_capacity(total.unwrap_or(0) as usize);
    let mut shown = String::new();
    while let Some(chunk) = tokio::time::timeout_at(deadline, resp.chunk())
        .await
        .map_err(timed_out)?
        .map_err(|e| format!("{label}：下载中断（{}）", brief(e)))?
    {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_PACKAGE_BYTES {
            return Err(format!("{label}：安装包体积异常（超过 64MB），已中止").into());
        }
        let stage = match total {
            Some(t) if t > 0 => format!("{label}：下载中 {}%", bytes.len() * 100 / t as usize),
            _ => format!("{label}：下载中 {:.1} MB", bytes.len() as f64 / 1048576.0),
        };
        if stage != shown {
            shown = stage.clone();
            set_stage(stage);
        }
    }

    // sha256 校验（.sha256 与包同源下载，防传输损坏/半包）
    set_stage(format!("{label}：校验 sha256"));
    let sha_text = tokio::time::timeout_at(deadline, async {
        let r = client.get(format!("{url}.sha256")).send().await?;
        r.error_for_status()?.text().await
    })
    .await
    .map_err(timed_out)?
    .map_err(|_| format!("{label}：sha256 校验文件下载失败"))?;
    let expect = sha_text
        .split_whitespace()
        .next()
        .ok_or_else(|| format!("{label}：sha256 文件为空"))?
        .to_string();
    let got = data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes));
    if !expect.eq_ignore_ascii_case(&got) {
        return Err(format!("{label}：sha256 校验失败（下载不完整或源不可信，已中止）"));
    }
    set_stage(format!("{label}：解包"));

    // 解包：只认文件名为 zhengtang-server 的条目（无穿越面）
    let decoder = flate2::read::GzDecoder::new(&bytes[..]);
    let mut archive = tar::Archive::new(decoder);
    let mut bin: Option<Vec<u8>> = None;
    for entry in archive.entries().map_err(|e| format!("包损坏：{e}"))? {
        let mut e = entry.map_err(|e| format!("包损坏：{e}"))?;
        let name = e.path().ok().and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()));
        if name.as_deref() == Some("zhengtang-server") {
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut e, &mut buf).map_err(|e| format!("解包失败：{e}"))?;
            bin = Some(buf);
            break;
        }
    }
    let bin = bin.ok_or("包内未找到 zhengtang-server")?;

    let dir = data_dir.join("update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建暂存目录失败：{e}"))?;
    let out = dir.join(format!("zhengtang-server-{version}"));
    std::fs::write(&out, &bin).map_err(|e| format!("写暂存文件失败：{e}（data 目录磁盘满？）"))?;
    Ok(out)
}

/// 原子替换当前二进制并 exec 热切换。成功则本函数不返回（进程镜像被替换）。
pub fn replace_and_exec(new_bin: &Path) -> Result<(), String> {
    let cur = std::env::current_exe().map_err(|e| format!("定位自身路径失败：{e}"))?;
    let dir = cur.parent().ok_or("无法定位二进制所在目录")?;
    let stage = dir.join("zhengtang-server.staged");
    std::fs::copy(new_bin, &stage).map_err(|e| {
        format!("写入 {} 失败：{e}（需要对该目录的写权限，通常意味着 root 运行）", dir.display())
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("设置执行权限失败：{e}"))?;
    }
    std::fs::rename(&stage, &cur).map_err(|e| format!("替换二进制失败：{e}"))?;
    tracing::info!(from = %cur.display(), "二进制已替换，exec 热切换");

    // exec 自身：systemd 视角 PID 不变、服务不重启；args 原样带上（--data-dir 等）
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let args: Vec<String> = std::env::args().skip(1).collect();
        let err = std::process::Command::new(&cur).args(&args).exec();
        return Err(format!("exec 失败：{err}（旧二进制仍在运行，可手动 systemctl restart）"));
    }
    #[cfg(not(unix))]
    Err("该平台不支持热切换".into())
}
