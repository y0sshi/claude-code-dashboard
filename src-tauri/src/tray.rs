//! タスクトレイ。ウィンドウを閉じても裏で動き続け（通知・リモート閲覧を止めない）、
//! 待ち中のセッションをアイコンの印とメニューで知らせる。操作の本体は GUI 側に置き、
//! ここは「常駐」と「一目で分かる状態」と「よく使う切替」だけにする。

use crate::{AppState, SessionView};
use std::sync::{Arc, Mutex, OnceLock};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_autostart::ManagerExt;

const TRAY_ID: &str = "main";
const MAX_ITEMS: usize = 15;
/// 自動起動のときに付ける引数（ウィンドウを出さずトレイだけで起動する）
pub const MINIMIZED_ARG: &str = "--minimized";

pub struct TrayState {
    /// GUI の「通知」トグルと同じ値（GUI から set_tray_notify で知らされる）
    pub notify: Mutex<bool>,
    /// 前回メニューを作ったときの内容。変わっていなければ作り直さない
    sig: Mutex<String>,
}

impl Default for TrayState {
    fn default() -> Self {
        Self { notify: Mutex::new(true), sig: Mutex::new(String::new()) }
    }
}

fn wait_label(kind: Option<&str>) -> &'static str {
    match kind {
        Some("permission") => "許可待ち",
        Some("question") => "質問待ち",
        Some("plan") => "プラン承認待ち",
        Some("input") => "入力待ち",
        _ => "返事待ち",
    }
}

/// 返事待ち（ターンが終わっただけ）以外は、こちらが何かしないと進まない
fn needs_action(v: &SessionView) -> bool {
    matches!(v.wait_kind.as_deref(), Some("permission" | "question" | "plan" | "input"))
}

/// Windows のメニューでは & が下線付きのアクセスキーになるので重ねて書く
fn menu_text(s: &str) -> String {
    let t: String = s.chars().take(40).collect();
    let t = if s.chars().count() > 40 { format!("{t}…") } else { t };
    t.replace('&', "&&")
}

/// 通常のアイコンと、右下に印を付けたアイコン
fn icons() -> &'static (Image<'static>, Image<'static>) {
    static I: OnceLock<(Image<'static>, Image<'static>)> = OnceLock::new();
    I.get_or_init(|| {
        let base = Image::from_bytes(include_bytes!("../icons/32x32.png")).expect("tray icon");
        let (w, h) = (base.width(), base.height());
        let mut px = base.rgba().to_vec();
        // 右下に、縁取り付きの橙の丸
        let (cx, cy, r) = (w as f32 - 8.0, h as f32 - 8.0, 7.5f32);
        for y in 0..h {
            for x in 0..w {
                let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                let c: Option<[u8; 3]> = if d <= r - 1.5 {
                    Some([0xf0, 0x6a, 0x1a])
                } else if d <= r {
                    Some([0xff, 0xff, 0xff])
                } else {
                    None
                };
                if let Some(c) = c {
                    let i = ((y * w + x) * 4) as usize;
                    px[i..i + 4].copy_from_slice(&[c[0], c[1], c[2], 0xff]);
                }
            }
        }
        (base.to_owned(), Image::new_owned(px, w, h))
    })
}

pub fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

pub fn build(app: &AppHandle) -> tauri::Result<()> {
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icons().0.clone())
        .tooltip("Claude Code Dashboard")
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, ev| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                show_main(tray.app_handle());
            }
        })
        .on_menu_event(on_menu)
        .build(app)?;
    refresh(app);
    Ok(())
}

fn on_menu(app: &AppHandle, ev: tauri::menu::MenuEvent) {
    let id = ev.id().as_ref();
    match id {
        "show" => show_main(app),
        "quit" => app.exit(0),
        "notify" => {
            let on = {
                let ts = app.state::<TrayState>();
                let mut n = ts.notify.lock().unwrap();
                *n = !*n;
                *n
            };
            let _ = app.emit("tray-notify", on);
            refresh(app);
        }
        "remote" => {
            let state = app.state::<Arc<AppState>>().inner().clone();
            let on = !crate::server::load_enabled();
            if let Some(e) = crate::apply_remote(app, &state, on) {
                eprintln!("remote server: {e}");
            }
            let _ = app.emit("remote-changed", ());
            refresh(app);
        }
        "autostart" => {
            let al = app.autolaunch();
            let r = if al.is_enabled().unwrap_or(false) { al.disable() } else { al.enable() };
            if let Err(e) = r {
                eprintln!("autostart: {e}");
            }
            refresh(app);
        }
        _ => {
            if let Some(sid) = id.strip_prefix("wait:") {
                show_main(app);
                let _ = app.emit("open-session", sid.to_string());
            }
        }
    }
}

