//! Linux（for-me）: WebKitGTK の WebView を GPUI の X11 の窓へ子として付けるための GTK の面倒。
//!
//! wry の `build_as_child` は X11 の窓にしか子を付けられない（Wayland の面には他のツールキットの面を
//! 埋め込めない）ので、necoder は Linux では XWayland（X11）で動く（`necoder/src/main.rs`）。
//! Design Mode の切り抜き（`snapshot`）と Inspector の見張りは Linux では使わない（cfg で外したまま）。
//! WebView を作れなかった時は [`is_available`] が false になり、`webview_view` は WebView を持たない環境と
//! 同じ未対応の表示に倒す。
//!
//! - **初期化**: GTK は最初の WebView を作る時に主スレッドで 1 回だけ、X11 に限って初期化する
//!   （`gdk::set_allowed_backends("x11")`）。起動時には触らない＝プレビューを開かない日は GTK を読まない
//!   （起動時間・idle メモリの予算）。GPUI の窓が X11（XWayland）で開いている前提（`necoder/src/main.rs`）。
//! - **イベント**: GTK（と WebKit の UI プロセス側）は GLib の既定の main context で動く。GPUI の Linux は
//!   自前の calloop を回していて GLib を回さないので、WebView が生きている間だけ主スレッドで
//!   `gtk::main_iteration_do(false)` を短い間隔で回す（[`Lease`]）。最後の WebView が消えたら止まる
//!   ＝プレビューを閉じていれば起床は増えない。
//! - **親の窓**: GPUI の X11 は XCB の窓ハンドルを出すが、wry は Xlib のハンドルしか受けない。
//!   窓の番号（XID）は同じなので Xlib のハンドルに詰め替えて渡す（[`build_as_child`]）。

use gpui::{App, Bounds, Pixels, Window};
use std::sync::atomic::{AtomicBool, Ordering};
use std::cell::Cell;
use std::time::Duration;
use wry::raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, WindowHandle, XlibWindowHandle,
};
use wry::{Rect, WebContext, WebView, WebViewBuilder};

/// WebView を作れなくなった（作ろうとして失敗した）。立ったら戻さない（同じ窓・同じ環境では何度試しても同じ）。
static UNAVAILABLE: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    /// テスト用: このスレッドだけ「WebView を作れなかった」ことにする（並んで走る他のテストへ漏らさない）。
    static UNAVAILABLE_ON_THIS_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// テスト用: このスレッドだけ WebView を作れない環境として振る舞う（未対応の表示を確かめる）。
#[cfg(test)]
pub(crate) fn make_unavailable_on_this_thread() {
    UNAVAILABLE_ON_THIS_THREAD.with(|unavailable| unavailable.set(true));
}

/// この環境で WebView を出せる見込みがあるか（`webview_view::is_supported` の Linux の答え）。
pub(crate) fn is_available() -> bool {
    #[cfg(test)]
    if UNAVAILABLE_ON_THIS_THREAD.with(Cell::get) {
        return false;
    }
    !UNAVAILABLE.load(Ordering::SeqCst)
}

/// WebView を作れなかった。理由はログに残し、以後は未対応の表示に倒す。
pub(crate) fn mark_unavailable(reason: &str) {
    eprintln!("webview_view: WebView を作れない（未対応の表示に切り替える）: {reason}");
    UNAVAILABLE.store(true, Ordering::SeqCst);
}

/// GPUI の置き場所を WebView の枠へ。GPUI の倍率（X11 では Xft.dpi 由来）で物理ピクセルにして渡す。
/// wry は GTK の倍率（GDK_SCALE / XSETTINGS 由来）で割って GTK の座標にするので、二つの倍率が違っても
/// X の窓の上の位置は合う。
pub(crate) fn native_rect(bounds: Bounds<Pixels>, scale_factor: f32) -> Rect {
    let scale = f64::from(scale_factor);
    let x = f64::from(f32::from(bounds.origin.x)) * scale;
    let y = f64::from(f32::from(bounds.origin.y)) * scale;
    let width = (f64::from(f32::from(bounds.size.width)) * scale).max(1.0);
    let height = (f64::from(f32::from(bounds.size.height)) * scale).max(1.0);
    Rect {
        position: wry::dpi::PhysicalPosition::new(x.round() as i32, y.round() as i32).into(),
        size: wry::dpi::PhysicalSize::new(width.round() as u32, height.round() as u32).into(),
    }
}

/// GTK のイベントを回す間隔。WebKit の UI プロセス側の描画・入力・Web プロセスとの往復がこの粒度になる。
const PUMP_INTERVAL: Duration = Duration::from_millis(8);

/// 1 回の回しで捌くイベントの上限（GTK が溜め込んでいても GPUI の主スレッドを長く握らない）。
const PUMP_BUDGET: usize = 64;

thread_local! {
    /// GTK の初期化の結果（主スレッドで 1 回だけ試す）。`None` = まだ試していない。
    static GTK_INIT: std::cell::OnceCell<Result<(), String>> = const { std::cell::OnceCell::new() };
    /// 生きている WebView の数（[`Lease`] の数）。
    static LEASES: Cell<usize> = const { Cell::new(0) };
    /// GTK のイベントを回すタスクが動いているか。
    static PUMPING: Cell<bool> = const { Cell::new(false) };
    /// 共有の WebContext（初めて使う時に作り、プロセスの終わりまで持つ）。
    static SHARED_CONTEXT: std::cell::RefCell<Option<WebContext>> = const { std::cell::RefCell::new(None) };
}

