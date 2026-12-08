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
mod input_shortcuts;
mod instance;
mod launch;
mod lsp;
mod markdown;
mod math;
mod media;
mod mermaid;
mod mode;
mod pane;
mod pi;
mod syntax;
mod terminal;
mod workspace;

use std::{
    env,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use anyhow::Context as _;

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Task, TitlebarOptions, WindowBounds, WindowOptions,
    component::{Theme, ThemeMode},
    px, size,
};

use agent::{AgentError, AgentKind, ChatStart, OpenedChat, SavedSession};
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

/// Initializes Rockstar's full UI stack and opens the main workspace window in an
/// existing GPUI context (such as a headless `TestAppContext`).
pub fn open_headless_window(
    root: PathBuf,
    hooks: HeadlessHooks,
    options: WindowOptions,
    cx: &mut App,
) -> anyhow::Result<AnyWindowHandle> {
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

fn connect_agent(
    kind: AgentKind,
    cwd: &Path,
    devshell: &devshell::WorkspaceEnv,
    start: ChatStart,
) -> Result<OpenedChat, AgentError> {
    let env = devshell.resolve();
    match kind {
        AgentKind::Pi => pi::connect(cwd, &env, start),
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