/// 待ち状態・切替の状態に合わせてアイコン・ツールチップ・メニューを更新する（変化が無ければ何もしない）
pub fn refresh(app: &AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let views = crate::build_views(&app.state::<Arc<AppState>>());
    let mut waiting: Vec<&SessionView> = views.iter().filter(|v| v.state == "waiting").collect();
    // こちらの操作が要るものを先に、その中では待ちが長い順
    waiting.sort_by_key(|v| (!needs_action(v), v.state_since));
    let urgent = waiting.iter().filter(|v| needs_action(v)).count();

    let notify = *app.state::<TrayState>().notify.lock().unwrap();
    let remote = crate::server::load_enabled();
    let autostart = app.autolaunch().is_enabled().unwrap_or(false);

    let items: Vec<(String, String)> = waiting
        .iter()
        .take(MAX_ITEMS)
        .map(|v| (v.data.session_id.clone(), menu_text(&format!("{}: {}", wait_label(v.wait_kind.as_deref()), v.title))))
        .collect();
    let sig = format!("{items:?}|{}|{notify}|{remote}|{autostart}", waiting.len());
    {
        let ts = app.state::<TrayState>();
        let mut last = ts.sig.lock().unwrap();
        if *last == sig {
            return;
        }
        *last = sig;
    }

    let tip = if waiting.is_empty() {
        "Claude Code Dashboard\n待ち中のセッションはありません".to_string()
    } else {
        let reply = waiting.len() - urgent;
        let mut parts = vec![];
        if urgent > 0 {
            parts.push(format!("操作待ち {urgent}件"));
        }
        if reply > 0 {
            parts.push(format!("返事待ち {reply}件"));
        }
        format!("Claude Code Dashboard\n{}", parts.join("・"))
    };
    let _ = tray.set_tooltip(Some(&tip));
    let _ = tray.set_icon(Some(if urgent > 0 { icons().1.clone() } else { icons().0.clone() }));

    match build_menu(app, &items, waiting.len(), notify, remote, autostart) {
        Ok(m) => {
            let _ = tray.set_menu(Some(m));
        }
        Err(e) => eprintln!("tray menu: {e}"),
    }
}

fn build_menu(
    app: &AppHandle,
    items: &[(String, String)],
    total: usize,
    notify: bool,
    remote: bool,
    autostart: bool,
) -> tauri::Result<Menu<tauri::Wry>> {
    let m = Menu::new(app)?;
    m.append(&MenuItem::with_id(app, "show", "ウィンドウを表示", true, None::<&str>)?)?;
    m.append(&PredefinedMenuItem::separator(app)?)?;
    let head = if total == 0 { "待ち中のセッションはありません".to_string() } else { format!("待ち中のセッション（{total}件）") };
    m.append(&MenuItem::with_id(app, "head", head, false, None::<&str>)?)?;
    for (sid, text) in items {
        m.append(&MenuItem::with_id(app, format!("wait:{sid}"), format!("    {text}"), true, None::<&str>)?)?;
    }
    if total > items.len() {
        m.append(&MenuItem::with_id(app, "more", format!("    ほか {}件", total - items.len()), false, None::<&str>)?)?;
    }
    m.append(&PredefinedMenuItem::separator(app)?)?;
    m.append(&CheckMenuItem::with_id(app, "notify", "通知", true, notify, None::<&str>)?)?;
    m.append(&CheckMenuItem::with_id(app, "remote", "リモート閲覧", true, remote, None::<&str>)?)?;
    m.append(&CheckMenuItem::with_id(app, "autostart", "ログイン時に起動", true, autostart, None::<&str>)?)?;
    m.append(&PredefinedMenuItem::separator(app)?)?;
    m.append(&MenuItem::with_id(app, "quit", "終了", true, None::<&str>)?)?;
    Ok(m)
}

/// 初めてウィンドウを閉じたときだけ、トレイに残っていることを知らせる
pub fn hint_once(app: &AppHandle) {
    use tauri_plugin_notification::NotificationExt;
    let flag = crate::dash_dir().join("tray-hint-shown");
    if flag.exists() {
        return;
    }
    let _ = std::fs::create_dir_all(crate::dash_dir());
    let _ = std::fs::write(&flag, "1");
    let _ = app
        .notification()
        .builder()
        .title("Claude Code Dashboard")
        .body("トレイで動作を続けています。終了するときはトレイのメニューから「終了」を選んでください")
        .show();
}
