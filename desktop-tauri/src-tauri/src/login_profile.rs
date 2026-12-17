//! 每次网页登录独享一个隔离的浏览器存储环境。
//!
//! 共用默认存储就等于共用登录态：添加第二个账号时官方登录页会直接把上一个账号
//! 放行过去，用户没有机会换账号，且在内嵌窗口中无法手动清理 Cookie。
//!
//! 各平台底层 WebView 的隔离机制不同，统一由 [`LoginProfile::apply`] 收口：
//! - **Windows（WebView2）/ Linux（WebKitGTK）**：每次登录在系统临时目录下新建
//!   随机目录并传给 `.data_directory(...)`，窗口销毁后后台重试删除。刻意不在
//!   Windows 上开 `incognito(true)`，避免 WebView2 的 InPrivate 模式被部分第三方
//!   身份提供方判为不支持登录的浏览器；独立数据目录本身已提供完整 Cookie/存储隔离。
//! - **macOS（WKWebView）**：`wry` 在 macOS 上会忽略 `data_directory`；若既不设
//!   `incognito(true)` 也不设 `data_store_identifier`，`WKWebView` 会回退到全局共享
//!   且持久化的 `WKWebsiteDataStore::defaultDataStore()`，导致换号登录时一直带着
//!   上一个账号的 Cookie 且删不掉。因此 macOS 改为 `.incognito(true)`（底层为每次
//!   新建的内存态 `WKWebsiteDataStore::nonPersistentDataStore()`）：兼容 macOS
//!   10.15+ 全版本、窗口销毁即自动释放且不产生磁盘残留目录，也无需再建临时目录。

#[cfg(not(target_os = "macos"))]
use std::path::PathBuf;
#[cfg(not(target_os = "macos"))]
use std::time::Duration;

use tauri::{Manager, Runtime, WebviewWindowBuilder};

/// 删除目录的尝试次数与间隔（WebView2 / WebKitGTK 关窗后要过一小段时间才释放目录句柄）
#[cfg(not(target_os = "macos"))]
const CLEANUP_ATTEMPTS: usize = 40;
#[cfg(not(target_os = "macos"))]
const CLEANUP_INTERVAL: Duration = Duration::from_millis(250);

pub struct LoginProfile {
    #[cfg(not(target_os = "macos"))]
    path: PathBuf,
}

#[cfg(windows)]
use std::path::Path;
impl LoginProfile {
    #[cfg(windows)]
    fn path(&self) -> &Path {
        &self.path
    }

    pub fn new() -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self {})
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut random = [0u8; 8];
            getrandom::getrandom(&mut random)
                .map_err(|_| "生成独立登录环境标识失败".to_string())?;
            let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
            let path = std::env::temp_dir().join(format!("agent2api-login-{suffix}"));
            std::fs::create_dir_all(&path)
                .map_err(|error| format!("创建独立登录环境失败: {error}"))?;
            Ok(Self { path })
        }
    }

    /// 把本次登录的隔离存储配置应用到内嵌登录窗口构建器。
    pub fn apply<'a, R: Runtime, M: Manager<R>>(
        &self,
        builder: WebviewWindowBuilder<'a, R, M>,
    ) -> WebviewWindowBuilder<'a, R, M> {
        #[cfg(target_os = "macos")]
        {
            builder.incognito(true)
        }
        #[cfg(target_os = "windows")]
        {
            let builder = builder.data_directory(self.path.clone());
            if !crate::graphics::hardware_acceleration_active() {
                builder.additional_browser_args(&crate::graphics::windows_browser_args(false))
            } else {
                builder
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            builder.data_directory(self.path.clone())
        }
    }
}

