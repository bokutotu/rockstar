mod common;

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::Path,
    time::{Duration, Instant},
};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Role, TestAppContext, Window,
    component::WindowExt as _,
    test::{TestQueryExt as _, TestWindowExt as _},
};
use rockstar::HeadlessHooks;
use serde_json::Value;

const FAKE_PI: &str = r#"#!/bin/sh
dir=$(dirname "$0")
provider=prov-a
model_id=model-a
model_name='Model A'
effort=off
while IFS= read -r request; do
  id=$(printf '%s\n' "$request" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$request" in
    *'"type":"get_state"'*)
      printf '%s\n' '{"type":"response","command":"get_state","id":"'"$id"'","success":true,"data":{"sessionId":"session-1","model":{"id":"'"$model_id"'","name":"'"$model_name"'","provider":"'"$provider"'"},"thinkingLevel":"'"$effort"'"}}'
      ;;
    *'"type":"get_available_models"'*)
      printf '%s\n' '{"type":"response","command":"get_available_models","id":"'"$id"'","success":true,"data":{"models":[{"id":"model-a","name":"Model A","provider":"prov-a"},{"id":"model-b","name":"Model B","provider":"prov-b"}]}}'
      ;;
    *'"type":"set_model"'*)
      printf '%s' "$request" > "$dir/set_model.json"
      provider=$(printf '%s\n' "$request" | sed -n 's/.*"provider":"\([^"]*\)".*/\1/p')
      model_id=$(printf '%s\n' "$request" | sed -n 's/.*"modelId":"\([^"]*\)".*/\1/p')
      case "$model_id" in
        model-b) model_name='Model B'; effort=high ;;
        *) model_name='Model A'; effort=off ;;
      esac
      printf '%s\n' '{"type":"response","command":"set_model","id":"'"$id"'","success":true,"data":{}}'
      ;;
    *'"type":"prompt"'*)
      printf '%s' "$request" > "$dir/prompt.json"
      printf '%s\n' '{"type":"response","command":"prompt","id":"'"$id"'","success":true,"data":{"disposition":"started"}}'
      ;;
  esac
done
"#;

fn wait_for(
    window: AnyWindowHandle,
    cx: &mut TestAppContext,
    what: &str,
    mut ready: impl FnMut(&mut Window, &mut App) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        common::sync_frame(window, cx);
        if cx
            .update_window(window, |_, window, cx| ready(window, cx))
            .unwrap()
        {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::yield_now();
    }
}

fn wait_for_file(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(contents) = fs::read_to_string(path)
            && !contents.is_empty()
        {
            return contents;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::yield_now();
    }
}

#[gpui_kit::test]
fn model_picker_lists_and_applies_a_model_before_the_first_prompt(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("model-picker");
    let executable = ws.write("pi", FAKE_PI);
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let window = common::open_app(&ws.dir, HeadlessHooks::with_pi_executable(executable), cx);
    common::run_command(window, "pi", cx);
    wait_for(window, cx, "pi chat", |window, _| {
        window.try_find("chat").is_some_and(|chat| chat.visible())
    });

    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("model-status").label(),
            Some("Model: prov-a · Model A · off")
        );
    })
    .unwrap();

    common::run_command(window, "model", cx);
    wait_for(window, cx, "model candidates", |window, _| {
        let options = window.find_all_by_role(Role::ListBoxOption);
        options.len() == 2 && options[0].label() == Some("prov-a · Model A")
    });

    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("model-picker-status").label(),
            Some("2 matches · Enter to select · Esc to cancel")
        );
        let options = window.find_all_by_role(Role::ListBoxOption);
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].label(), Some("prov-a · Model A"));
        assert_eq!(options[1].label(), Some("prov-b · Model B"));
    })
    .unwrap();

    common::input(window, "Model B", cx);
    cx.update_window(window, |_, window, _| {
        let options = window.find_all_by_role(Role::ListBoxOption);
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].label(), Some("prov-b · Model B"));
    })
    .unwrap();
    common::press(window, "enter", cx);
    wait_for(window, cx, "model applied", |window, cx| {
        !window.has_active_dialog(cx)
            && window.find("model-status").label()
                == Some("Model: prov-b · Model B · high")
    });

    let recorded: Value =
        serde_json::from_str(&wait_for_file(&ws.dir.join("set_model.json"))).unwrap();
    assert_eq!(recorded["type"], "set_model");
    assert_eq!(recorded["provider"], "prov-b");
    assert_eq!(recorded["modelId"], "model-b");

    common::input(window, "i", cx);
    common::input(window, "hello model", cx);
    common::press(window, "ctrl-enter", cx);
    let prompt: Value = serde_json::from_str(&wait_for_file(&ws.dir.join("prompt.json"))).unwrap();
    assert_eq!(prompt["type"], "prompt");
    assert_eq!(prompt["message"], "hello model");

    common::run_command(window, "model", cx);
    wait_for(window, cx, "model refusal", |window, cx| {
        !window.has_active_dialog(cx) && window.try_find("model-picker-status").is_none()
    });
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("model-status").label(),
            Some("Model: prov-b · Model B · high")
        );
    })
    .unwrap();
}

