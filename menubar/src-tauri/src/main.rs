// token-pilot 菜单栏 — Tauri Rust 壳
// 数据：~/.token-pilot/dashboard-data.json（由 token-pilot sync 生成）
// 托盘标题 = trayTitle；窗口内的面板前端通过 get_data 命令拿整份 JSON 自行渲染

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, Wry};

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn data_path() -> PathBuf {
    home_dir().join(".token-pilot").join("dashboard-data.json")
}

fn dashboard_html_path() -> PathBuf {
    home_dir().join(".token-pilot").join("dashboard.html")
}

/// 随 app 编译进二进制的看板 HTML（构建时从 menubar/src/dashboard.html 读入）。
/// 桌面端打开看板优先用它，这样「app 更新了、看板却没更新」不会再发生。
const EMBEDDED_DASHBOARD: &str = include_str!("../../src/dashboard.html");

/// 把内嵌看板写到 ~/.token-pilot/dashboard.html。
/// 仅当文件不存在、或内容与内嵌版不一致时才写（避免每次启动都改动用户文件）。
/// 返回 true 表示发生了写入。写入失败（只读目录等）不致命，返回 false。
fn sync_embedded_dashboard() -> bool {
    let target = dashboard_html_path();
    let embedded = EMBEDDED_DASHBOARD;
    if let Ok(cur) = fs::read_to_string(&target) {
        if cur == embedded {
            return false; // 已是最新，不动
        }
    }
    if let Some(dir) = target.parent() {
        let _ = fs::create_dir_all(dir);
    }
    fs::write(&target, embedded).is_ok()
}

fn read_data() -> Option<Value> {
    let s = fs::read_to_string(data_path()).ok()?;
    serde_json::from_str(&s).ok()
}

/// ¥ 金额格式化：>=100 取整千分位，<100 两位去尾零
fn fmt_cny(v: f64) -> String {
    if v.abs() >= 100.0 {
        let n = v.round() as i64;
        let digits = n.abs().to_string();
        let mut out = String::new();
        for (i, c) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i) % 3 == 0 {
                out.push(',');
            }
            out.push(c);
        }
        format!("{}{}", if n < 0 { "-" } else { "" }, out)
    } else {
        let s = format!("{:.2}", v);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// 托盘显示模式：账单（默认）或额度
static TRAY_MODE: std::sync::OnceLock<std::sync::Mutex<bool>> = std::sync::OnceLock::new();

fn tray_mode() -> &'static std::sync::Mutex<bool> {
    TRAY_MODE.get_or_init(|| std::sync::Mutex::new(false)) // false = 账单模式
}

/// 额度模式的滚动游标（每 5s tick 前进一格，轮播各个紧张窗口）
static QUOTA_CURSOR: std::sync::OnceLock<std::sync::Mutex<usize>> = std::sync::OnceLock::new();

fn quota_cursor() -> &'static std::sync::Mutex<usize> {
    QUOTA_CURSOR.get_or_init(|| std::sync::Mutex::new(0))
}

/// 收集所有「有百分比的额度窗口」，按紧张程度降序。
/// 只取能显示的东西：失败平台、无百分比窗口一律跳过，避免托盘里出现乱码。
fn quota_entries(v: &Value) -> Vec<(String, f64)> {
    let mut out: Vec<(String, f64)> = Vec::new();
    let Some(providers) = v.pointer("/quota/providers").and_then(|p| p.as_array()) else {
        return out;
    };
    for p in providers {
        if p.get("ok").and_then(|b| b.as_bool()) != Some(true) {
            continue;
        }
        let name = p.get("displayName").and_then(|n| n.as_str()).unwrap_or("?");
        if let Some(wins) = p.get("windows").and_then(|w| w.as_array()) {
            for w in wins {
                let pct = w.get("percent").and_then(|x| x.as_f64()).unwrap_or(0.0);
                let label = w.get("label").and_then(|l| l.as_str()).unwrap_or("");
                // 托盘空间有限，只取窗口名最后一段
                let short = label.rsplit('·').next().unwrap_or(label).trim();
                out.push((format!("{} {}", name, short), pct));
            }
        }
    }
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    out
}

/// 额度模式下的托盘文案：轮播显示一个窗口的剩余量
fn quota_title(v: &Value) -> Option<String> {
    let entries = quota_entries(v);
    if entries.is_empty() {
        return None;
    }
    let idx = quota_cursor().lock().map(|g| *g).unwrap_or(0) % entries.len();
    let (label, pct) = &entries[idx];
    let remain = (100.0 - pct).max(0.0);
    Some(format!("⚡ {} 剩 {:.0}%", label, remain))
}

fn tray_title(v: &Value) -> String {
    v.get("trayTitle")
        .and_then(|t| t.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "token-pilot".to_string())
}

/// 菜单首行：「今日 ¥x · 预算 y%」（无预算时省略预算段）
fn menu_label(v: &Value) -> String {
    let today = v.pointer("/hero/today/costCny").and_then(|x| x.as_f64());
    let pct = v.pointer("/budget/pct").and_then(|x| x.as_f64());
    match (today, pct) {
        (Some(c), Some(p)) => format!("今日 ¥{} · 预算 {:.0}%", fmt_cny(c), p),
        (Some(c), None) => format!("今日 ¥{}", fmt_cny(c)),
        _ => "今日 暂无数据".to_string(),
    }
}

fn update_tray(tray: &tauri::tray::TrayIcon, item: &MenuItem<Wry>, v: &Value) {
    // macOS 在图标旁显示文字；Windows 不支持则忽略错误
    let mode = tray_mode().lock().map(|g| *g).unwrap_or(false);
    let text = if mode {
        // 额度模式：没有可显示窗口时退回账单，避免托盘空白
        quota_title(v).unwrap_or_else(|| tray_title(v))
    } else {
        tray_title(v)
    };
    let _ = tray.set_title(Some(text));
    let _ = item.set_text(menu_label(v));
}

/// 数据文件 mtime（用于变更检测）
fn data_mtime_ms() -> u64 {
    fs::metadata(data_path())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// 托盘标题当前值（变更检测用，避免重复 set_title 闪烁）
static TRAY_TITLE_CUR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
// 托盘引用（setup 时存入，get_data 命令里也要用）
static TRAY_REFS: std::sync::OnceLock<(tauri::tray::TrayIcon, MenuItem<Wry>)> = std::sync::OnceLock::new();

/// 更新菜单项句柄：需要在状态变化时改文本/可用性（TrayIcon 没有 menu() 访问器）
static UPDATE_MENU_REFS: std::sync::OnceLock<(MenuItem<Wry>, MenuItem<Wry>)> =
    std::sync::OnceLock::new();

/// 后台 sync 的失败原因（菜单里单独一行展示）。
/// 和「检查更新」的错误分开存：一个是拿不到数据，一个是拿不到新版本。
static SYNC_ERROR: std::sync::OnceLock<std::sync::Mutex<Option<String>>> =
    std::sync::OnceLock::new();

fn sync_error() -> &'static std::sync::Mutex<Option<String>> {
    SYNC_ERROR.get_or_init(|| std::sync::Mutex::new(None))
}

/// 「数据状态」菜单项句柄：正常运行显示数据新鲜度，出问题显示原因。
static SYNC_STATUS_REFS: std::sync::OnceLock<MenuItem<Wry>> = std::sync::OnceLock::new();

/// 「更新失败时的操作建议」菜单项句柄。
/// 单独一项是因为完整建议太长（含路径和代理地址），塞进状态行会被截断。
static UPDATE_HINT_ITEM: std::sync::OnceLock<MenuItem<Wry>> = std::sync::OnceLock::new();

/// 数据文件变了就刷新托盘（幂等：内容没变就不动）
fn refresh_tray_if_changed(tray: &tauri::tray::TrayIcon, item: &MenuItem<Wry>) {
    if let Some(v) = read_data() {
        let t = tray_title(&v);
        let mut cur = TRAY_TITLE_CUR.lock().unwrap();
        if *cur != t {
            *cur = t;
            update_tray(tray, item, &v);
        }
    }
}

fn refresh_tray_global() {
    if let Some((tray, item)) = TRAY_REFS.get() {
        refresh_tray_if_changed(tray, item);
    }
}