/// WebContext を貸して `build` を走らせる。`shared` なら主スレッドで 1 つの WebContext を全員で使い、
/// そうでなければ `None`（wry が WebView ごとに作る）を渡す。
///
/// 共有する理由: wry は WebContext を渡されないと WebView ごとに作り、WebKitGTK はその context の
/// Network プロセス（1 本 50MB 強）を WebView を手放しても残す（2.52 で確認: 自動破棄→再生成の往復ごとに
/// 1 本ずつ溜まった）。共有すれば Network プロセスは 1 本で止まる。custom protocol（artifact の閉じ込めの
/// 配信）は context に 1 回しか登録できず、ハンドラが WebView ごとに違うので共有しない。
pub(crate) fn with_web_context(
    shared: bool,
    build: impl FnOnce(Option<&mut WebContext>) -> Result<WebView, String>,
) -> Result<WebView, String> {
    // WebContext も GTK を初期化してから作る。
    ensure_gtk()?;
    if !shared {
        return build(None);
    }
    SHARED_CONTEXT.with(|context| {
        let mut context = context.borrow_mut();
        build(Some(context.get_or_insert_with(|| WebContext::new(None))))
    })
}

/// GTK を X11 で初期化する（主スレッド・初回だけ実際に行う）。
fn ensure_gtk() -> Result<(), String> {
    GTK_INIT.with(|init| {
        init.get_or_init(|| {
            // GPUI の窓は X11（XWayland）で開いている。GTK も同じ X サーバへ繋がないと子として付けられない。
            gtk::gdk::set_allowed_backends("x11");
            gtk::init().map_err(|error| format!("GTK を初期化できない: {error}"))
        })
        .clone()
    })
}

/// GPUI の窓へ WebView を子として付ける（主スレッド・描画の中から呼ぶ）。
pub(crate) fn build_as_child(
    builder: WebViewBuilder<'_>,
    window: &Window,
) -> Result<WebView, String> {
    ensure_gtk()?;
    let parent = match HasWindowHandle::window_handle(window) {
        Ok(handle) => match handle.as_raw() {
            RawWindowHandle::Xcb(xcb) => XlibParent(xcb.window.get().into()),
            RawWindowHandle::Xlib(xlib) => XlibParent(xlib.window),
            RawWindowHandle::Wayland(_) => {
                return Err("Wayland の窓には WebView を埋め込めない（NECODER_WAYLAND を外して XWayland で起動する）".to_string());
            }
            _ => return Err("この窓には WebView を付けられない".to_string()),
        },
        Err(error) => return Err(error.to_string()),
    };
    let result = builder
        .build_as_child(&parent)
        .map_err(|error| error.to_string());
    // 作った直後の realize / map を GTK に捌かせる（初めの描画を待たせない）。
    pump();
    result
}

/// X11 の窓の番号を Xlib のハンドルとして wry へ渡す。
struct XlibParent(std::os::raw::c_ulong);

impl HasWindowHandle for XlibParent {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let handle = RawWindowHandle::Xlib(XlibWindowHandle::new(self.0));
        // SAFETY: 窓の番号は描画中の GPUI の窓から取った物で、wry は生成の間だけ読む。
        Ok(unsafe { WindowHandle::borrow_raw(handle) })
    }
}

/// GTK のイベントを今溜まっている分（上限付き）だけ捌く。
fn pump() {
    for _ in 0..PUMP_BUDGET {
        if !gtk::events_pending() {
            break;
        }
        gtk::main_iteration_do(false);
    }
}

/// WebView を手放す。WebKitGTK は WebView を destroy しても Web プロセス（1 枚で 200MB 前後）を
/// 残すことがある（2.52 で確認: 破棄→再生成のたびに Web プロセスが 1 本ずつ増えた）ので、先に終わらせる。
/// 自動破棄（evict）の目的＝ idle メモリを返すことを Linux でも果たすため。
pub(crate) fn dispose(webview: WebView) {
    use webkit2gtk::WebViewExt as _;
    use wry::WebViewExtUnix as _;
    webview.webview().terminate_web_process();
    drop(webview);
    pump();
}

/// WebView が生きている間 GTK のイベントを回してもらう借り。WebView と同じ寿命で持つ。
pub(crate) struct Lease {
    _private: (),
}

impl Lease {
    pub(crate) fn acquire(cx: &App) -> Self {
        LEASES.with(|leases| leases.set(leases.get() + 1));
        if !PUMPING.with(Cell::get) {
            PUMPING.with(|pumping| pumping.set(true));
            let executor = cx.background_executor().clone();
            cx.foreground_executor()
                .spawn(async move {
                    loop {
                        // 借りが全部返った後も 1 周は回す（WebView を畳む後片付けを GTK に済ませさせる）。
                        let alive = LEASES.with(Cell::get) > 0;
                        pump();
                        if !alive {
                            break;
                        }
                        executor.timer(PUMP_INTERVAL).await;
                    }
                    PUMPING.with(|pumping| pumping.set(false));
                })
                .detach();
        }
        Self { _private: () }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        LEASES.with(|leases| leases.set(leases.get().saturating_sub(1)));
    }
}
