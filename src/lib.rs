pub mod agent;
mod agy;
mod app;
mod chat;
mod codex;
mod command_palette;
mod devshell;
mod diff;
mod file_browser;
mod file_buffer;
mod file_search;
mod file_view;
mod file_watch;
mod fs_watch;
mod git_cmd;
mod input_shortcuts;
mod instance;
mod keymap;
mod launch;
mod lsp;
mod markdown;
pub mod math;
mod media;
mod mermaid;
mod mode;
mod pane;
mod pi;
mod picker_dialog;
mod syntax;
mod terminal;
mod workspace;

// Share the headless window helpers with tests that need crate-private transports.
#[cfg(test)]
extern crate self as rockstar;
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_support;

use std::{
    env,
    ffi::OsString,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, Mutex},
};

use anyhow::Context as _;

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Point, Task, TitlebarOptions, WindowBounds,
    WindowOptions,
    component::{Theme, ThemeMode},
    px, size,
};

use agent::{
    AgentBackend, AgentError, AgentKind, ChatStart, Message, ModelStatus, OpenedChat, SavedSession,
};
use app::{dispatch_requests, open_dock_window};
use instance::{InstanceServer, OpenWorkspaceRequest};
use launch::{LaunchMode, StartupStatus};
use workspace::default_session_lister;

const USAGE: &str = "Usage: rockstar\n\nOpen the current directory in Rockstar's single window, reusing its workspace if already open. Return after startup; Rockstar keeps running when the terminal closes. Use :wsnew <directory> for another workspace, :tabnew for a tab, :pi / :agy / :codex for agents, :resume for saved chats, :term for a terminal, or \\ff to open files.";

pub type HeadlessAgentConnector =
    Arc<dyn Fn(AgentKind, &Path, ChatStart) -> Result<OpenedChat, AgentError> + Send + Sync>;

pub type HeadlessSessionLister =
    Arc<dyn Fn(AgentKind, PathBuf, &mut App) -> Task<anyhow::Result<Vec<SavedSession>>> + Send + Sync>;

/// External boundaries injected when opening Rockstar in a headless GPUI window.
pub struct HeadlessHooks {
    pub connect: HeadlessAgentConnector,
    pub list_sessions: HeadlessSessionLister,
}

impl HeadlessHooks {
    /// Exercise the real Pi RPC client with a caller-supplied executable.
    pub fn with_pi_executable(executable: PathBuf) -> Self {
        Self {
            connect: Arc::new(move |kind, cwd, start| {
                anyhow::ensure!(kind == AgentKind::Pi, "expected a Pi chat");
                pi::connect(cwd, std::process::Command::new(&executable), start)
            }),
            ..Self::default()
        }
    }

    /// Exercise the real Codex app-server client with a caller-supplied executable.
    pub fn with_codex_executable(executable: PathBuf) -> Self {
        Self {
            connect: Arc::new(move |kind, cwd, start| {
                anyhow::ensure!(kind == AgentKind::Codex, "expected a Codex chat");
                codex::connect(cwd, &executable_environment(&executable), start)
            }),
            ..Self::default()
        }
    }

    /// Exercise the real Agy ACP client with a caller-supplied executable.
    pub fn with_agy_executable(executable: PathBuf) -> Self {
        Self {
            connect: Arc::new(move |kind, cwd, start| {
                anyhow::ensure!(kind == AgentKind::Agy, "expected an Agy chat");
                agy::connect(cwd, &executable_environment(&executable), start)
            }),
            ..Self::default()
        }
    }
}

fn executable_environment(executable: &Path) -> devshell::ResolutionOutcome {
    let directory = executable
        .parent()
        .expect("executable path must have a parent directory");
    let path = format!(
        "{}:{}",
        directory.display(),
        env::var("PATH").unwrap_or_default()
    );
    devshell::ResolutionOutcome::Activated(Arc::new(devshell::EnvMap::from_pairs(vec![(
        OsString::from("PATH"),
        OsString::from(path),
    )])))
}

impl Default for HeadlessHooks {
    fn default() -> Self {
        Self {
            connect: Arc::new(|kind, _, _| {
                anyhow::bail!("no headless agent configured for {}", kind.name())
            }),
            list_sessions: Arc::new(|_, _, cx| cx.background_spawn(async { Ok(Vec::new()) })),
        }
    }
}

#[doc(hidden)]
pub fn list_pi_sessions(root: &Path) -> anyhow::Result<Vec<SavedSession>> {
    pi::list_sessions(root)
}

/// Initializes Rockstar's full UI stack and opens the main workspace window in an
/// existing GPUI context (such as a headless `TestAppContext`).
pub fn open_headless_window(
    root: PathBuf,
    hooks: HeadlessHooks,
    options: WindowOptions,
    cx: &mut App,
) -> anyhow::Result<AnyWindowHandle> {
    fs_watch::disable_os_watcher_for_tests();
    syntax::init().context("Cannot initialize syntax highlighting")?;
    init_ui(cx);
    let connect = hooks.connect;
    let list_sessions = hooks.list_sessions;
    let (window, _) = open_dock_window(
        options,
        root,
        Arc::new(move |kind, cwd, _, start| connect(kind, cwd, start)),
        Arc::new(move |kind, root, _, cx| list_sessions(kind, root, cx)),
        cx,
    )
    .context("Cannot open the Rockstar window")?;
    Ok(window)
}