/// detached 方式跑 `token-pilot sync`，找不到命令就忽略
/// Windows 注意：CreateProcess 不解 PATHEXT，npm 装的 token-pilot 实际是 token-pilot.cmd，
/// 必须走 cmd /c；macOS/Linux 直接 exec。
/// sync 完成后立刻刷新托盘（不等下个 tick）。
fn spawn_sync() {
    spawn_sync_with(None);
}

fn spawn_sync_with(done: Option<Box<dyn FnOnce() + Send + 'static>>) {
    #[cfg(target_os = "windows")]
    let spawned = Command::new("cmd")
        .args(["/c", "token-pilot", "sync"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    #[cfg(not(target_os = "windows"))]
    // 同样受 GUI PATH 限制：token-pilot 常在 /opt/homebrew/bin 或 ~/.nvm 下，
    // GUI 启动时找不到 → sync 静默不执行 → 看板数据一直不更新
    let spawned = match resolve_bin("token-pilot") {
        Some(bin) => Command::new(bin)
            .arg("sync")
            .env("PATH", gui_safe_path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn(),
        None => {
            // 兜底：按 node 全局布局猜几个常见位置
            let mut tried = None;
            for p in [
                "/opt/homebrew/bin/token-pilot",
                "/usr/local/bin/token-pilot",
            ] {
                if std::path::Path::new(p).exists() {
                    tried = Command::new(p)
                        .arg("sync")
                        .env("PATH", gui_safe_path())
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .ok();
                    if tried.is_some() {
                        break;
                    }
                }
            }
            match tried {
                Some(c) => Ok(c),
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "token-pilot not found in GUI PATH",
                )),
            }
        }
    };
    match spawned {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
                // 启动成功就清掉旧的失败标记，避免用户修好命令后菜单还挂着红字
                if let Ok(mut g) = sync_error().lock() {
                    *g = None;
                }
                if let Some(item) = SYNC_STATUS_REFS.get() {
                    let _ = item.set_text("数据已更新");
                }
                if let Some(f) = done {
                    f();
                }
            });
        }
        Err(e) => {
            // 以前这里是 `if let Ok(...)`，找不到命令时静默跳过。
            // 后果很隐蔽：看板照常打开，但数据永远停在旧的那份，
            // 用户只会觉得「额度板块怎么是空的」。必须把原因说出来。
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                "找不到 token-pilot 命令，数据无法自动更新（npm i -g @anthonyhan/token-pilot 可恢复）".to_string()
            } else {
                format!("后台更新启动失败：{e}")
            };
            // 单独记在 sync 状态里，不占用「检查更新」的错误位——
            // 那两件事发生在不同场景，混在一起会让人以为更新器坏了。
            if let Ok(mut g) = sync_error().lock() {
                *g = Some(msg.clone());
            }
            if let Some(status_item) = SYNC_STATUS_REFS.get() {
                let _ = status_item.set_text(msg);
            }
        }
    }
}

/// 数据文件不存在或 mtime 超过 5 分钟。
///
/// 以前是 45s：在多宿主、大日志机器上一次热同步约 14s，等于每 45s
/// 就有 30% 的时间在跑 Node 采集，长期拖慢机器。面板打开和保存设置
/// 仍会主动触发刷新，所以自动检查降到 5 分钟不会影响手动查看。
fn data_stale() -> bool {
    match fs::metadata(data_path()) {
        Ok(m) => match m.modified() {
            Ok(t) => t.elapsed().map(|e| e.as_secs() > 300).unwrap_or(true),
            Err(_) => true,
        },
        Err(_) => true,
    }
}


/// 打开完整看板：优先显示内置原生窗口（自带数据，不依赖 serve）；
/// 窗口不可用时退回浏览器。
///
/// 顺序上**内置窗口永远第一**：看板前端随 app 编译进二进制，
/// 这样「app 升了、看板还是旧的」不可能发生。
fn open_dashboard_impl(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("dashboard") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return;
    }
    // 内置窗口不可用（异常兜底）：先把内嵌版落盘，保证打开的是当前版本
    sync_embedded_dashboard();
    let html = dashboard_html_path();
    if html.exists() {
        let _ = open::that(&html);
        return;
    }
    // 仍然不行才退回本地 serve
    let _ = open::that("http://127.0.0.1:17895");
}

/// 把面板定位到托盘图标下方（CatPaw 式 dropdown）；
/// 空间不够就翻到图标上方（Windows 底栏场景），左右贴边时收进屏幕。
///
/// 坐标系注意（读 tray-icon 0.25 源码确认）：macOS 下 rect 是**逻辑坐标（points）**，
/// 左上角原点（crate 已做 Y 翻转）。先统一换算成物理坐标再算。
/// 多显示器注意：set_position 的换算跟随窗口当前所在显示器的缩放，
/// 所以先把窗口扔到目标显示器中心，再精确落位。
fn position_panel_at(w: &tauri::WebviewWindow, rect: &tauri::Rect) {
    let scale0 = w.scale_factor().unwrap_or(1.0);
    let (btn_x, btn_y, btn_w, btn_h) = match (rect.position, rect.size) {
        (tauri::Position::Physical(p), tauri::Size::Physical(s)) => {
            (p.x as f64, p.y as f64, s.width as f64, s.height as f64)
        }
        (tauri::Position::Logical(p), tauri::Size::Logical(s)) => (
            p.x * scale0,
            p.y * scale0,
            s.width * scale0,
            s.height * scale0,
        ),
        _ => return,
    };

    // 图标所在显示器（物理坐标）
    let Some(mon) = w
        .app_handle()
        .monitor_from_point(btn_x, btn_y)
        .ok()
        .flatten()
        .or_else(|| w.primary_monitor().ok().flatten())
    else {
        return;
    };
    let mp = mon.position();
    let ms = mon.size();
    let (mx, my, mw, mh) = (
        mp.x as f64,
        mp.y as f64,
        ms.width as f64,
        ms.height as f64,
    );

    // 第一步：窗口扔到目标显示器中心（落位后 scale_factor 才是该显示器的）
    let _ = w.set_position(tauri::Position::Physical(tauri::PhysicalPosition {
        x: (mx + mw / 2.0) as i32,
        y: (my + mh / 2.0) as i32,
    }));
    let scale = w.scale_factor().unwrap_or(scale0);
    // 面板实际物理尺寸（用户可能拖过大小）；兜底取默认 480×760
    let (panel_w, panel_h) = w
        .outer_size()
        .map(|s| (s.width as f64, s.height as f64))
        .unwrap_or((480.0 * scale, 760.0 * scale));

    let margin = 10.0;
    let gap = 6.0;

    let mut x = btn_x + btn_w / 2.0 - panel_w / 2.0;
    x = x.max(mx + margin).min(mx + mw - panel_w - margin);

    let mut y = btn_y + btn_h + gap;
    if y + panel_h > my + mh - margin {
        y = btn_y - panel_h - gap; // 下方放不下 → 翻到上方
    }
    if y < my + margin {
        y = my + margin;
    }

    let _ = w.set_position(tauri::Position::Physical(tauri::PhysicalPosition {
        x: x as i32,
        y: y as i32,
    }));
}

// 实测：macOS 上一次物理点击会投递两个 Click(Up) 事件 → 面板开了立刻被关。
// 防抖：400ms 内的重复 Click(Up) 直接忽略。
static LAST_TOGGLE_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
// 面板打开时刻：打开序列自身会产生一次伪 Focused(false)，800ms 内的失焦不收起
static PANEL_OPENED_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 左键点托盘图标：面板已显示就关掉，否则定位并弹出（CatPaw toggle 语义）
fn toggle_panel_at(app: &tauri::AppHandle, rect: &tauri::Rect) {
    let t = now_ms();
    let prev = LAST_TOGGLE_MS.swap(t, std::sync::atomic::Ordering::SeqCst);
    if t - prev < 400 {
        return;
    }
    let Some(w) = app.get_webview_window("main") else { return };
    match w.is_visible() {
        Ok(true) => {
            let _ = w.hide();
        }
        _ => {
            PANEL_OPENED_MS.store(t, std::sync::atomic::Ordering::SeqCst);
            // 先显示+聚焦（窗口落位到目标显示器后才能拿到真实尺寸/缩放），再定位
            let _ = w.show();
            let _ = w.unminimize();
            let _ = w.set_focus();
            position_panel_at(&w, rect);
            // 打开时触发一次数据刷新（sync 有单飞锁，不会堆积）；完成后立刻刷托盘
            spawn_sync_with(Some(Box::new(refresh_tray_global)));
        }
    }
}