const FAKE_PI_LIST_ERROR: &str = r#"#!/bin/sh
dir=$(dirname "$0")
while IFS= read -r request; do
  id=$(printf '%s\n' "$request" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$request" in
    *'"type":"get_state"'*)
      printf '%s\n' '{"type":"response","command":"get_state","id":"'"$id"'","success":true,"data":{"sessionId":"session-1","model":{"id":"model-a","name":"Model A","provider":"prov-a"},"thinkingLevel":"off"}}'
      ;;
    *'"type":"get_available_models"'*)
      printf '%s\n' '{"type":"response","command":"get_available_models","id":"'"$id"'","success":false,"error":"models unavailable"}'
      ;;
    *'"type":"prompt"'*)
      printf '%s' "$request" > "$dir/prompt.json"
      ;;
  esac
done
"#;

#[gpui_kit::test]
fn model_list_failure_keeps_the_chat_usable(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("model-list-error");
    let executable = ws.write("pi", FAKE_PI_LIST_ERROR);
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let window = common::open_app(&ws.dir, HeadlessHooks::with_pi_executable(executable), cx);
    common::run_command(window, "pi", cx);
    wait_for(window, cx, "pi chat", |window, _| {
        window.try_find("chat").is_some_and(|chat| chat.visible())
    });

    common::run_command(window, "model", cx);
    wait_for(window, cx, "model list error", |window, _| {
        window.find("model-picker-status").label()
            == Some("Could not load models: models unavailable")
    });
    common::press(window, "escape", cx);
    wait_for(window, cx, "picker dismissed", |window, cx| {
        !window.has_active_dialog(cx) && window.try_find("model-picker-status").is_none()
    });
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("model-status").label(),
            Some("Model: prov-a · Model A · off")
        );
    })
    .unwrap();

    common::input(window, "i", cx);
    common::input(window, "still usable", cx);
    common::press(window, "ctrl-enter", cx);
    let prompt: Value = serde_json::from_str(&wait_for_file(&ws.dir.join("prompt.json"))).unwrap();
    assert_eq!(prompt["message"], "still usable");
}

#[gpui_kit::test]
fn model_requires_an_active_chat(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("model-no-chat");
    let executable = ws.write("pi", FAKE_PI);
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let window = common::open_app(&ws.dir, HeadlessHooks::with_pi_executable(executable), cx);
    common::run_command(window, "model", cx);
    wait_for(window, cx, "model refusal", |window, cx| {
        !window.has_active_dialog(cx) && window.try_find("model-picker-status").is_none()
    });
}

#[gpui_kit::test]
fn resumed_sessions_cannot_change_models(cx: &mut TestAppContext) {
    use {
        chrono::{TimeZone as _, Utc},
        rockstar::agent::{self, AgentKind, ChatStart, OpenedChat, ResumeTarget, SavedSession},
        std::{path::PathBuf, sync::Arc},
    };

    let ws = common::TempWorkspace::new("model-resume");
    let hooks = HeadlessHooks {
        connect: Arc::new(|kind, _, start| {
            assert_eq!(kind, AgentKind::Pi);
            let ChatStart::Resume(ResumeTarget::Pi(path)) = start else {
                anyhow::bail!("expected a resumed pi chat");
            };
            assert_eq!(path, PathBuf::from("/tmp/resumed.jsonl"));
            let (agent, _backend) = agent::channel();
            Ok(OpenedChat {
                agent,
                messages: Vec::new(),
                status: Default::default(),
            })
        }),
        list_sessions: Arc::new(|kind, _, cx| {
            cx.background_spawn(async move {
                if kind != AgentKind::Pi {
                    return Ok(Vec::new());
                }
                Ok(vec![SavedSession {
                    target: ResumeTarget::Pi(PathBuf::from("/tmp/resumed.jsonl")),
                    detail: "resumed-id".into(),
                    title: "resumed chat".into(),
                    updated_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
                }])
            })
        }),
    };
    let window = common::open_app(&ws.dir, hooks, cx);
    common::run_command(window, "resume", cx);
    wait_for(window, cx, "resume option", |window, _| {
        window.find_all_by_role(Role::ListBoxOption).len() == 1
    });
    common::press(window, "enter", cx);
    wait_for(window, cx, "resumed chat", |window, _| {
        window.try_find("chat").is_some_and(|chat| chat.visible())
    });

    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("model-status").is_none());
    })
    .unwrap();
    common::run_command(window, "model", cx);
    wait_for(window, cx, "model refusal", |window, cx| {
        !window.has_active_dialog(cx) && window.try_find("model-picker-status").is_none()
    });
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("model-status").is_none());
    })
    .unwrap();
}