impl Drop for LoginProfile {
    fn drop(&mut self) {
        #[cfg(not(target_os = "macos"))]
        {
            let path = self.path.clone();
            // 在独立线程里重试删除：这里可能运行在 tokio 运行时上下文中，而删除要
            // 睡一会儿等 WebView2 释放句柄 —— 不阻塞调用方，也不依赖运行时的
            // spawn_blocking（应用退出时那条路径会 panic）。
            // 只删本次创建的目录（名字带随机串），清不掉时也只记一行日志：
            // 下次登录用的是新目录，残留一份旧登录态不会造成串号。
            std::thread::spawn(move || {
                for attempt in 0..CLEANUP_ATTEMPTS {
                    match std::fs::remove_dir_all(&path) {
                        Ok(()) => return,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                        Err(error) if attempt + 1 == CLEANUP_ATTEMPTS => {
                            eprintln!("[Login] 临时登录目录未能清理（不影响下次登录）: {error}");
                        }
                        Err(_) => std::thread::sleep(CLEANUP_INTERVAL),
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests_upstream {
    use super::LoginProfile;

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_macos_profiles_use_distinct_temp_dirs_and_cleanup_on_drop() {
        let first = LoginProfile::new().expect("create first login profile");
        let second = LoginProfile::new().expect("create second login profile");
        let first_path = first.path.clone();
        let second_path = second.path.clone();

        assert_ne!(first_path, second_path);
        assert!(first_path.is_dir());
        assert!(second_path.is_dir());
        assert!(first_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("agent2api-login-")));

        drop(first);
        drop(second);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while (first_path.exists() || second_path.exists()) && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            !first_path.exists(),
            "first temp login profile should be removed on drop"
        );
        assert!(
            !second_path.exists(),
            "second temp login profile should be removed on drop"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_profile_creates_without_temp_dir() {
        let profile = LoginProfile::new().expect("create macOS login profile");
        drop(profile);
    }
}

#[cfg(windows)]
fn edge_route(item: &serde_json::Value) -> Option<String> {
    let r = &item["resolved"];
    if item["enabled"].as_bool() != Some(true)
        || ["username", "password"]
            .iter()
            .any(|k| !item[*k].as_str().unwrap_or("").is_empty())
        || !matches!(r["host"].as_str()?, "127.0.0.1" | "localhost")
    {
        return None;
    }
    let scheme = match r["protocol"].as_str()? {
        "http" | "mixed" => "http",
        "socks5" => "socks5",
        _ => return None,
    };
    let p: u16 = r["port"]
        .as_u64()
        .and_then(|n| n.try_into().ok())
        .or_else(|| r["port"].as_str()?.parse().ok())?;
    (p != 0 && p != 21021).then(|| format!("{scheme}://127.0.0.1:{p}"))
}

#[cfg(windows)]
fn choose_edge_route() -> Result<Option<String>, String> {
    use base64::Engine;
    use std::io::Write;
    use std::os::windows::process::CommandExt;
    let mut routes = vec![String::new(), "http://127.0.0.1:21021".into()];
    let mut labels = vec![
        "默认网络（跟随系统）".to_string(),
        "Wi-Fi 直连 · WLAN · 21021".to_string(),
    ];
    for item in agent2api_server::server::core::proxy_pool::list() {
        if let Some(route) = edge_route(&item) {
            if routes.contains(&route) {
                continue;
            }
            let name: String = item["name"]
                .as_str()
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_control())
                .take(60)
                .collect();
            labels.push(format!(
                "自选出口 · {} · {}",
                route.rsplit(':').next().unwrap_or(""),
                name
            ));
            routes.push(route);
        }
    }
    let script = r#"
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Windows.Forms
[Windows.Forms.Application]::EnableVisualStyles()
$f=New-Object Windows.Forms.Form
$f.Text='独立 Edge · 选择登录网络'
$f.StartPosition='CenterScreen'
$f.ClientSize=New-Object Drawing.Size(480,150)
$f.FormBorderStyle='FixedDialog'
$f.MaximizeBox=$false
$f.TopMost=$true
$f.Font=New-Object Drawing.Font('Microsoft YaHei UI',10)
$l=New-Object Windows.Forms.Label
$l.SetBounds(16,14,450,26)
$l.Text='仅用于这次网页登录，账号转发线路保持不变。'
$c=New-Object Windows.Forms.ComboBox
$c.SetBounds(16,46,448,34)
$c.DropDownStyle='DropDownList'
$c.MaxDropDownItems=12
$data=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([Console]::In.ReadToEnd()))
foreach($name in ($data | ConvertFrom-Json)){[void]$c.Items.Add([string]$name)}
$c.SelectedIndex=0
$b=New-Object Windows.Forms.Button
$b.Text='打开 Edge'
$b.SetBounds(340,99,124,35)
$b.DialogResult='OK'
$x=New-Object Windows.Forms.Button
$x.Text='取消'
$x.SetBounds(240,99,90,35)
$x.DialogResult='Cancel'
$f.Controls.AddRange(@($l,$c,$b,$x))
$f.AcceptButton=$b
$f.CancelButton=$x
$timer=New-Object Windows.Forms.Timer
$timer.Interval=120000
$timer.add_Tick({$f.Close()})
$timer.Start()
if($f.ShowDialog() -eq 'OK'){[Console]::Write($c.SelectedIndex)}
$f.Dispose()
"#;
    let b64 = base64::engine::general_purpose::STANDARD;
    let encoded = b64.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    let err = "无法打开登录网络选择器";
    let mut child = std::process::Command::new(
        PathBuf::from(std::env::var_os("SystemRoot").ok_or(err)?)
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
    )
    .args([
        "-STA",
        "-NoProfile",
        "-NoLogo",
        "-NonInteractive",
        "-EncodedCommand",
        &encoded,
    ])
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null())
    .creation_flags(0x08000000)
    .spawn()
    .map_err(|_| err)?;
    child
        .stdin
        .take()
        .ok_or(err)?
        .write_all(
            b64.encode(serde_json::to_vec(&labels).map_err(|_| err)?)
                .as_bytes(),
        )
        .map_err(|_| err)?;
    let output = child.wait_with_output().map_err(|_| err)?;
    if !output.status.success() {
        return Err(err.into());
    }
    let idx = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<usize>()
        .map_err(|_| "已取消登录或选择超时")?;
    if idx == 0 {
        return Ok(None);
    }
    let route = routes.get(idx).ok_or(err)?;
    let addr = route
        .split_once("://")
        .ok_or(err)?
        .1
        .parse::<std::net::SocketAddr>()
        .map_err(|_| err)?;
    std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|_| "所选出口未监听，请启动出口池或重新选择登录网络")?;
    Ok(Some(route.clone()))
}
/// Windows 网页授权单独使用 Edge，不经过系统 URL 关联或日常浏览器目录。
/// 目录的所有权交给浏览器等待线程；授权轮询结束不会提前删正在使用的资料。
#[cfg(windows)]
pub fn open_isolated_edge(url: &str) -> Result<(), String> {
    let executable = ["PROGRAMFILES(X86)", "PROGRAMFILES", "LOCALAPPDATA"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|root| {
            PathBuf::from(root)
                .join("Microsoft")
                .join("Edge")
                .join("Application")
                .join("msedge.exe")
        })
        .find(|path| path.is_file())
        .ok_or("未找到 Microsoft Edge，请安装 Edge 后重试")?;
    let profile = LoginProfile::new()?;
    let route = choose_edge_route()?;
    let mut command = edge_command(&executable, profile.path(), url, route.as_deref());
    let child = command
        .spawn()
        .map_err(|_| "启动独立 Edge 登录窗口失败".to_string())?;
    watch_edge(child, profile)
}

#[cfg(windows)]
fn edge_command(
    executable: &Path,
    profile: &Path,
    url: &str,
    route: Option<&str>,
) -> std::process::Command {
    use std::os::windows::process::CommandExt;

    let mut command = std::process::Command::new(executable);
    let mut user_data_dir = std::ffi::OsString::from("--user-data-dir=");
    user_data_dir.push(profile);
    if let Some(proxy) = route {
        command
            .arg(format!("--proxy-server={proxy}"))
            .arg("--disable-quic");
    }
    command
        .arg(user_data_dir)
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-mode",
            "--new-window",
        ])
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x08000000); // CREATE_NO_WINDOW：不为启动过程弹出控制台。
    command
}

