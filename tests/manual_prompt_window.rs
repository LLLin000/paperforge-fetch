#![cfg(target_os = "windows")]

use paperforge_fetch::domain::PendingManualAction;
use paperforge_fetch::events::EventBus;
use paperforge_fetch::ui_server::{close_active_prompt, launch_manual_assist_prompt};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct WinInfo {
    title: String,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

fn powershell(script: &str) -> String {
    let output = Command::new("powershell")
        .args(["-NoProfile", "-Command", script])
        .output()
        .expect("powershell");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn list_windows() -> Vec<WinInfo> {
    let script = r#"
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class PfWin {
  [StructLayout(LayoutKind.Sequential)]
  public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
  [DllImport("user32.dll")]
  public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
  [DllImport("user32.dll")]
  public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
}
"@
[PfWin]::SetProcessDpiAwarenessContext([IntPtr]::new(-4)) | Out-Null
Get-Process chrome,msedge,paperforge-widget -ErrorAction SilentlyContinue |
  Where-Object { $_.MainWindowTitle } |
  ForEach-Object {
    $r = New-Object PfWin+RECT
    [PfWin]::GetWindowRect($_.MainWindowHandle, [ref]$r) | Out-Null
    "{0}|{1}|{2}|{3}|{4}" -f $_.MainWindowTitle, $r.Left, $r.Top, $r.Right, $r.Bottom
  }
"#;
    let text = powershell(script);
    let mut out = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(5, '|');
        let (Some(title), Some(l), Some(t), Some(r), Some(b)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            continue;
        };
        let (Ok(left), Ok(top), Ok(right), Ok(bottom)) = (
            l.trim().parse::<i32>(),
            t.trim().parse::<i32>(),
            r.trim().parse::<i32>(),
            b.trim().parse::<i32>(),
        ) else {
            continue;
        };
        out.push(WinInfo {
            title: title.to_string(),
            left,
            top,
            right,
            bottom,
        });
    }
    out
}

fn screen_size() -> (i32, i32) {
    let script = r#"
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class PfScreen {
  [DllImport("user32.dll")]
  public static extern int GetSystemMetrics(int index);
  [DllImport("user32.dll")]
  public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
}
"@
[PfScreen]::SetProcessDpiAwarenessContext([IntPtr]::new(-4)) | Out-Null
"{0},{1}" -f [PfScreen]::GetSystemMetrics(0), [PfScreen]::GetSystemMetrics(1)
"#;
    let text = powershell(script);
    let mut parts = text.trim().split(',');
    let w = parts.next().and_then(|x| x.parse().ok()).unwrap_or(1920);
    let h = parts.next().and_then(|x| x.parse().ok()).unwrap_or(1080);
    (w, h)
}

#[allow(dead_code)]
fn focus_widget() {
    let script = r#"
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class PfFocus {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT rect);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
}
"@
[PfFocus]::SetProcessDpiAwarenessContext([IntPtr]::new(-4)) | Out-Null
$p = Get-Process paperforge-widget -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowTitle } | Select-Object -First 1
if ($p) {
  [PfFocus]::ShowWindow($p.MainWindowHandle, 5) | Out-Null
  [PfFocus]::BringWindowToTop($p.MainWindowHandle) | Out-Null
  [PfFocus]::SetForegroundWindow($p.MainWindowHandle) | Out-Null
  $r = New-Object PfFocus+RECT
  [PfFocus]::GetWindowRect($p.MainWindowHandle, [ref]$r) | Out-Null
  $cx = [int](($r.Left + $r.Right) / 2)
  $cy = [int](($r.Top + $r.Bottom) / 2)
  [PfFocus]::SetCursorPos($cx, $cy) | Out-Null
  Start-Sleep -Milliseconds 120
  [PfFocus]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
  Start-Sleep -Milliseconds 80
  [PfFocus]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
}
"#;
    let _ = powershell(script);
}

#[link(name = "user32")]
unsafe extern "system" {
    fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    fn SetCursorPos(x: i32, y: i32) -> i32;
    fn mouse_event(flags: u32, dx: u32, dy: u32, data: u32, extra: usize);
}

fn ensure_dpi_aware() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(-4);
    });
}

fn set_cursor(x: i32, y: i32) {
    ensure_dpi_aware();
    unsafe {
        let _ = SetCursorPos(x, y);
    }
}

fn drag(x1: i32, y1: i32, x2: i32, y2: i32) {
    ensure_dpi_aware();
    unsafe {
        let _ = SetCursorPos(x1, y1);
        std::thread::sleep(Duration::from_millis(150));
        mouse_event(0x0002, 0, 0, 0, 0);
        std::thread::sleep(Duration::from_millis(150));
    }
    for i in 1..=10 {
        let x = x1 + (x2 - x1) * i / 10;
        let y = y1 + (y2 - y1) * i / 10;
        unsafe {
            let _ = SetCursorPos(x, y);
        }
        std::thread::sleep(Duration::from_millis(35));
    }
    unsafe {
        mouse_event(0x0004, 0, 0, 0, 0);
    }
    std::thread::sleep(Duration::from_millis(250));
}