/// Boot the full Rockstar application (`WorkspaceWindow`) inside a headless GPUI
/// context with an in-memory chat backend preloaded with `messages`, and open the
/// chat view in the active pane.
pub fn open_headless_chat_app(
    root: PathBuf,
    messages: Vec<Message>,
    cx: &mut App,
) -> anyhow::Result<(AnyWindowHandle, AgentBackend)> {
    fs_watch::disable_os_watcher_for_tests();
    syntax::init().context("Cannot initialize syntax highlighting")?;
    init_ui(cx);
    let (agent, backend) = agent::channel();
    let initial = Arc::new(Mutex::new(Some(OpenedChat {
        agent,
        messages,
        status: ModelStatus::default(),
    })));
    let connector: workspace::AgentConnector = Arc::new(move |_, _, _, _| {
        initial
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| anyhow::anyhow!("mock agent already connected"))
    });
    let list_sessions: workspace::SessionLister =
        Arc::new(|_, _, _, cx| cx.background_spawn(async { Ok(Vec::new()) }));
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: Point::default(),
            size: size(px(1200.0), px(2000.0)),
        })),
        ..Default::default()
    };
    let (window, workspace) =
        open_dock_window(options, root, connector, list_sessions, cx)
            .context("Cannot open Rockstar window")?;
    window
        .update(cx, |_, window, cx| {
            let tab = workspace.read(cx).active_tab();
            tab.update(cx, |tab, cx| tab.new_chat(window, cx));
        })
        .context("Cannot open headless chat pane")?;
    Ok((window, backend))
}

fn connect_agent(
    kind: AgentKind,
    cwd: &Path,
    devshell: &devshell::WorkspaceEnv,
    start: ChatStart,
) -> Result<OpenedChat, AgentError> {
    let env = devshell.resolve();
    match kind {
        AgentKind::Pi => pi::connect(cwd, env.command("pi")?, start),
        AgentKind::Agy => agy::connect(cwd, &env, start),
        AgentKind::Codex => codex::connect(cwd, &env, start),
    }
}

fn init_key_handling(cx: &mut App) {
    mode::init(cx);
    file_browser::init(cx);
    input_shortcuts::init(cx);
}

fn init_ui(cx: &mut App) {
    cx.set_http_client(media::http::MediaHttpClient::new(
        cx.background_executor().clone(),
    ));
    gpui_kit::init(cx);
    init_key_handling(cx);
    Theme::change(ThemeMode::Light, None, cx);
    Theme::update(cx, |theme| {
        theme.font_family = "JetBrainsMono Nerd Font".into();
        theme.font_size = px(11.0);
        theme.mono_font_family = theme.font_family.clone();
        theme.mono_font_size = theme.font_size;
    });
}

pub fn run() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let mode = match args.as_slice() {
        [] => LaunchMode::Cli,
        [arg, _, _] if arg == launch::GUI_ARGUMENT => LaunchMode::Gui,
        [arg] if arg == "--help" || arg == "-h" => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };

    let result = match mode {
        LaunchMode::Cli => run_cli(),
        LaunchMode::Gui => launch::run_gui_process(&args[1], &args[2]),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rockstar: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_cli() -> anyhow::Result<()> {
    let request = OpenWorkspaceRequest::new(
        &env::current_dir().context("Cannot determine the current directory")?,
    )?;
    launch::run_cli(request)
}

pub(crate) fn run_gui(
    request: OpenWorkspaceRequest,
    server: InstanceServer,
    mut startup: UnixStream,
) -> anyhow::Result<()> {
    let requests = server.requests()?;
    syntax::init().context("Cannot initialize syntax highlighting")?;

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            init_ui(cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(size(px(960.0), px(720.0)), cx)),
                window_min_size: Some(size(px(360.0), px(240.0))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Rockstar".into()),
                    ..Default::default()
                }),
                app_id: Some("rockstar".into()),
                ..Default::default()
            };
            let result = (|| {
                let (window, workspace) = open_dock_window(
                    options,
                    request.root,
                    Arc::new(connect_agent),
                    default_session_lister(),
                    cx,
                )
                .context("Cannot open the Rockstar window")?;
                dispatch_requests(requests, workspace, window, cx);
                cx.activate(true);
                launch::send_startup_status(&mut startup, StartupStatus::Ready)
            })();
            if let Err(error) = result {
                eprintln!("rockstar: {error:#}");
                let _ = launch::send_startup_status(
                    &mut startup,
                    StartupStatus::Failed(format!("{error:#}")),
                );
                cx.quit();
            }
        });

    // Retain the exclusive reservation for the entire GUI lifetime, not just
    // until startup finishes or the request worker stops.
    drop(server);
    Ok(())
}