#[cfg(windows)]
fn watch_edge(mut child: std::process::Child, profile: LoginProfile) -> Result<(), String> {
    use base64::Engine;
    use std::os::windows::process::CommandExt;

    // 清理进程独立于桌面壳，用户先退出网关、后关 Edge 时也能回收目录。
    // 路径仅来自本次创建的随机目录，使用 LiteralPath，不接受 URL 或其它外部路径。
    let path = profile.path().to_string_lossy().replace('\'', "''");
    let script = format!(
        "$edgeProcessId = {pid}; $edgeProfilePath = '{path}'; \
         Wait-Process -Id $edgeProcessId -ErrorAction SilentlyContinue; \
         for ($cleanupAttempt = 0; $cleanupAttempt -lt 40; $cleanupAttempt++) {{ \
           if (-not (Test-Path -LiteralPath $edgeProfilePath)) {{ exit 0 }}; \
           try {{ Remove-Item -LiteralPath $edgeProfilePath -Recurse -Force -ErrorAction Stop; exit 0 }} \
           catch {{ Start-Sleep -Milliseconds 250 }} \
         }}; exit 1",
        pid = child.id(),
    );
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    let powershell = std::env::var_os("SYSTEMROOT")
        .map(PathBuf::from)
        .ok_or("无法定位 Windows 登录目录清理程序")?
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let cleanup = std::process::Command::new(powershell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
        ])
        .arg(encoded)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x08000000)
        .spawn();
    match cleanup {
        Ok(_) => {
            // 外部清理进程已接管目录；不能再由桌面壳的 Drop 提前清理。
            std::mem::forget(profile);
            Ok(())
        }
        Err(_) => {
            // 只结束本次创建的浏览器，不按进程名结束其它 Edge 窗口。
            let _ = child.kill();
            let _ = child.wait();
            Err("启动独立 Edge 登录目录清理程序失败".into())
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn route_is_local_enabled_and_has_no_credentials() {
        let mut v = serde_json::json!({"enabled":true,"resolved":{"protocol":"http","host":"127.0.0.1","port":21023}});
        assert_eq!(edge_route(&v).as_deref(), Some("http://127.0.0.1:21023"));
        v["password"] = serde_json::json!("dummy");
        assert!(edge_route(&v).is_none());
        v["password"] = serde_json::Value::Null;
        v["enabled"] = serde_json::json!(false);
        assert!(edge_route(&v).is_none());
        let c = edge_command(
            Path::new("edge"),
            Path::new("profile"),
            "https://example.org",
            Some("http://127.0.0.1:21021"),
        );
        assert!(c
            .get_args()
            .any(|s| s == "--proxy-server=http://127.0.0.1:21021"));
    }

    #[test]
    fn each_login_gets_a_fresh_empty_profile() {
        let first = LoginProfile::new().unwrap();
        std::fs::write(first.path().join("previous-login"), b"account-one").unwrap();
        let second = LoginProfile::new().unwrap();
        assert_ne!(first.path(), second.path());
        assert!(first.path().is_dir() && second.path().is_dir());
        assert_eq!(std::fs::read_dir(second.path()).unwrap().count(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn edge_keeps_the_complete_authorization_url_and_own_profile() {
        let profile = Path::new(r"C:\login tests\own-profile");
        let url =
            "https://www.workbuddy.ai/login?state=one&redirect=https%3A%2F%2Fexample.com%2F#login";
        let command = edge_command(Path::new(r"C:\Edge\msedge.exe"), profile, url, None);
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(
            command.get_program(),
            std::ffi::OsStr::new(r"C:\Edge\msedge.exe")
        );
        assert_eq!(
            args[0],
            std::ffi::OsStr::new(r"--user-data-dir=C:\login tests\own-profile")
        );
        assert_eq!(args.last().unwrap(), &std::ffi::OsStr::new(url));
        assert!(args.contains(&std::ffi::OsStr::new("--new-window")));
        assert!(!args
            .iter()
            .any(|arg| arg.to_string_lossy().contains("remote-debugging")));
    }

    #[cfg(windows)]
    #[test]
    fn closing_the_owned_process_removes_only_its_profile() {
        use std::os::windows::process::CommandExt;

        let profile = LoginProfile::new().unwrap();
        let path = profile.path().to_path_buf();
        let other = LoginProfile::new().unwrap();
        let other_path = other.path().to_path_buf();
        let child = std::process::Command::new(std::env::var_os("COMSPEC").unwrap())
            .args(["/D", "/C", "exit", "0"])
            .creation_flags(0x08000000)
            .spawn()
            .unwrap();
        watch_edge(child, profile).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!path.exists());
        assert!(other_path.is_dir());
    }
}