async fn hover_until_expanded(win: &WinInfo, min_height: i32) -> WinInfo {
    let cx = (win.left + win.right) / 2;
    let cy = (win.top + win.bottom) / 2;
    let mut latest = win.clone();
    for _ in 0..3 {
        let _ = tokio::task::spawn_blocking(|| set_cursor(20, 20)).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = tokio::task::spawn_blocking(move || set_cursor(cx, cy)).await;
        tokio::time::sleep(Duration::from_millis(900)).await;
        latest = wait_for_prompt(Duration::from_secs(2))
            .await
            .unwrap_or(latest);
        if latest.bottom - latest.top >= min_height {
            break;
        }
    }
    latest
}

async fn wait_for_prompt(timeout: Duration) -> Option<WinInfo> {
    let started = Instant::now();
    while started.elapsed() < timeout {
        let windows = tokio::task::spawn_blocking(list_windows)
            .await
            .unwrap_or_default();
        if let Some(w) = windows.into_iter().find(|w| w.title.contains("PaperForge")) {
            return Some(w);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    None
}

fn action() -> PendingManualAction {
    PendingManualAction {
        action_id: "man-prompt-smoke".into(),
        paper_key: "doi:10.1016/j.prompt.smoke.2026".into(),
        doi: Some("10.1016/j.prompt.smoke.2026".into()),
        url: "https://www.sciencedirect.com/science/article/pii/S1".into(),
        publisher: Some("Elsevier".into()),
        channel: "publisher_sso".into(),
        scope: Some("publisher:elsevier".into()),
        reason: "Need institutional SSO".into(),
        solvable: true,
        instructions: Some("Sign in with your institution once.".into()),
        created_at_ms: 1,
        timeout_secs: Some(30),
        state: "pending".into(),
    }
}

fn cleanup_prompt() {
    close_active_prompt();
    std::thread::sleep(Duration::from_millis(700));
}

#[tokio::test]
#[ignore = "requires local NSH widget binary and a desktop session"]
async fn nsh_widget_is_draggable_top_right_and_auto_collapses() {
    let widget = format!(
        "{}\\nsh-widget\\target\\debug\\paperforge-widget.exe",
        env!("CARGO_MANIFEST_DIR")
    );
    assert!(
        std::path::Path::new(&widget).is_file(),
        "build nsh-widget first: cargo build --manifest-path nsh-widget/Cargo.toml"
    );
    std::env::set_var("PAPERFORGE_WIDGET_BIN", &widget);
    cleanup_prompt();
    let _ = tokio::task::spawn_blocking(|| set_cursor(20, 20)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let (screen_w, _screen_h) = tokio::task::spawn_blocking(screen_size).await.unwrap();
    let bus = Arc::new(EventBus::new());
    let action = action();
    bus.manual_required(action.clone());
    launch_manual_assist_prompt(
        bus.clone(),
        action,
        Some("Prompt widget smoke".into()),
        Some("job-prompt-smoke".into()),
        3,
    )
    .await
    .expect("launch prompt");

    let collapsed = wait_for_prompt(Duration::from_secs(10))
        .await
        .expect("native widget window");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let collapsed = wait_for_prompt(Duration::from_secs(2))
        .await
        .unwrap_or(collapsed);
    assert!(
        collapsed.left > screen_w / 2,
        "widget should open at the top-right: {collapsed:?}, screen_w={screen_w}"
    );
    assert!(
        collapsed.top < 120,
        "widget should be near the top: {collapsed:?}"
    );
    let width = collapsed.right - collapsed.left;
    let collapsed_h = collapsed.bottom - collapsed.top;
    assert!(
        (360..=680).contains(&width),
        "unexpected width {width}: {collapsed:?}"
    );
    assert!(
        collapsed_h <= 130,
        "collapsed widget should be a compact bar, got height {collapsed_h}: {collapsed:?}"
    );

    // Hover expands in place.
    let expanded = hover_until_expanded(&collapsed, 420).await;
    let expanded_h = expanded.bottom - expanded.top;
    assert!(
        expanded_h >= 420,
        "hover should expand the panel, got height {expanded_h}: {expanded:?}"
    );
    assert_eq!(
        expanded.left, collapsed.left,
        "expanding should not move the widget horizontally"
    );

    // Leaving collapses again.
    let _ = tokio::task::spawn_blocking(|| set_cursor(20, 20)).await;
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let recollapsed = wait_for_prompt(Duration::from_secs(2))
        .await
        .unwrap_or(expanded);
    assert!(
        recollapsed.bottom - recollapsed.top <= 130,
        "mouse leave should collapse the panel: {recollapsed:?}"
    );

    // Drag the compact bar to a different position; hover expansion and
    // collapse must preserve the user's position instead of snapping back.
    let scale = (recollapsed.right - recollapsed.left) as f32 / 420.0;
    let from_x = recollapsed.left + (17.0 * scale).round() as i32;
    let from_y = (recollapsed.top + recollapsed.bottom) / 2;
    let to_x = (recollapsed.left - 700).max(100);
    let to_y = (recollapsed.top + 260).min(700);
    let _ = tokio::task::spawn_blocking(move || drag(from_x, from_y, to_x, to_y)).await;
    let _ = tokio::task::spawn_blocking(|| set_cursor(20, 20)).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let moved = wait_for_prompt(Duration::from_secs(2))
        .await
        .unwrap_or(recollapsed.clone());
    assert!(
        (moved.left - recollapsed.left).abs() > 40,
        "dragging should move the widget: before={recollapsed:?}, after={moved:?}"
    );

    let moved_expanded = hover_until_expanded(&moved, 420).await;
    assert!(
        moved_expanded.bottom - moved_expanded.top >= 420,
        "hover after drag should expand: {moved_expanded:?}"
    );
    assert!(
        (moved_expanded.left - moved.left).abs() <= 4
            && (moved_expanded.top - moved.top).abs() <= 4,
        "expanding after drag must keep the user's position: before={moved:?}, expanded={moved_expanded:?}"
    );

    cleanup_prompt();
}

#[tokio::test]
#[ignore = "requires local NSH widget binary and a desktop session"]
async fn nsh_widget_expands_upward_near_bottom_edge() {
    let widget = format!(
        "{}\\nsh-widget\\target\\debug\\paperforge-widget.exe",
        env!("CARGO_MANIFEST_DIR")
    );
    assert!(std::path::Path::new(&widget).is_file());
    std::env::set_var("PAPERFORGE_WIDGET_BIN", &widget);
    cleanup_prompt();
    let _ = tokio::task::spawn_blocking(|| set_cursor(20, 20)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (screen_w, screen_h) = tokio::task::spawn_blocking(screen_size).await.unwrap();
    let bus = Arc::new(EventBus::new());
    let action = action();
    bus.manual_required(action.clone());
    launch_manual_assist_prompt(
        bus.clone(),
        action,
        Some("Bottom edge widget smoke".into()),
        Some("job-bottom-edge".into()),
        3,
    )
    .await
    .expect("launch prompt");
    let compact = wait_for_prompt(Duration::from_secs(10))
        .await
        .expect("native widget window");
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let compact = wait_for_prompt(Duration::from_secs(2))
        .await
        .unwrap_or(compact);

    // Drag the compact bar near the bottom of the current display.
    let target_x = (screen_w / 2 - 120).max(200);
    let target_y = (screen_h - 180).max(200);
    let scale = (compact.right - compact.left) as f32 / 420.0;
    let from_x = compact.left + (17.0 * scale).round() as i32;
    let from_y = (compact.top + compact.bottom) / 2;
    let _ = tokio::task::spawn_blocking(move || drag(from_x, from_y, target_x, target_y)).await;
    let _ = tokio::task::spawn_blocking(|| set_cursor(20, 20)).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let moved = wait_for_prompt(Duration::from_secs(2))
        .await
        .unwrap_or(compact);
    assert!(
        moved.top > target_y - 160,
        "widget should have moved near the bottom: {moved:?}, target_y={target_y}"
    );
    let expanded = hover_until_expanded(&moved, 420).await;
    assert!(
        expanded.bottom - expanded.top >= 420,
        "widget should expand near the bottom: {expanded:?}"
    );
    assert!(
        (expanded.bottom - moved.bottom).abs() <= 8,
        "expanding near the bottom must grow upward and keep its bottom anchor: moved={moved:?}, expanded={expanded:?}"
    );
    assert!(
        expanded.top < moved.top - 200,
        "upward expansion should move the top upward: moved={moved:?}, expanded={expanded:?}"
    );

    let _ = tokio::task::spawn_blocking(|| set_cursor(20, 20)).await;
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let collapsed = wait_for_prompt(Duration::from_secs(2))
        .await
        .unwrap_or(expanded);
    assert!(
        collapsed.bottom - collapsed.top <= 130,
        "widget should collapse after leaving: {collapsed:?}"
    );
    assert!(
        (collapsed.bottom - moved.bottom).abs() <= 10,
        "collapsing after upward expansion should keep the bottom position: moved={moved:?}, collapsed={collapsed:?}"
    );

    cleanup_prompt();
}