const FAKE_CODEX: &str = r#"#!/bin/sh
while IFS= read -r request; do
  id=$(printf '%s\n' "$request" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$request" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{}}'
      ;;
    *'"method":"thread/start"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{"thread":{"id":"thread-1"},"model":"model-a","reasoningEffort":"off"}}'
      ;;
    *'"method":"model/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{"data":[{"id":"model-a","displayName":"Model A","hidden":false},{"id":"model-b","displayName":"Model B"}],"nextCursor":null}}'
      ;;
  esac
done
"#;

#[gpui_kit::test]
fn codex_shows_initial_model_and_updates_it_when_changed(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("codex-model-status");
    let executable = ws.write("codex", FAKE_CODEX);
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let window = common::open_app(&ws.dir, HeadlessHooks::with_codex_executable(executable), cx);
    common::run_command(window, "codex", cx);
    wait_for(window, cx, "codex chat", |window, _| {
        window.try_find("chat").is_some_and(|chat| chat.visible())
    });
    wait_for(window, cx, "initial model status", |window, _| {
        window.find("model-status").label() == Some("Model: Model A · off")
    });

    common::run_command(window, "model", cx);
    wait_for(window, cx, "codex model candidates", |window, _| {
        window.find_all_by_role(Role::ListBoxOption).len() == 2
    });
    common::input(window, "Model B", cx);
    common::press(window, "enter", cx);
    wait_for(window, cx, "updated model status", |window, cx| {
        !window.has_active_dialog(cx)
            && window.find("model-status").label() == Some("Model: Model B · off")
    });
}

const FAKE_AGY: &str = r#"#!/bin/sh
dir=$(dirname "$0")
while IFS= read -r request; do
  id=$(printf '%s\n' "$request" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$request" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{"sessionId":"session-1","models":{"availableModels":[{"modelId":"model-a","name":"Model A"},{"modelId":"model-b","name":"Model B"}],"currentModelId":"model-a"},"configOptions":[{"id":"model","category":"model","currentValue":"model-a","options":[{"value":"model-a","name":"Model A"},{"value":"model-b","name":"Model B"}]},{"id":"thought_level","category":"thought_level","currentValue":"off","options":[{"value":"off","name":"Off"},{"value":"high","name":"High"}]}]}}'
      ;;
    *'"method":"session/set_model"'*)
      printf '%s' "$request" > "$dir/set_model.json"
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"config_option_update","configOptions":[{"id":"model","category":"model","currentValue":"model-b","options":[{"value":"model-a","name":"Model A"},{"value":"model-b","name":"Model B"}]},{"id":"thought_level","category":"thought_level","currentValue":"high","options":[{"value":"off","name":"Off"},{"value":"high","name":"High"}]}]}}}'
      ;;
  esac
done
"#;

#[gpui_kit::test]
fn agy_shows_initial_model_and_updates_it_when_changed(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("agy-model-status");
    let executable = ws.write("agy", FAKE_AGY);
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let window = common::open_app(&ws.dir, HeadlessHooks::with_agy_executable(executable), cx);
    common::run_command(window, "agy", cx);
    wait_for(window, cx, "agy chat", |window, _| {
        window.try_find("chat").is_some_and(|chat| chat.visible())
    });
    wait_for(window, cx, "initial model status", |window, _| {
        window.find("model-status").label() == Some("Model: Model A · Off")
    });

    common::run_command(window, "model", cx);
    wait_for(window, cx, "agy model candidates", |window, _| {
        window.find_all_by_role(Role::ListBoxOption).len() == 2
    });
    common::input(window, "Model B", cx);
    common::press(window, "enter", cx);
    wait_for(window, cx, "updated model status", |window, cx| {
        !window.has_active_dialog(cx)
            && window.find("model-status").label() == Some("Model: Model B · High")
    });
}
