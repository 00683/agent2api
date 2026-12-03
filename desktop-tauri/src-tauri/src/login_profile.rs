//! 每次网页登录独享一个临时数据目录。
//!
//! WebView2 的 Cookie / localStorage / 缓存都存放在**数据目录**里，共用默认目录
//! 就等于共用登录态：添加第二个账号时官方登录页会直接把上一个账号放行过去，
//! 用户根本没有机会换账号。因此每次登录都新建一个随机目录，窗口销毁后再删掉。
//!
//! 目录建在系统临时目录下（不是配置目录）：它是一次性的，删不掉时也该由系统
//! 回收，不该混进 `~/.agent2api` 的持久化数据里。

use std::path::{Path, PathBuf};
use std::time::Duration;

/// 删除目录的尝试次数与间隔（WebView2 关窗后要过一小段时间才释放目录句柄）
const CLEANUP_ATTEMPTS: usize = 40;
const CLEANUP_INTERVAL: Duration = Duration::from_millis(250);

pub struct LoginProfile {
    path: PathBuf,
}

impl LoginProfile {
    pub fn new() -> Result<Self, String> {
        let mut random = [0u8; 8];
        getrandom::getrandom(&mut random)
            .map_err(|_| "生成独立登录环境标识失败".to_string())?;
        let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = std::env::temp_dir().join(format!("agent2api-login-{suffix}"));
        std::fs::create_dir_all(&path)
            .map_err(|error| format!("创建独立登录环境失败: {error}"))?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for LoginProfile {
    fn drop(&mut self) {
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


/// Windows 网页授权单独使用 Edge，不经过系统 URL 关联或日常浏览器目录。
/// 目录的所有权交给浏览器等待线程；授权轮询结束不会提前删正在使用的资料。
#[cfg(windows)]
pub fn open_isolated_edge(url: &str) -> Result<(), String> {
    let executable = ["PROGRAMFILES(X86)", "PROGRAMFILES", "LOCALAPPDATA"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|root| PathBuf::from(root).join("Microsoft").join("Edge").join("Application").join("msedge.exe"))
        .find(|path| path.is_file())
        .ok_or("未找到 Microsoft Edge，请安装 Edge 后重试")?;
    let profile = LoginProfile::new()?;
    let mut command = edge_command(&executable, profile.path(), url);
    let child = command.spawn().map_err(|_| "启动独立 Edge 登录窗口失败".to_string())?;
    watch_edge(child, profile)
}

#[cfg(windows)]
fn edge_command(executable: &Path, profile: &Path, url: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;

    let mut command = std::process::Command::new(executable);
    let mut user_data_dir = std::ffi::OsString::from("--user-data-dir=");
    user_data_dir.push(profile);
    command
        .arg(user_data_dir)
        .args(["--no-first-run", "--no-default-browser-check", "--disable-background-mode", "--new-window"])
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
        .join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe");
    let cleanup = std::process::Command::new(powershell)
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand"])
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


#[cfg(test)]
mod tests {
    use super::*;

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
        let url = "https://www.workbuddy.ai/login?state=one&redirect=https%3A%2F%2Fexample.com%2F#login";
        let command = edge_command(Path::new(r"C:\Edge\msedge.exe"), profile, url);
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(command.get_program(), std::ffi::OsStr::new(r"C:\Edge\msedge.exe"));
        assert_eq!(args[0], std::ffi::OsStr::new(r"--user-data-dir=C:\login tests\own-profile"));
        assert_eq!(args.last().unwrap(), &std::ffi::OsStr::new(url));
        assert!(args.contains(&std::ffi::OsStr::new("--new-window")));
        assert!(!args.iter().any(|arg| arg.to_string_lossy().contains("remote-debugging")));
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
            .spawn().unwrap();
        watch_edge(child, profile).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!path.exists());
        assert!(other_path.is_dir());
    }
}

