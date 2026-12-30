use std::{
    fs::{self, File},
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    process::Command,
    time::{Duration, Instant},
};

use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext, Window};
use rockstar::HeadlessHooks;
use serde_json::Value;

use crate::common;

/// Capture one real RPC prompt, then relay only the events the test releases.
const PI: &str = r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"get_state"'*)
            id=$(printf '%s\n' "$request" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
            printf '%s\n' '{"type":"response","command":"get_state","id":"'"$id"'","success":true,"data":{"sessionId":"session-1","model":{"id":"model-a","name":"Model A","provider":"prov-a"},"thinkingLevel":"off"}}'
            ;;
        *'"prompt"'*)
            printf '%s\n' "$request" > request.tmp
            mv request.tmp prompt.json
            exec cat replies
            ;;
    esac
done
"#;

pub struct FakePi {
    pub window: AnyWindowHandle,
    workspace: common::TempWorkspace,
    replies: File,
}

impl FakePi {
    pub fn open(cx: &mut TestAppContext) -> Self {
        let workspace = common::TempWorkspace::new("pi-rpc");
        let executable = workspace.write("pi", PI);
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let pipe = workspace.dir.join("replies");
        assert!(
            Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        // Open both ends so startup never blocks waiting for the child.
        let replies = File::options().read(true).write(true).open(pipe).unwrap();
        let hooks = HeadlessHooks::with_pi_executable(executable);
        let window = common::open_app(&workspace.dir, hooks, cx);
        common::run_command(window, "pi", cx);
        Self {
            window,
            workspace,
            replies,
        }
    }

    pub fn submit(&self, text: &str, cx: &mut TestAppContext) -> Value {
        common::input(self.window, "i", cx);
        common::input(self.window, text, cx);
        common::press(self.window, "ctrl-enter", cx);
        let path = self.workspace.dir.join("prompt.json");
        self.wait_for("outgoing prompt", cx, |_| path.exists());
        let request: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(request["type"], "prompt");
        assert_eq!(request["message"], text);
        request["id"].clone()
    }

    pub fn send(&mut self, record: Value) {
        writeln!(self.replies, "{record}").unwrap();
    }

    pub fn wait_for(
        &self,
        what: &str,
        cx: &mut TestAppContext,
        mut ready: impl FnMut(&Window) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            common::sync_frame(self.window, cx);
            if cx
                .update_window(self.window, |_, window, _| ready(window))
                .unwrap()
            {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::yield_now();
        }
    }
}