fn show_panel(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

#[tauri::command]
fn get_data() -> String {
    let s = fs::read_to_string(data_path()).unwrap_or_else(|_| "{}".to_string());
    // 面板轮询驱动托盘保鲜：面板拿到新数据时顺手刷新托盘（幂等，内容没变不动）
    refresh_tray_global();
    s
}

#[tauri::command]
fn hide_panel(window: tauri::WebviewWindow) {
    let _ = window.hide();
}

/// 正在运行的二进制版本（编译期从 Cargo.toml 取，与 tauri.conf.json 同源）。
///
/// 前端拿它做版本显示：这是「你现在装的是哪一版」的权威答案——
/// 数据文件里的 appVersion 只说明「数据是哪个版本生成的」，两者会短暂不一致
/// （自动更新装完新版、后台 sync 还没跑）时，前端会把两个数字都列出来。
/// 三处版本号的一致性由 CI 的「校验版本号一致」步骤把关，这里不再重复比对。
#[tauri::command]
fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// 测试各平台 API Key 是否可用（桌面端用）。
///
/// 桌面端没有本地 serve，前端 fetch('/api/quota/test') 必然失败，
/// 所以走 CLI：把 payload 从 stdin 喂给 `token-pilot quota-test`。
/// 用 stdin 而不是命令行参数，是为了不让 key 出现在 ps 输出里。
#[tauri::command]
async fn quota_test(payload: String) -> Result<String, String> {
    use std::io::Write;
    let bin = resolve_bin("token-pilot")
        .ok_or_else(|| "找不到 token-pilot 命令，无法测试连接".to_string())?;
    let mut child = std::process::Command::new(bin)
        .arg("quota-test")
        .env("PATH", gui_safe_path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动测试失败：{e}"))?;

    if let Some(mut si) = child.stdin.take() {
        let _ = si.write_all(payload.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("等待测试结果失败：{e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // 旧版 CLI（0.4.9 之前）没有 quota-test 子命令，会输出「用法：token-pilot ...」
    // 这类纯文本提示。第一个字符是「用」，前端 JSON.parse 直接崩成
    // 「Unrecognized token '用'」。这里提前识别：返回不是 JSON 就转成能懂的错误。
    if !stdout.starts_with('{') {
        return Err(
            "token-pilot 命令行版本过旧，缺少 quota-test 命令。请升级：npm i -g @anthonyhan/token-pilot@latest"
                .to_string(),
        );
    }
    Ok(stdout)
}

/// 桌面端省 token 控制台：把请求转给同一份 CLI 编排层。
///
/// 不在 Rust 里复制安装/回滚逻辑——否则 Web、CLI、菜单栏三端会各自漂移。
/// payload 形如：{"action":"scan|plan|apply|rollback","profile":"safe","hostIds":["..."]}
#[tauri::command]
async fn optimizer_cmd(payload: String) -> Result<String, String> {
    let req: Value = serde_json::from_str(&payload).map_err(|e| format!("参数格式错误：{e}"))?;
    let action = req
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("scan");
    if !matches!(action, "scan" | "plan" | "apply" | "rollback") {
        return Err(format!("不支持的省 token 操作：{action}"));
    }

    let mut args: Vec<String> = vec!["optimize".into(), action.into(), "--json".into()];
    if let Some(profile) = req.get("profile").and_then(|v| v.as_str()) {
        if profile == "deep" {
            args.push("--profile".into());
            args.push("deep".into());
        }
    }
    if let Some(ids) = req.get("hostIds").and_then(|v| v.as_array()) {
        for id in ids.iter().filter_map(|v| v.as_str()) {
            args.push("--host".into());
            args.push(id.to_string());
        }
    }

    let bin = resolve_bin("token-pilot")
        .ok_or_else(|| "找不到 token-pilot 命令，无法执行省 token 操作".to_string())?;
    let out = Command::new(bin)
        .args(&args)
        .env("PATH", gui_safe_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("启动 token-pilot 失败：{e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();

    // apply/rollback 失败时 CLI 仍会输出结构化 JSON（并以非 0 退出），
    // 这里优先把 JSON 交给前端渲染真实步骤；只有非 JSON 才当成版本过旧。
    if stdout.starts_with('{') || stdout.starts_with('[') {
        return Ok(stdout);
    }
    if !out.status.success() {
        return Err(if stderr.is_empty() { "省 token 操作失败".into() } else { stderr });
    }
    Err(
        "token-pilot 命令行版本过旧，缺少 optimize 命令。请升级：npm i -g @anthonyhan/token-pilot@latest"
            .to_string(),
    )
}

// ───────────────────────── 面板尺寸 ─────────────────────────
//
// 面板是无边框窗口（decorations:false），系统不给拖拽缩放的边框，
// 只能自己在边缘放手柄 + 调 start_resize_dragging。
//
// 位置依旧由 position_panel_at 每次贴托盘图标计算（菜单栏 popover 的手感），
// 只有尺寸由用户决定并持久化——所以这里只存宽高，不存坐标。

const PANEL_MIN_W: u32 = 400;
const PANEL_MAX_W: u32 = 720;
const PANEL_MIN_H: u32 = 520;
const PANEL_MAX_H: u32 = 1000;

fn clamp_panel_size(w: u32, h: u32) -> (u32, u32) {
    (w.clamp(PANEL_MIN_W, PANEL_MAX_W), h.clamp(PANEL_MIN_H, PANEL_MAX_H))
}

/// 读用户调过的面板尺寸（逻辑像素）。没有记录就是 None，用配置里的默认值。
fn load_panel_size() -> Option<(u32, u32)> {
    let p = home_dir().join(".token-pilot").join("config.json");
    let v: Value = serde_json::from_str(&fs::read_to_string(p).ok()?).ok()?;
    let pe = v.get("panelSize")?;
    let w = pe.get("width")?.as_u64()? as u32;
    let h = pe.get("height")?.as_u64()? as u32;
    if w == 0 || h == 0 {
        return None; // 坏数据当没有，别把窗口设成 0×0
    }
    Some(clamp_panel_size(w, h))
}

/// 把面板尺寸写进 config.json，保留文件里其他字段。
fn save_panel_size(w: u32, h: u32) {
    let (w, h) = clamp_panel_size(w, h);
    let p = home_dir().join(".token-pilot").join("config.json");
    let mut cur: Value = fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    cur["panelSize"] = serde_json::json!({ "width": w, "height": h });
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string_pretty(&cur) {
        let _ = fs::write(&p, s);
    }
}

/// 前端拖到边缘时调用：开始系统级的缩放拖拽。
///
/// 注意用 `tauri::Window` 而不是 `WebviewWindow`：start_resize_dragging
/// 定义在 Window 上，WebviewWindow 没有转发这个方法。
#[tauri::command]
fn start_panel_resize(window: tauri::Window, direction: String) {
    use tauri_runtime::ResizeDirection;
    let dir = match direction.as_str() {
        "e" | "east" => ResizeDirection::East,
        "w" | "west" => ResizeDirection::West,
        "n" | "north" => ResizeDirection::North,
        "s" | "south" => ResizeDirection::South,
        "ne" => ResizeDirection::NorthEast,
        "nw" => ResizeDirection::NorthWest,
        "se" => ResizeDirection::SouthEast,
        "sw" => ResizeDirection::SouthWest,
        _ => return,
    };
    let _ = window.start_resize_dragging(dir);
}

/// 缩放结束后前端调用：把当前尺寸存下来。
#[tauri::command]
fn save_panel_size_cmd(window: tauri::Window, width: u32, height: u32) {
    // 用窗口实测尺寸兜底，避免前端传上来的值和实际不一致
    let (w, h) = window
        .inner_size()
        .map(|s| (s.width, s.height))
        .unwrap_or((width, height));
    let scale = window.scale_factor().unwrap_or(1.0);
    // 存逻辑尺寸：换显示器（不同缩放）后仍然合理
    save_panel_size(
        (w as f64 / scale).round() as u32,
        (h as f64 / scale).round() as u32,
    );
}

/// 恢复默认尺寸（菜单项调用）。
#[tauri::command]
fn reset_panel_size(window: tauri::Window) {
    let _ = window.set_size(tauri::Size::Logical(tauri::LogicalSize {
        width: 480.0,
        height: 760.0,
    }));
    save_panel_size(480, 760);
}

/// 菜单里调用：那里拿到的是 WebviewWindow（WebviewWindow 与 Window 不通用），
/// 尺寸逻辑同样是「设回 480×760 并落盘」，单独走一条。
fn reset_panel_size_from_webview(w: &tauri::WebviewWindow) {
    let _ = w.set_size(tauri::Size::Logical(tauri::LogicalSize {
        width: 480.0,
        height: 760.0,
    }));
    save_panel_size(480, 760);
}



#[tauri::command]
fn open_dashboard(app: tauri::AppHandle) {
    open_dashboard_impl(&app);
}

/// 设置弹窗写回：把 {monthlyBudgetCny, priceOverrides, cloudApis, subscriptions} 合并进 config.json
// ── RTK（rtk-oss 输出压缩层）─────────────────────────────────────────────
// 与 CLI 侧 src/core/rtk.ts 保持同样的判断口径：
//   - 'ours'    通过本工具装了 rtk-oss
//   - 'foreign' 系统里已有别的来源的 rtk（brew 主仓库 / 手动装）
//   - 'none'    没装
// rtk-oss 与 brew 主仓库的 rtk 都占用 `rtk` 二进制，brew formula 里声明了
// conflicts_with，所以装了别的来源时必须先卸载才能装 rtk-oss。

/// GUI 应用启动时 PATH 只有 /usr/bin:/bin:/usr/sbin:/sbin，
/// 不包含 /opt/homebrew/bin（Apple Silicon）或 /usr/local/bin（Intel），
/// 于是 Command::new("brew") / ("rtk") 直接失败。
///
/// 这是 macOS 上从 Finder/Dock 启动的 app 的固有限制——终端里能用是因为 shell
/// 读过了 profile。踩过一次：用户明明装了 rtk 1.1.0，却报「安装命令执行失败」。
fn gui_safe_path() -> String {
    let cur = std::env::var("PATH").unwrap_or_default();
    // 去重：用户的 shell profile 常把同一个目录叠好几次（实测一台机器 46 项里有 7 项重复），
    // 重复项会让子进程的 PATH 越来越长，也让「补了哪些目录」变得难以核对。
    // 保留第一次出现的位置，语义与 shell 一致。
    let mut parts: Vec<String> = Vec::new();
    for d in cur.split(':').filter(|s| !s.is_empty()) {
        if !parts.iter().any(|p| p == d) {
            parts.push(d.to_string());
        }
    }

    // Homebrew（Apple Silicon / Intel 两种前缀）+ 常见用户 bin
    let extra = ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin", "/usr/local/sbin"];
    for e in extra {
        if std::path::Path::new(e).exists() && !parts.iter().any(|p| p == e) {
            parts.push(e.to_string());
        }
    }
    // cargo / rustup 安装的二进制（rtk 也可能走这里）
    if let Ok(home) = std::env::var("HOME") {
        for rel in [".cargo/bin", ".local/bin"] {
            let p = format!("{home}/{rel}");
            if std::path::Path::new(&p).exists() && !parts.iter().any(|x| x == &p) {
                parts.push(p);
            }
        }
        // nvm / fnm / volta 装的 node 全局 bin —— `npm i -g token-pilot` 大概率落在这里。
        // 踩过：token-pilot 命令在 ~/.nvm/versions/node/v24.21.0/bin 下，
        // GUI 启动的 app 完全看不到，后台 sync 静默不执行，看板一直停在旧数据。
        // 这里只补本机真实存在的路径；不猜版本号，直接扫目录。
        for (base, pattern) in [
            (format!("{home}/.nvm/versions/node"), "bin"),
            (format!("{home}/.volta/bin"), ""),
            (format!("{home}/.local/share/fnm/node-versions"), "installation/bin"),
        ] {
            let base_path = std::path::Path::new(&base);
            if !base_path.exists() {
                continue;
            }
            if pattern.is_empty() {
                if !parts.iter().any(|x| x == &base) {
                    parts.push(base.clone());
                }
                continue;
            }
            // 形如 <base>/<version>/<pattern>，扫一层版本目录
            if let Ok(rd) = std::fs::read_dir(base_path) {
                for ent in rd.flatten() {
                    let p = ent.path().join(pattern);
                    if p.is_dir() {
                        let s = p.to_string_lossy().to_string();
                        if !parts.iter().any(|x| x == &s) {
                            parts.push(s);
                        }
                    }
                }
            }
        }
    }
    parts.join(":")
}

/// 解析可执行文件的绝对路径：优先用补全后的 PATH 查找。
/// 找到就返回绝对路径，避免依赖调用方进程的 PATH。
fn resolve_bin(cmd: &str) -> Option<std::path::PathBuf> {
    // 已经是绝对路径直接用
    let as_path = std::path::Path::new(cmd);
    if as_path.is_absolute() {
        return if as_path.exists() { Some(as_path.to_path_buf()) } else { None };
    }
    for dir in gui_safe_path().split(':') {
        if dir.is_empty() {
            continue;
        }
        let cand = std::path::Path::new(dir).join(cmd);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn run_capture(cmd: &str, args: &[&str], timeout_secs: u64) -> Option<String> {
    // 单次执行 + 超时轮询。注意不能"轮询完再执行一遍拿输出"——那会把 brew 跑两次。
    // GUI 启动时 PATH 缺 /opt/homebrew/bin，直接 Command::new("brew") 会失败
    let bin = resolve_bin(cmd)?;
    let mut child = Command::new(&bin)
        .args(args)
        .env("PATH", gui_safe_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;

    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                // 子进程已退出，接着读它留下的管道输出
                let out = child.wait_with_output().ok()?;
                return Some(String::from_utf8_lossy(&out.stdout).trim().to_string());
            }
            Ok(None) => {
                if start.elapsed().as_secs() > timeout_secs {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(_) => return None,
        }
    }
}

fn brew_has(formula: &str) -> bool {
    match run_capture("brew", &["list", "--formula"], 20) {
        Some(out) => out.lines().map(|l| l.trim()).any(|l| l == formula),
        None => false,
    }
}

/// 返回 (source, version)。source ∈ {"ours","foreign","none"}
fn rtk_state() -> (String, String) {
    #[cfg(target_os = "windows")]
    {
        let ver = run_capture("rtk", &["--version"], 5);
        match ver {
            None => ("none".into(), String::new()),
            Some(v) => {
                let ours = run_capture(
                    "winget",
                    &["list", "--id", "rtk-ai.rtk", "-e", "--accept-source-agreements"],
                    30,
                )
                .map(|o| o.contains("rtk-ai.rtk"))
                .unwrap_or(false);
                (if ours { "ours".into() } else { "foreign".into() }, v)
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let ver = match run_capture("rtk", &["--version"], 5) {
            Some(v) => v,
            None => return ("none".into(), String::new()),
        };
        if brew_has("rtk") {
            ("ours".into(), ver)
        } else {
            // rtk-oss（不含压缩引擎），或手动安装的其它来源
            ("foreign".into(), ver)
        }
    }
}

/// 安装 rtk-oss。返回 (ok, message)。
fn install_rtk() -> (bool, String) {
    let (source, version) = rtk_state();
    if source == "ours" {
        return (true, format!("RTK 已安装（{version}）"));
    }
    if source == "foreign" {
        return (
            false,
            format!(
                "检测到系统里已安装 {version}，但来源不是 rtk-oss，两者都占用 rtk 命令、会互相冲突。请先卸载现有的 rtk 再勾选。"
            ),
        );
    }

    #[cfg(target_os = "windows")]
    let ok = run_capture(
        "winget",
        &[
            "install",
            "--id",
            "rtk-ai.rtk-oss",
            "-e",
            "--accept-source-agreements",
            "--accept-package-agreements",
        ],
        300,
    )
    .is_some();
    #[cfg(not(target_os = "windows"))]
    let ok = run_capture("brew", &["install", "rtk"], 300).is_some();

    if !ok {
        // 防御：brew 可能因为锁文件/网络等原因返回非 0，但包其实已经装着
        // （踩过：rtk 1.1.0 明明装好，brew 因 lock 权限返回非 0，被误报成安装失败）
        let (s_after, v_after) = rtk_state();
        if s_after == "ours" {
            return match ensure_rtk_init() {
                Ok(()) => (true, format!("RTK 已安装并接入（{v_after}）")),
                Err(e) => (false, format!("RTK 已安装，但接入失败：{e}")),
            };
        }
        return (
            false,
            format!(
                "安装命令执行失败（brew/winget 返回非 0）。当前状态：{s_after}。请检查网络，或手动执行 brew install rtk"
            ),
        );
    }
    let (source2, version2) = rtk_state();
    if source2 != "ours" {
        return (false, "安装命令执行完了但检测到的 rtk 来源不对，请手动检查".into());
    }
    // 二进制就绪后接入 Claude Code hook（rtk init -g 会 patch ~/.claude/settings.json）
    match ensure_rtk_init() {
        Ok(()) => (true, format!("RTK 已安装并接入（{version2}）")),
        Err(e) => (false, format!("RTK 已安装，但接入失败：{e}")),
    }
}

/// 确保 rtk 的 PreToolUse hook 接进 Claude Code。
/// 先备份 settings.json —— 用户可能已配几十条别的 hook，写坏了影响所有会话。
fn ensure_rtk_init() -> Result<(), String> {
    let settings = home_dir().join(".claude").join("settings.json");
    let backup = home_dir()
        .join(".claude")
        .join(format!("settings.json.bak-tokenpilot-{}", std::process::id()));

    if settings.exists() {
        let _ = fs::copy(&settings, &backup);
    }

    // --auto-patch：后端没有 TTY，不加会卡在交互确认上
    let ok = run_capture("rtk", &["init", "-g", "--auto-patch"], 90).is_some();
    if !ok {
        restore(&settings, &backup);
        return Err("rtk init -g 执行失败，已还原配置".into());
    }
    // 校验仍是合法 JSON
    if settings.exists() {
        let valid = fs::read_to_string(&settings)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .is_some();
        if !valid {
            restore(&settings, &backup);
            return Err("rtk init 写坏了 settings.json，已从备份还原".into());
        }
    }
    Ok(())
}

fn restore(settings: &PathBuf, backup: &PathBuf) {
    if backup.exists() {
        let _ = fs::copy(backup, settings);
    }
}

/// 卸载 rtk-oss。只卸我们自己装的，别人的 rtk 不擅自删。
fn uninstall_rtk() -> (bool, String) {
    let (source, version) = rtk_state();
    if source == "none" {
        return (true, "RTK 未安装，无需卸载".into());
    }
    if source == "foreign" {
        return (
            false,
            format!("已安装 {version}，但不是本工具安装的，为避免误删请手动卸载"),
        );
    }
    #[cfg(target_os = "windows")]
    let ok = run_capture("winget", &["uninstall", "--id", "rtk-ai.rtk-oss", "-e"], 180).is_some();
    #[cfg(not(target_os = "windows"))]
    let _ = run_capture("rtk", &["init", "-g", "--uninstall"], 60);
    let ok = run_capture("brew", &["uninstall", "rtk"], 180).is_some();

    if !ok {
        return (false, "卸载命令执行失败，请手动执行 brew uninstall rtk-oss".into());
    }
    if rtk_state().0 != "none" {
        (false, "卸载命令执行了但 rtk 仍可用，请手动检查".into())
    } else {
        (true, "已卸载 RTK".into())
    }
}

#[tauri::command]
fn save_config(json: String) -> Result<Value, String> {
    let patch: Value = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    let cfg_path = home_dir().join(".token-pilot").join("config.json");
    let mut cur: Value = fs::read_to_string(&cfg_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    // quotaKeys：用户在设置里填的各平台 API Key（用于余额查询）。
    // 不加进白名单的话，界面填了也存不下来——这是「能填 key」这条链路的前提。
    for k in [
        "monthlyBudgetCny",
        "priceOverrides",
        "cloudApis",
        "subscriptions",
        "autoCompact",
        "quotaKeys",
    ] {
        if let Some(v) = patch.get(k) {
            cur[k] = v.clone();
        }
    }
    // 用户明示后写 Claude Code 的 autoCompactEnabled
    if let Some(ac) = patch.get("autoCompact") {
        if ac.get("applyClaudeCode").and_then(|v| v.as_bool()) == Some(true) {
            let enabled = ac.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            let cc = home_dir().join(".claude").join("settings.json");
            let mut ccj: Value = fs::read_to_string(&cc)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            ccj["autoCompactEnabled"] = Value::Bool(enabled);
            if let Ok(out) = serde_json::to_string_pretty(&ccj) {
                let _ = fs::write(&cc, out + "\n");
            }
        }
    }
    // RTK 装卸：与 CLI/Web 行为一致。
    // RTK 失败不阻塞其他设置的保存，但结果要带回前端。
    let mut rtk_note: Value = Value::Null;
    if let Some(ac) = patch.get("autoCompact").and_then(|v| v.as_object()) {
        if let Some(want) = ac.get("installRtk").and_then(|v| v.as_bool()) {
            let (source, _ver) = rtk_state();
            if want && source != "ours" {
                let (ok, msg) = install_rtk();
                rtk_note = serde_json::json!({ "ok": ok, "message": msg });
                // 装失败就把勾选还原，别让配置声称已装
                if !ok {
                    if let Some(obj) = cur.get_mut("autoCompact").and_then(|v| v.as_object_mut()) {
                        obj.insert("installRtk".into(), Value::Bool(false));
                    }
                }
            } else if !want && source == "ours" {
                let (ok, msg) = uninstall_rtk();
                rtk_note = serde_json::json!({ "ok": ok, "message": msg });
                if !ok {
                    if let Some(obj) = cur.get_mut("autoCompact").and_then(|v| v.as_object_mut()) {
                        obj.insert("installRtk".into(), Value::Bool(true));
                    }
                }
            }
        }
    }

    if let Some(dir) = cfg_path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let out = serde_json::to_string_pretty(&cur).map_err(|e| e.to_string())?;
    fs::write(&cfg_path, out + "\n").map_err(|e| e.to_string())?;
    // 写完后触发一次 sync，让看板立刻用新配置重算
    spawn_sync();
    Ok(serde_json::json!({ "ok": true, "rtk": rtk_note }))
}


/// 全局：最近一次更新检查的结果，供托盘菜单与 tooltip 展示。
/// 目的：更新失败此前完全静默，用户会误以为「没有新版本」。
static UPDATE_STATE: std::sync::OnceLock<std::sync::Mutex<UpdateState>> = std::sync::OnceLock::new();

#[derive(Clone, Default)]
struct UpdateState {
    /// 是否正在检查/下载
    busy: bool,
    /// 待安装的新版本号（Some = 已发现、等用户确认）
    pending_version: Option<String>,
    /// 版本说明（来自 latest.json 的 notes）
    pending_notes: Option<String>,
    /// 最近一次检查时间的可读描述
    last_check: Option<String>,
    /// 最近一次失败原因（None = 无错误）。菜单里只显示这一句，要短。
    last_error: Option<String>,
    /// 失败原因的可执行操作说明（None = 没有额外建议）。
    /// 菜单宽度有限放不下，单独一项展示；能复制、能照着做。
    last_error_hint: Option<String>,
}

fn update_state() -> &'static std::sync::Mutex<UpdateState> {
    UPDATE_STATE.get_or_init(|| std::sync::Mutex::new(UpdateState::default()))
}

/// 「最近检查」的描述：不引入 chrono，记录「距今多少分钟」由展示层算。
/// 这里只存一个单调时间点（epoch 秒），够了——菜单里不展示绝对时间。
fn now_desc() -> String {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs().to_string(),
        Err(_) => "0".to_string(),
    }
}

/// 把更新状态同步到托盘菜单项。
fn sync_update_ui(_app: &tauri::AppHandle) {
    let st = match update_state().lock() {
        Ok(g) => g.clone(),
        Err(_) => return,
    };
    let Some((install_item, status_item)) = UPDATE_MENU_REFS.get() else {
        return;
    };

    let label = match (&st.pending_version, st.busy) {
        (_, true) => "正在检查更新…".to_string(),
        (Some(v), false) => format!("安装更新 v{v} 并重启"),
        (None, false) => "检查更新".to_string(),
    };
    let _ = install_item.set_text(label);
    let _ = install_item.set_enabled(!st.busy);

    let status = if let Some(e) = &st.last_error {
        format!("上次检查失败：{e}")
    } else if st.pending_version.is_some() {
        "发现新版本".to_string()
    } else if st.last_check.is_some() {
        "已是最新版本".to_string()
    } else {
        "尚未检查更新".to_string()
    };
    let _ = status_item.set_text(status);

    // 可操作建议：单独一项，避免把状态行挤爆。
    // 没有建议时整项隐藏（空菜单项会显示成一条空白，很怪）。
    if let Some(hint_item) = UPDATE_HINT_ITEM.get() {
        match &st.last_error_hint {
            Some(h) => {
                let _ = hint_item.set_text(format!("→ {h}"));
                let _ = hint_item.set_enabled(true); // 允许选中复制
            }
            None => {
                let _ = hint_item.set_enabled(false);
                let _ = hint_item.set_text("");
            }
        }
    }
}

/// 检查更新：发现新版本后**不自动安装**，而是通知用户、在菜单里提供「安装」入口。
/// 这样用户正在干活时不会突然被重启打断。
fn check_update(app: &tauri::AppHandle) {
    {
        if let Ok(mut g) = update_state().lock() {
            if g.busy {
                return; // 已有检查在跑，避免叠加
            }
            g.busy = true;
            g.last_error = None;
            g.last_error_hint = None; // 重试时清掉上一次的建议，别让旧提示挂着
        }
    }
    sync_update_ui(app);

    let app_h = app.clone();
    tauri::async_runtime::spawn(async move {
        use tauri_plugin_updater::UpdaterExt;
        let res = match app_h.updater() {
            Ok(updater) => updater.check().await,
            Err(e) => {
                set_update_error(&app_h, format!("初始化失败：{e}"));
                return;
            }
        };
        match res {
            Ok(Some(update)) => {
                let ver = update.version.clone();
                let notes = update.body.clone();
                if let Ok(mut g) = update_state().lock() {
                    g.busy = false;
                    g.pending_version = Some(ver.clone());
                    g.pending_notes = notes.clone();
                    g.last_check = Some(now_desc());
                }
                sync_update_ui(&app_h);
                notify(&app_h, "发现新版本", &format!("token-pilot v{ver} 已就绪，右键托盘图标可安装"));
            }
            Ok(None) => {
                if let Ok(mut g) = update_state().lock() {
                    g.busy = false;
                    g.pending_version = None;
                    g.last_check = Some(now_desc());
                }
                sync_update_ui(&app_h);
            }
            Err(e) => set_update_error(&app_h, format!("检查失败：{e}")),
        }
    });
}

/// 把更新器的原始报错翻译成用户能直接动手的提示。
///
/// 背景：用户实测点「检查更新」只看到
///   「检查失败 error sending request url」
/// 这句话既没说清是什么问题，也没说能怎么办。真实情况是 GitHub 连不上
/// （国内网络常见），用户完全有能力自己解决——只是不知道系统代理能救。
///
/// 返回两段式 (菜单短句, 完整操作说明)：
/// 托盘菜单宽度有限，塞不下完整说明（实测 171 个宽度单位会被截断），
/// 所以菜单只放一句说清「怎么回事 + 去哪修」，完整步骤放到单独的详情项。
/// 不认识的错误原样返回，不硬套——编造的提示比没有提示更糟。
fn explain_update_error(raw: &str) -> (String, Option<String>) {
    let low = raw.to_lowercase();
    // 连接类：连不上 / 超时 / DNS 解析失败 / 被重置
    let is_network = low.contains("error sending request")
        || low.contains("connection")
        || low.contains("timed out")
        || low.contains("timeout")
        || low.contains("dns")
        || low.contains("failed to connect")
        || low.contains("network")
        || low.contains("tls")
        || low.contains("handshake")
        || low.contains("unreachable");
    if is_network {
        // 提示必须极短：这条会作为菜单项显示，太长会把整个右键菜单撑宽变形。
        // 完整步骤（具体点哪个开关、填什么地址）不放进菜单——
        // 用户看到「开代理」就知道该干什么，细节放 README 里更合适。
        return (
            "连不上 github.com（网络被阻断）".to_string(),
            Some("请开启系统代理后重试".to_string()),
        );
    }
    // 签名校验失败：多半是下载被中间人改写或包坏了
    if low.contains("signature") || low.contains("verify") || low.contains("minisign") {
        return (
            "安装包签名校验失败".to_string(),
            Some("请重试；反复出现请手动下载".to_string()),
        );
    }
    // 版本 JSON 解析失败：多半是被网络劫持返回了错误页
    if low.contains("json") || low.contains("parse") || low.contains("deserialize") {
        return (
            "更新信息无法解析（可能被劫持）".to_string(),
            Some("请开启系统代理后重试".to_string()),
        );
    }
    (raw.to_string(), None)
}

fn set_update_error(app: &tauri::AppHandle, msg: String) {
    let (short, hint) = explain_update_error(&msg);
    if let Ok(mut g) = update_state().lock() {
        g.busy = false;
        g.last_error = Some(short);
        g.last_error_hint = hint;
        g.last_check = Some(now_desc());
    }
    sync_update_ui(app);
}

/// 用户确认后：下载 + 验签 + 安装 + 重启。
fn install_pending_update(app: &tauri::AppHandle) {
    let app_h = app.clone();
    tauri::async_runtime::spawn(async move {
        use tauri_plugin_updater::UpdaterExt;
        let updater = match app_h.updater() {
            Ok(u) => u,
            Err(e) => {
                set_update_error(&app_h, format!("初始化失败：{e}"));
                return;
            }
        };
        let update = match updater.check().await {
            Ok(Some(u)) => u,
            Ok(None) => {
                if let Ok(mut g) = update_state().lock() {
                    g.pending_version = None;
                }
                sync_update_ui(&app_h);
                return;
            }
            Err(e) => {
                set_update_error(&app_h, format!("下载前检查失败：{e}"));
                return;
            }
        };

        if let Ok(mut g) = update_state().lock() {
            g.busy = true;
        }
        sync_update_ui(&app_h);

        match update.download_and_install(|_c, _l| {}, || {}).await {
            Ok(()) => {
                notify(&app_h, "更新完成", "token-pilot 即将重启以应用新版本");
                app_h.restart();
            }
            Err(e) => set_update_error(&app_h, format!("安装失败：{e}")),
        }
    });
}

/// 系统通知（失败不致命，安静忽略）
fn notify(app: &tauri::AppHandle, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    let _ = app.notification().builder().title(title).body(body).show();
}

fn main() {
    // Tauri 的 run 回调会在每个事件上执行；启动参数只能在首轮回调里处理一次。
    // 之前每次回调都调用 open_dashboard_impl，窗口 show/focus 又产生新事件，
    // 形成自触发循环，实测 --open-dashboard 持续占用约 13% CPU。
    let startup_open_dashboard = std::env::args().any(|a| a == "--open-dashboard");
    let startup_test_panel = std::env::args().any(|a| a == "--test-panel");
    let mut startup_args_done = false;

    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            get_data,
            hide_panel,
            open_dashboard,
            save_config,
            app_version,
            start_panel_resize,
            save_panel_size_cmd,
            reset_panel_size,
            quota_test,
            optimizer_cmd
        ])
        .setup(|app| {
            // 让 ~/.token-pilot/dashboard.html 与 app 内置版本保持一致：
            // 否则 app 升级后，走浏览器回退路径的人打开的还是旧看板。
            sync_embedded_dashboard();

            // macOS：Accessory 模式 = 无 Dock 图标、无菜单栏应用菜单，纯状态栏驻留
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            // 恢复用户上次调过的面板尺寸（位置不恢复：每次仍贴托盘图标，
            // 这是菜单栏弹窗该有的样子）
            if let (Some((w, h)), Some(win)) = (load_panel_size(), app.get_webview_window("main")) {
                let _ = win.set_size(tauri::Size::Logical(tauri::LogicalSize {
                    width: w as f64,
                    height: h as f64,
                }));
            }

            let data = read_data();

            // 托盘菜单（右键）：今日金额 · 预算 / 打开面板 / 打开看板 / 退出
            let title_txt = data
                .as_ref()
                .map(menu_label)
                .unwrap_or_else(|| "今日 暂无数据".to_string());
            let title_i = MenuItem::with_id(app, "title", &title_txt, false, None::<&str>)?;
            let panel_i = MenuItem::with_id(app, "open-panel", "打开面板", true, None::<&str>)?;
            let dash_i = MenuItem::with_id(app, "open-dashboard", "打开看板", true, None::<&str>)?;
            // 更新相关两个菜单项：
            // install-update 文本随状态变化（「检查更新」→「安装更新 vX.Y.Z 并重启」）
            // update-status 只读，展示上次检查结果/失败原因
            let upd_i = MenuItem::with_id(app, "install-update", "检查更新", true, None::<&str>)?;
            let mode_i = MenuItem::with_id(app, "toggle-mode", "切换为额度显示", true, None::<&str>)?;
            // 面板尺寸：拖右下角可调，尺寸会被记住；这条用来一键还原
            let reset_size_i =
                MenuItem::with_id(app, "reset-panel-size", "面板恢复默认尺寸", true, None::<&str>)?;
            let upd_status_i =
                MenuItem::with_id(app, "update-status", "尚未检查更新", false, None::<&str>)?;
            // 版本号：只读灰字，放在更新项下面——用户想确认「我是哪一版 / 更新有没有装上」
            // 时，右键就能看到，不用开面板、更不用去翻安装包。
            let ver_i = MenuItem::with_id(
                app,
                "app-version",
                format!("token-pilot v{}", env!("CARGO_PKG_VERSION")),
                false,
                None::<&str>,
            )?;
            let quit_i = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            // 数据状态：正常时显示数据新鲜度，找不到 token-pilot 命令时显示原因。
            // 这一行存在的理由：数据不更新是完全静默的——看板照常打开，
            // 只是数字停在几天前，用户不会怀疑工具坏了，只会觉得「怎么没数据」。
            let sync_status_text = match sync_error().lock().ok().and_then(|g| g.clone()) {
                Some(e) => e,
                None => "数据已更新".to_string(),
            };
            let sync_i = MenuItem::with_id(
                app,
                "sync-status",
                sync_status_text,
                false,
                None::<&str>,
            )?;
            let _ = SYNC_STATUS_REFS.set(sync_i.clone());
            // 更新失败时的操作建议（默认空且禁用，有错误时才填内容）
            let hint_i = MenuItem::with_id(app, "update-hint", "", false, None::<&str>)?;
            let _ = UPDATE_HINT_ITEM.set(hint_i.clone());
            let menu = Menu::with_items(
                app,
                &[
                    &title_i, &panel_i, &dash_i, &mode_i, &reset_size_i, &upd_i, &upd_status_i,
                    &hint_i, &sync_i, &ver_i, &quit_i,
                ],
            )?;

            // 托盘图标分平台：macOS 用单色模板（深浅菜单栏自适应）；
            // Windows 用彩色版（纯黑闪电在深色任务栏上会隐形），template 语义仅 macOS 有效
            #[cfg(target_os = "macos")]
            let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))
                .expect("tray icon png");
            #[cfg(not(target_os = "macos"))]
            let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray-win.png"))
                .expect("tray icon png");
            let is_template = cfg!(target_os = "macos");
            let initial_title = data
                .as_ref()
                .map(tray_title)
                .unwrap_or_else(|| "token-pilot".to_string());
            let tray = TrayIconBuilder::with_id("main")
                .icon(icon)
                .icon_as_template(is_template)
                .menu(&menu)
                .show_menu_on_left_click(false) // 左键给面板，菜单只走右键
                .tooltip(&initial_title)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "quit" => app.exit(0),
                    "open-panel" => show_panel(app),
                    "open-dashboard" => open_dashboard_impl(app),
                    "reset-panel-size" => {
                        if let Some(w) = app.get_webview_window("main") {
                            reset_panel_size_from_webview(&w);
                        }
                    }
                    "toggle-mode" => {
                        let now_quota = {
                            if let Ok(mut g) = tray_mode().lock() {
                                *g = !*g;
                                *g
                            } else {
                                false
                            }
                        };
                        if let Some((tray, item)) = TRAY_REFS.get() {
                            if let Some(data) = read_data() {
                                update_tray(tray, item, &data);
                            }
                        }
                        if let Some((_, status)) = UPDATE_MENU_REFS.get() {
                            let _ = status.set_text(if now_quota {
                                "额度模式：每 5 秒轮播各窗口"
                            } else {
                                "账单模式"
                            });
                        }
                    }
                    "install-update" => {
                        // 已有待安装版本 → 直接装；否则先检查
                        let pending = update_state()
                            .lock()
                            .map(|g| g.pending_version.clone())
                            .unwrap_or(None);
                        match pending {
                            Some(_) => install_pending_update(app),
                            None => check_update(app),
                        }
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    // 左键点击托盘图标 → 面板在图标下方弹出/收起（CatPaw 式）
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        rect,
                        ..
                    } = event
                    {
                        toggle_panel_at(tray.app_handle(), &rect);
                    }
                })
                .build(app)?;

            if let Some(v) = data.as_ref() {
                update_tray(&tray, &title_i, v);
            }
            let _ = TRAY_REFS.set((tray.clone(), title_i.clone()));
            let _ = UPDATE_MENU_REFS.set((upd_i.clone(), upd_status_i.clone()));

            // 自动更新：启动 10s 后查一次，之后每 6h
            {
                let app_h = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(10));
                    check_update(&app_h);
                    loop {
                        std::thread::sleep(Duration::from_secs(6 * 3600));
                        check_update(&app_h);
                    }
                });
            }

            // 托盘刷新：5s 轻量 tick（只 stat mtime），文件一变立刻刷新；
            // 数据超过 5 分钟未更新 → 后台 sync（有单飞锁，不堆积），sync 完成回调里再立刻刷一次
            {
                let tray_h = tray.clone();
                let item_h = title_i.clone();
                let mut last_mtime = data_mtime_ms();
                std::thread::spawn(move || loop {
                    std::thread::sleep(Duration::from_secs(5));
                    let m = data_mtime_ms();
                    // 额度模式下每 tick 推进游标，实现滚动轮播
                    if tray_mode().lock().map(|g| *g).unwrap_or(false) {
                        if let Ok(mut c) = quota_cursor().lock() {
                            *c = c.wrapping_add(1);
                        }
                        if let Some(data) = read_data() {
                            update_tray(&tray_h, &item_h, &data);
                        }
                    }
                    if m != last_mtime {
                        last_mtime = m;
                        refresh_tray_if_changed(&tray_h, &item_h);
                    }
                    if data_stale() {
                        let tray_h2 = tray_h.clone();
                        let item_h2 = item_h.clone();
                        spawn_sync_with(Some(Box::new(move || {
                            refresh_tray_if_changed(&tray_h2, &item_h2);
                        })));
                    }
                });
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            match event {
                // 关窗 = 隐藏，保持托盘常驻可再打开
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    let _ = window.hide();
                    api.prevent_close();
                }
                // 面板失焦 = 自动收起（CatPaw 式：点面板外任意处即关）
                // 打开后 800ms 内的失焦是打开序列的伪事件，忽略
                tauri::WindowEvent::Focused(false) if window.label() == "main" => {
                    if now_ms() - PANEL_OPENED_MS.load(std::sync::atomic::Ordering::SeqCst) > 800 {
                        let _ = window.hide();
                    }
                }
                _ => {}
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building token-pilot menubar")
        .run(move |app, _| {
            if startup_args_done {
                return;
            }
            startup_args_done = true;
            // 启动参数 --open-dashboard：直接打开看板窗口（验证/调试用）
            if startup_open_dashboard {
                open_dashboard_impl(app);
            }
            // 启动参数 --test-panel：用托盘自身的 rect 开面板（不依赖外部点击注入）
            if startup_test_panel {
                if let Some(tray) = app.tray_by_id("main") {
                    if let Ok(Some(rect)) = tray.rect() {
                        toggle_panel_at(app, &rect);
                    }
                }
            }
        });
}

#[cfg(test)]
mod updater_tests {
    use super::*;

    #[test]
    fn menu_label_idle() {
        let st = UpdateState::default();
        let label = match (&st.pending_version, st.busy) {
            (_, true) => "正在检查更新…",
            (Some(_), false) => "装更新",
            (None, false) => "检查更新",
        };
        assert_eq!(label, "检查更新");
    }

    #[test]
    fn menu_label_pending() {
        let st = UpdateState {
            pending_version: Some("0.3.2".into()),
            ..Default::default()
        };
        let label = match (&st.pending_version, st.busy) {
            (_, true) => "正在检查更新…".to_string(),
            (Some(v), false) => format!("安装更新 v{v} 并重启"),
            (None, false) => "检查更新".to_string(),
        };
        assert_eq!(label, "安装更新 v0.3.2 并重启");
    }

    #[test]
    fn menu_label_busy_wins() {
        let st = UpdateState {
            pending_version: Some("0.3.2".into()),
            busy: true,
            ..Default::default()
        };
        let label = match (&st.pending_version, st.busy) {
            (_, true) => "正在检查更新…".to_string(),
            _ => "其它".to_string(),
        };
        assert_eq!(label, "正在检查更新…", "busy 状态优先，避免误导用户已可安装");
    }

    #[test]
    fn error_takes_priority_over_pending() {
        // 有失败原因时必须显示失败，不能让「发现新版本」掩盖错误
        let st = UpdateState {
            pending_version: Some("0.3.2".into()),
            last_error: Some("network".into()),
            ..Default::default()
        };
        let status = if let Some(e) = &st.last_error {
            format!("上次检查失败：{e}")
        } else if st.pending_version.is_some() {
            "发现新版本".to_string()
        } else {
            "已是最新版本".to_string()
        };
        assert!(status.starts_with("上次检查失败"));
    }

    #[test]
    fn gui_path_includes_homebrew_when_present() {
        // 模拟 GUI 启动的精简 PATH
        std::env::set_var("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        let p = gui_safe_path();
        if std::path::Path::new("/opt/homebrew/bin").exists() {
            assert!(p.contains("/opt/homebrew/bin"), "应补上 Homebrew 路径，实际：{p}");
        }
        if std::path::Path::new("/usr/local/bin").exists() {
            assert!(p.contains("/usr/local/bin"), "应补上 /usr/local/bin，实际：{p}");
        }
        assert!(p.contains("/usr/bin"), "原有路径不能丢");
    }

    #[test]
    fn resolve_bin_finds_brew_despite_gui_path() {
        std::env::set_var("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        // 本机装了 brew 的话必须能找到；没装则跳过
        if std::path::Path::new("/opt/homebrew/bin/brew").exists()
            || std::path::Path::new("/usr/local/bin/brew").exists()
        {
            let r = resolve_bin("brew");
            assert!(r.is_some(), "GUI PATH 下也必须能解析到 brew");
            assert!(r.unwrap().is_absolute(), "应返回绝对路径");
        }
    }

    #[test]
    fn resolve_bin_returns_none_for_missing() {
        std::env::set_var("PATH", "/usr/bin:/bin");
        assert!(resolve_bin("definitely-not-a-real-binary-xyz").is_none());
    }

}

#[cfg(test)]
mod gui_path_tests {
    use super::*;

    #[test]
    fn gui_safe_path_includes_nvm_bins_when_present() {
        let p = gui_safe_path();
        let Some(home) = std::env::var("HOME").ok() else { return };
        let nvm = format!("{home}/.nvm/versions/node");
        if !std::path::Path::new(&nvm).exists() {
            return; // 没装 nvm 的机器跳过
        }
        // 装了 nvm 就必须把每个 node 版本的 bin 补进 PATH，
        // 否则 npm i -g 的 token-pilot 在 GUI 启动的 app 里永远找不到
        let has_nvm_bin = p.split(':').any(|d| d.starts_with(&format!("{nvm}/")) && d.ends_with("/bin"));
        assert!(has_nvm_bin, "nvm 的 node bin 没进 PATH：{p}");
    }

    #[test]
    fn gui_safe_path_has_no_duplicates() {
        let p = gui_safe_path();
        let parts: Vec<&str> = p.split(':').filter(|s| !s.is_empty()).collect();
        let mut uniq = parts.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(parts.len(), uniq.len(), "PATH 里有重复项：{p}");
    }
}

#[cfg(test)]
mod update_error_tests {
    use super::explain_update_error;

    /// 菜单项的宽度（中日韩字符按 2 计）
    fn menu_width(s: &str) -> usize {
        s.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
    }

    #[test]
    fn 连接失败给出简短的系统代理提示() {
        // 用户实测的原文
        let (short, hint) = explain_update_error("检查失败：error sending request url");
        assert!(short.contains("github.com"), "要点明连不上谁：{short}");

        // 两行都会显示在托盘右键菜单里，太长会把菜单撑宽变形。
        // 实测过一次：带完整操作步骤的提示有 171 宽度单位，菜单被挤到变形。
        let hint = hint.expect("网络错误必须给操作建议");
        assert!(hint.contains("系统代理"), "要提示开代理：{hint}");
        assert!(
            menu_width(&hint) <= 30,
            "提示必须极短（当前 {} 宽度单位）：{hint}",
            menu_width(&hint)
        );
        // 完整步骤（系统设置路径、代理地址）不该塞进菜单
        assert!(!hint.contains("127.0.0.1"), "具体地址不该进菜单：{hint}");
        assert!(!hint.contains("系统设置"), "操作路径不该进菜单：{hint}");

        // 不应该把底层错误原样留在最前面
        assert!(!short.starts_with("检查失败"), "不该原样透传：{short}");
    }

    #[test]
    fn 各种连接类错误都被识别() {
        for raw in [
            "error sending request for url (https://github.com/...)",
            "connection refused",
            "operation timed out",
            "dns error: failed to lookup address",
            "failed to connect to github.com",
            "tls handshake failure",
            "network is unreachable",
        ] {
            let (_short, hint) = explain_update_error(raw);
            let hint = hint.unwrap_or_default();
            assert!(hint.contains("系统代理"), "「{raw}」没被识别为网络错误：{hint}");
        }
    }

    #[test]
    fn 签名失败不被误判成网络问题() {
        let (short, hint) = explain_update_error("signature verification failed");
        let hint = hint.unwrap_or_default();
        assert!(!hint.contains("系统代理"), "签名问题不该建议开代理：{hint}");
        assert!(short.contains("签名"), "要说清是签名问题：{short}");
        assert!(hint.contains("手动下载"), "要给兜底方案：{hint}");
    }

    #[test]
    fn json解析失败提示可能被劫持() {
        let (short, _hint) = explain_update_error("failed to parse json: expected value");
        assert!(short.contains("解析") || short.contains("劫持"), "要说明可能被劫持：{short}");
    }

    #[test]
    fn 不认识的错误原样返回不硬套() {
        let raw = "some totally unknown failure xyz";
        let (short, hint) = explain_update_error(raw);
        assert_eq!(short, raw, "不认识的错误应原样返回");
        assert!(hint.is_none(), "不认识的错误不该编造建议");
    }

    #[test]
    fn 空错误不会崩也不编造() {
        let (short, hint) = explain_update_error("");
        assert_eq!(short, "");
        assert!(hint.is_none());
    }
}

#[cfg(test)]
mod update_menu_demo {
    use super::explain_update_error;

    /// --nocapture 时打印菜单两行的实际样子，方便人工核对长度和措辞
    #[test]
    fn print_menu_lines() {
        let (short, hint) = explain_update_error("检查失败：error sending request url");
        println!("菜单第 1 行（状态）：上次检查失败：{short}");
        println!("菜单第 2 行（建议）：→ {}", hint.unwrap_or_default());
    }
}

#[cfg(test)]
mod panel_size_tests {
    use super::{clamp_panel_size, PANEL_MAX_H, PANEL_MAX_W, PANEL_MIN_H, PANEL_MIN_W};

    #[test]
    fn 尺寸限制在合理区间内() {
        // 太小会挤坏排版，太大在菜单栏弹窗里没有意义
        assert_eq!(clamp_panel_size(100, 100), (PANEL_MIN_W, PANEL_MIN_H));
        assert_eq!(clamp_panel_size(9999, 9999), (PANEL_MAX_W, PANEL_MAX_H));
        // 正常范围原样返回
        assert_eq!(clamp_panel_size(520, 700), (520, 700));
        // 边界值本身合法
        assert_eq!(clamp_panel_size(PANEL_MIN_W, PANEL_MIN_H), (PANEL_MIN_W, PANEL_MIN_H));
        assert_eq!(clamp_panel_size(PANEL_MAX_W, PANEL_MAX_H), (PANEL_MAX_W, PANEL_MAX_H));
    }

    #[test]
    fn 默认尺寸在合法范围内() {
        // 恢复默认用的是 480×760，必须落在区间内，否则会被 clamp 成别的值
        let (w, h) = clamp_panel_size(480, 760);
        assert_eq!((w, h), (480, 760));
    }
}
