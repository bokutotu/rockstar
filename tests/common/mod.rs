#![allow(dead_code)]

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Keystroke, Point, ScrollDelta, TestAppContext,
    WindowBounds, WindowOptions, px, size,
    test::TestWindowExt as _,
};
use rockstar::{HeadlessHooks, open_headless_window};

static WORKSPACE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct TempWorkspace {
    pub dir: PathBuf,
}

impl TempWorkspace {
    pub fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = WORKSPACE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let raw = std::env::temp_dir().join(format!(
            "rockstar-e2e-{name}-{}-{nonce}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&raw).unwrap();
        let dir = raw.canonicalize().unwrap_or(raw);
        Self { dir }
    }

    pub fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, contents).unwrap();
        path.canonicalize().unwrap()
    }

    pub fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.dir.join(rel)).unwrap()
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub fn open_app(
    root: &Path,
    hooks: HeadlessHooks,
    cx: &mut TestAppContext,
) -> AnyWindowHandle {
    open_app_sized(root, hooks, 960., 720., cx)
}

pub fn open_app_sized(
    root: &Path,
    hooks: HeadlessHooks,
    width: f32,
    height: f32,
    cx: &mut TestAppContext,
) -> AnyWindowHandle {
    // Rockstar runs real OS filesystem watchers (FileWatches / DiffWatches) on
    // background threads that wake GPUI tasks via async channels.
    cx.executor().allow_parking();
    let root = root.to_path_buf();
    let window = cx.update(|cx| {
        let bounds = Bounds {
            origin: Point::default(),
            size: size(px(width), px(height)),
        };
        open_headless_window(
            root,
            hooks,
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            cx,
        )
        .expect("open headless rockstar window")
    });
    settle(window, cx);
    window
}

pub fn settle(window: AnyWindowHandle, cx: &mut TestAppContext) {
    for _ in 0..4 {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    }
}

pub fn open_app_fast(
    root: &Path,
    hooks: HeadlessHooks,
    cx: &mut TestAppContext,
) -> AnyWindowHandle {
    cx.executor().allow_parking();
    let root = root.to_path_buf();
    let window = cx.update(|cx| {
        let bounds = Bounds {
            origin: Point::default(),
            size: size(px(960.), px(720.)),
        };
        open_headless_window(
            root,
            hooks,
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            cx,
        )
        .expect("open headless rockstar window")
    });
    sync_frame(window, cx);
    window
}

pub fn sync_frame(window: AnyWindowHandle, cx: &mut TestAppContext) {
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

pub fn type_keys(window: AnyWindowHandle, text: &str, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| {
        let os = cx.platform_info().os;
        for ch in text.chars() {
            let s = ch.to_string();
            let mut key = Keystroke::parse_with_os(&s, os)
                .unwrap_or_else(|e| panic!("invalid test keystroke {s:?}: {e}"));
            key.key_char = Some(s);
            window.dispatch_keystroke(key, cx);
        }
    })
    .unwrap();
}

pub fn tap_key(window: AnyWindowHandle, key: &str, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| {
        let ks = Keystroke::parse_with_os(key, cx.platform_info().os)
            .unwrap_or_else(|e| panic!("invalid test keystroke {key:?}: {e}"));
        window.dispatch_keystroke(ks.with_simulated_ime(), cx);
    })
    .unwrap();
}

pub fn input(window: AnyWindowHandle, text: &str, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| window.input(text, cx))
        .unwrap();
    settle(window, cx);
}

pub fn press(window: AnyWindowHandle, key: &str, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| window.press(key, cx))
        .unwrap();
    settle(window, cx);
}

pub fn scroll(window: AnyWindowHandle, id: &'static str, delta: ScrollDelta, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| window.scroll(id, delta, cx))
        .unwrap();
    settle(window, cx);
}

pub fn run_command(window: AnyWindowHandle, command: &str, cx: &mut TestAppContext) {
    input(window, ":", cx);
    input(window, command, cx);
    press(window, "enter", cx);
}
