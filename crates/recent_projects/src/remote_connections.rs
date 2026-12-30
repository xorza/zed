use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use askpass::EncryptedPassword;
use editor::Editor;
use futures::{FutureExt as _, channel::oneshot, select};
use gpui::{AppContext, AsyncApp, PromptLevel, WindowHandle};

use project::trusted_worktrees;
use remote::{
    ConnectionState, DockerConnectionOptions, Interactive, RemoteConnection,
    RemoteConnectionOptions, SshConnectionOptions,
};
use remote_connection::dismiss_connection_modal;
pub use settings::SshConnection;
use settings::{DevContainerConnection, ExtendingVec, RegisterSetting, Settings, WslConnection};
use util::paths::{PathStyle, PathWithPosition, url_path_to_path};
use workspace::{
    AppState, MultiWorkspace, OpenMode, Placement, ProjectIdentity, RecentWorkspace,
    ReconnectError, SerializedWorkspaceLocation, Workspace, WorkspaceOpenTarget,
    find_existing_workspace, remote_root_plan, requesting_window_workspace,
};

pub use remote_connection::{
    RemoteClientDelegate, RemoteConnectionModal, RemoteConnectionPrompt, SshConnectionHeader,
    connect,
};

#[derive(RegisterSetting)]
pub struct RemoteSettings {
    pub ssh_connections: ExtendingVec<SshConnection>,
    pub wsl_connections: ExtendingVec<WslConnection>,
    /// Whether to read ~/.ssh/config for ssh connection sources.
    pub read_ssh_config: bool,
}

impl RemoteSettings {
    pub fn ssh_connections(&self) -> impl Iterator<Item = SshConnection> + use<> {
        self.ssh_connections.clone().0.into_iter()
    }

    pub fn wsl_connections(&self) -> impl Iterator<Item = WslConnection> + use<> {
        self.wsl_connections.clone().0.into_iter()
    }

    pub fn fill_connection_options_from_settings(&self, options: &mut SshConnectionOptions) {
        let host = options.host.to_string();
        for conn in self.ssh_connections() {
            if conn.host == host && conn.username == options.username && conn.port == options.port {
                *options = SshConnectionOptions {
                    password: options.password.take(),
                    ..conn.into()
                };
                break;
            }
        }
    }

    /// The workspace database saves only what identifies a connection, so the
    /// rest, such as the nickname, comes from the settings.
    pub(crate) fn fill_recent_workspaces_from_settings(&self, workspaces: &mut [RecentWorkspace]) {
        for workspace in workspaces {
            if let SerializedWorkspaceLocation::Remote(RemoteConnectionOptions::Ssh(options)) =
                &mut workspace.location
            {
                self.fill_connection_options_from_settings(options);
            }
        }
    }

    pub fn connection_options_for(
        &self,
        host: String,
        port: Option<u16>,
        username: Option<String>,
    ) -> SshConnectionOptions {
        let mut options = SshConnectionOptions {
            host: host.into(),
            port,
            username,
            ..Default::default()
        };
        self.fill_connection_options_from_settings(&mut options);
        options
    }
}

#[derive(Clone, PartialEq)]
pub enum Connection {
    Ssh(SshConnection),
    Wsl(WslConnection),
    DevContainer(DevContainerConnection),
}

impl From<Connection> for RemoteConnectionOptions {
    fn from(val: Connection) -> Self {
        match val {
            Connection::Ssh(conn) => RemoteConnectionOptions::Ssh(conn.into()),
            Connection::Wsl(conn) => RemoteConnectionOptions::Wsl(conn.into()),
            Connection::DevContainer(conn) => {
                RemoteConnectionOptions::Docker(DockerConnectionOptions {
                    name: conn.name,
                    remote_user: conn.remote_user,
                    container_id: conn.container_id,
                    upload_binary_over_docker_exec: false,
                    use_podman: conn.use_podman,
                    remote_env: conn.remote_env,
                })
            }
        }
    }
}

impl From<SshConnection> for Connection {
    fn from(val: SshConnection) -> Self {
        Connection::Ssh(val)
    }
}

impl From<WslConnection> for Connection {
    fn from(val: WslConnection) -> Self {
        Connection::Wsl(val)
    }
}

impl Settings for RemoteSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let remote = &content.remote;
        Self {
            ssh_connections: remote.ssh_connections.clone().unwrap_or_default().into(),
            wsl_connections: remote.wsl_connections.clone().unwrap_or_default().into(),
            read_ssh_config: remote.read_ssh_config.unwrap(),
        }
    }
}

/// How a request to open a remote project ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteOpenOutcome {
    /// The project is open in the window.
    Opened(WindowHandle<MultiWorkspace>),
    /// The user cancelled connecting. The window stays, without the project.
    Cancelled(WindowHandle<MultiWorkspace>),
    /// The user was told why and did not retry. A window opened for the
    /// project is closed.
    Failed,
}

/// Opens the project in the requesting window as the open mode says, or in a
/// new window, unless the options match a workspace that is open already.
pub async fn open_remote_project(
    connection_options: RemoteConnectionOptions,
    paths: Vec<PathBuf>,
    app_state: Arc<AppState>,
    open_options: workspace::OpenOptions,
    cx: &mut AsyncApp,
) -> Result<RemoteOpenOutcome> {
    let window_to_open_in = open_options.window_to_open_in();
    let created_new_window = window_to_open_in.is_none();
    let placement = match open_options.open_mode {
        OpenMode::Add if !created_new_window => Placement::Background,
        _ => Placement::Activate { source: None },
    };

    let location = SerializedWorkspaceLocation::Remote(connection_options.clone());
    // Without matching, only the requesting window's workspaces are candidates,
    // which are planned once connected, where the request can be cancelled.
    let mut existing = if open_options.workspace_matching == workspace::WorkspaceMatching::None {
        None
    } else {
        match remote_root_plan(&paths, &connection_options, None, cx).await {
            Some(plan) => find_existing_workspace(&plan, &open_options, &location, cx),
            None => None,
        }
    };

    if let Some(target) = &mut existing
        && cx.update(|cx| target.workspace.read(cx).needs_reconnect(cx))
    {
        target.window.update(cx, |multi_workspace, window, cx| {
            window.activate_window();
            multi_workspace.show_and_reconnect(target.workspace.clone(), None, window, cx);
        })?;
        // The update's events, which start the reconnect, were handled when it ended.
        let pending_reconnect = target
            .window
            .read_with(cx, |multi_workspace, _| {
                multi_workspace.pending_reconnect(&target.workspace)
            })?
            .context("reconnecting the project did not start")?;
        match pending_reconnect.await {
            Ok(workspace) => target.workspace = workspace,
            // The project's dialog shows why it is still disconnected.
            Err(error @ (ReconnectError::Connect(_) | ReconnectError::RootsMissing(_))) => {
                log::info!("Failed to reconnect a remote project: {error}");
                return Ok(RemoteOpenOutcome::Failed);
            }
            Err(ReconnectError::Cancelled | ReconnectError::MemberRemoved) => {
                return Ok(RemoteOpenOutcome::Cancelled(target.window));
            }
        }
    }

    if let Some(existing) = existing {
        if let Some(remote_connection) =
            connection_to_reuse(&existing, OpenMode::Activate, cx).await?
        {
            let (paths, paths_with_positions) =
                determine_paths_with_positions(&remote_connection, paths).await;
            // Where the paths lead, so none opens a worktree of its own
            // through a symlink into one of the workspace's roots.
            let paths = match remote_root_plan(
                &paths,
                &connection_options,
                Some(existing.window),
                cx,
            )
            .await
            {
                Some(plan) => plan.paths_to_open(),
                None => paths,
            };
            let window = existing.window;
            open_in_existing_workspace(
                existing,
                paths,
                &paths_with_positions,
                OpenMode::Activate,
                cx,
            )
            .await?;
            return Ok(RemoteOpenOutcome::Opened(window));
        }
        // If the remote connection is dead (e.g. server not running after failed reconnect),
        // fall through to establish a fresh connection instead of showing an error.
        log::info!(
            "existing remote workspace found but connection is dead, starting fresh connection"
        );
    }

    let (window, initial_workspace) = if let Some(window) = window_to_open_in {
        let workspace = window.update(cx, |multi_workspace, _, _| {
            multi_workspace.workspace().clone()
        })?;
        (window, workspace)
    } else {
        let workspace_position = cx
            .update(|cx| {
                workspace::remote_workspace_position_from_db(connection_options.clone(), &paths, cx)
            })
            .await
            .context("fetching remote workspace position from db")?;

        let mut options =
            cx.update(|cx| (app_state.build_window_options)(workspace_position.display, cx));
        options.window_bounds = workspace_position.window_bounds;

        let centered_layout = workspace_position.centered_layout;
        let app_state_for_window = app_state.clone();
        let window = cx
            .open_window(options, move |window, cx| {
                let project = project::Project::local(
                    app_state_for_window.client.clone(),
                    app_state_for_window.managed_resources.clone(),
                    app_state_for_window.user_store.clone(),
                    app_state_for_window.languages.clone(),
                    app_state_for_window.fs.clone(),
                    None,
                    project::LocalProjectFlags {
                        init_worktree_trust: false,
                        ..Default::default()
                    },
                    cx,
                );
                let workspace = cx.new(|cx| {
                    let mut workspace =
                        Workspace::new(None, project, app_state_for_window.clone(), window, cx);
                    workspace.centered_layout = centered_layout;
                    workspace
                });
                cx.new(|cx| MultiWorkspace::with_stand_in(workspace, window, cx))
            })
            .await?;
        let workspace = window.update(cx, |multi_workspace, _, _cx| {
            multi_workspace.workspace().clone()
        })?;
        (window, workspace)
    };

    loop {
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let delegate = window.update(cx, {
            let paths = paths.clone();
            let connection_options = connection_options.clone();
            let initial_workspace = initial_workspace.clone();
            move |_multi_workspace: &mut MultiWorkspace, window, cx| {
                window.activate_window();
                initial_workspace.update(cx, |workspace, cx| {
                    workspace.hide_modal(window, cx);
                    workspace.toggle_modal(window, cx, |window, cx| {
                        RemoteConnectionModal::new(&connection_options, paths, window, cx)
                    });

                    let ui = workspace
                        .active_modal::<RemoteConnectionModal>(cx)?
                        .read(cx)
                        .prompt
                        .clone();

                    ui.update(cx, |ui, _cx| {
                        ui.set_cancellation_tx(cancel_tx);
                    });

                    Some(Arc::new(RemoteClientDelegate::new(
                        window.window_handle(),
                        ui.downgrade(),
                        if let RemoteConnectionOptions::Ssh(options) = &connection_options {
                            options
                                .password
                                .as_deref()
                                .and_then(|pw| EncryptedPassword::try_from(pw).ok())
                        } else {
                            None
                        },
                    )))
                })
            }
        })?;

        let Some(delegate) = delegate else {
            return Ok(RemoteOpenOutcome::Cancelled(window));
        };

        let connection = remote::connect(connection_options.clone(), delegate.clone(), cx);
        let connection = select! {
            _ = cancel_rx => {
                dismiss_connection_modal(&initial_workspace, cx);

                return Ok(RemoteOpenOutcome::Cancelled(window));
            },
            result = connection.fuse() => result,
        };
        let remote_connection = match connection {
            Ok(connection) => connection,
            Err(e) => {
                dismiss_connection_modal(&initial_workspace, cx);
                log::error!("Failed to open project: {e:#}");
                let response = window
                    .update(cx, |_, window, cx| {
                        window.prompt(
                            PromptLevel::Critical,
                            match connection_options {
                                RemoteConnectionOptions::Ssh(_) => "Failed to connect over SSH",
                                RemoteConnectionOptions::Wsl(_) => "Failed to connect to WSL",
                                RemoteConnectionOptions::Docker(_) => {
                                    "Failed to connect to Dev Container"
                                }
                                #[cfg(any(test, feature = "test-support"))]
                                RemoteConnectionOptions::Mock(_) => {
                                    "Failed to connect to mock server"
                                }
                            },
                            Some(&format!("{e:#}")),
                            &["Retry", "Cancel"],
                            cx,
                        )
                    })?
                    .await;

                if response == Ok(0) {
                    continue;
                }

                if created_new_window {
                    window
                        .update(cx, |_, window, _| window.remove_window())
                        .ok();
                }
                return Ok(RemoteOpenOutcome::Failed);
            }
        };

        let (paths, paths_with_positions) =
            determine_paths_with_positions(&remote_connection, paths.clone()).await;

        if let Some(requesting_window) = window_to_open_in {
            // Only now is `file.rs:10` known to name `file.rs` at a position,
            // so only now can the workspace with these roots be found. Only
            // the host can tell where `~` and symlinks lead.
            let plan = select! {
                _ = cancel_rx => None,
                plan = remote_root_plan(&paths, &connection_options, Some(requesting_window), cx).fuse() => Some(plan),
            };
            let Some(plan) = plan else {
                dismiss_connection_modal(&initial_workspace, cx);
                return Ok(RemoteOpenOutcome::Cancelled(window));
            };
            let reuse = plan.and_then(|plan| {
                let identity = ProjectIdentity::planned(&plan, location.clone());
                let target =
                    cx.update(|cx| requesting_window_workspace(&identity, &open_options, cx))?;
                Some((target, plan.paths_to_open()))
            });
            if let Some((target, paths)) = reuse
                && connection_to_reuse(&target, open_options.open_mode, cx)
                    .await?
                    .is_some()
            {
                dismiss_connection_modal(&initial_workspace, cx);
                let window = target.window;
                open_in_existing_workspace(
                    target,
                    paths,
                    &paths_with_positions,
                    open_options.open_mode,
                    cx,
                )
                .await?;
                return Ok(RemoteOpenOutcome::Opened(window));
            }
        }

        let opened = cx
            .update(|cx| {
                workspace::open_remote_project_with_new_connection(
                    window,
                    placement.clone(),
                    remote_connection,
                    cancel_rx,
                    delegate.clone(),
                    app_state.clone(),
                    paths.clone(),
                    cx,
                )
            })
            .await;

        dismiss_connection_modal(&initial_workspace, cx);

        match opened {
            Err(e) => {
                log::error!("Failed to open project: {e:#}");
                let response = window
                    .update(cx, |_, window, cx| {
                        window.prompt(
                            PromptLevel::Critical,
                            match connection_options {
                                RemoteConnectionOptions::Ssh(_) => "Failed to connect over SSH",
                                RemoteConnectionOptions::Wsl(_) => "Failed to connect to WSL",
                                RemoteConnectionOptions::Docker(_) => {
                                    "Failed to connect to Dev Container"
                                }
                                #[cfg(any(test, feature = "test-support"))]
                                RemoteConnectionOptions::Mock(_) => {
                                    "Failed to connect to mock server"
                                }
                            },
                            Some(&format!("{e:#}")),
                            &["Retry", "Cancel"],
                            cx,
                        )
                    })?
                    .await;
                if response == Ok(0) {
                    continue;
                }

                if created_new_window {
                    window
                        .update(cx, |_, window, _| window.remove_window())
                        .ok();
                }
                initial_workspace.update(cx, |workspace, cx| {
                    trusted_worktrees::track_worktree_trust(
                        workspace.project().read(cx).worktree_store(),
                        None,
                        None,
                        None,
                        cx,
                    );
                });
                return Ok(RemoteOpenOutcome::Failed);
            }

            Ok((None, _)) => return Ok(RemoteOpenOutcome::Cancelled(window)),

            Ok((Some(_), items)) => {
                navigate_to_positions(&window, items, &paths_with_positions, cx);
                return Ok(RemoteOpenOutcome::Opened(window));
            }
        }
    }
}

/// The connection of the workspace `target` names, or `None` when it has lost
/// its connection. A reconnecting one is shown meanwhile, unless it opens in
/// the background.
async fn connection_to_reuse(
    target: &WorkspaceOpenTarget,
    open_mode: OpenMode,
    cx: &mut AsyncApp,
) -> Result<Option<Arc<dyn RemoteConnection>>> {
    let remote_client =
        cx.update(|cx| target.workspace.read(cx).project().read(cx).remote_client());
    let Some(remote_client) = remote_client else {
        return Ok(None);
    };
    if open_mode != OpenMode::Add
        && cx.update(|cx| remote_client.read(cx).connection_state())
            == ConnectionState::Reconnecting
    {
        target.window.update(cx, |multi_workspace, window, cx| {
            window.activate_window();
            multi_workspace.activate(target.workspace.clone(), None, window, cx);
        })?;
    }
    Ok(workspace::remote_connection_after_reconnect(&remote_client, cx).await)
}

async fn open_in_existing_workspace(
    target: WorkspaceOpenTarget,
    resolved_paths: Vec<PathBuf>,
    paths_with_positions: &[PathWithPosition],
    open_mode: OpenMode,
    cx: &mut AsyncApp,
) -> Result<()> {
    let opened = workspace::open_paths_in_workspace(target, resolved_paths, open_mode, cx).await?;
    let items = opened
        .opened_items
        .into_iter()
        .map(|item| item.and_then(Result::ok));
    navigate_to_positions(&opened.window, items, paths_with_positions, cx);
    Ok(())
}

pub fn navigate_to_positions(
    window: &WindowHandle<MultiWorkspace>,
    items: impl IntoIterator<Item = Option<Box<dyn workspace::item::ItemHandle>>>,
    positions: &[PathWithPosition],
    cx: &mut AsyncApp,
) {
    for (item, path) in items.into_iter().zip(positions) {
        let Some(item) = item else {
            continue;
        };
        let Some(row) = path.row else {
            continue;
        };
        if let Some(active_editor) = item.downcast::<Editor>() {
            window
                .update(cx, |_, window, cx| {
                    active_editor.update(cx, |editor, cx| {
                        let row = row.saturating_sub(1);
                        let col = path.column.unwrap_or(0).saturating_sub(1);
                        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
                            return;
                        };
                        let buffer_snapshot = buffer.read(cx).snapshot();
                        let point = buffer_snapshot.point_from_external_input(row, col);
                        editor.go_to_singleton_buffer_point(point, window, cx);
                    });
                })
                .ok();
        }
    }
}

pub(crate) async fn determine_paths_with_positions(
    remote_connection: &Arc<dyn RemoteConnection>,
    mut paths: Vec<PathBuf>,
) -> (Vec<PathBuf>, Vec<PathWithPosition>) {
    let mut paths_with_positions = Vec::<PathWithPosition>::new();
    url_paths_to_paths(&mut paths, remote_connection.path_style());
    for path in &mut paths {
        if let Some(path_str) = path.to_str() {
            let path_with_position = PathWithPosition::parse_str(&path_str);
            if path_with_position.row.is_some() {
                if !path_exists(&remote_connection, &path).await {
                    *path = path_with_position.path.clone();
                    paths_with_positions.push(path_with_position);
                    continue;
                }
            }
        }
        paths_with_positions.push(PathWithPosition::from_path(path.clone()))
    }
    (paths, paths_with_positions)
}

/// `ssh://` URL paths are converted here rather than when the URL is parsed, because the remote's
/// path style is only known once connected.
fn url_paths_to_paths(paths: &mut [PathBuf], path_style: PathStyle) {
    for path in paths {
        if let Some(url_path) = path.to_str() {
            *path = PathBuf::from(url_path_to_path(url_path, path_style));
        }
    }
}

async fn path_exists(connection: &Arc<dyn RemoteConnection>, path: &Path) -> bool {
    let Ok(command) = connection.build_command(
        Some("test".to_string()),
        &["-e".to_owned(), path.to_string_lossy().to_string()],
        &Default::default(),
        None,
        None,
        Interactive::No,
    ) else {
        return false;
    };
    let Ok(mut child) = util::command::new_command(command.program)
        .args(command.args)
        .envs(command.env)
        .spawn()
    else {
        return false;
    };
    child.status().await.is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disconnected_overlay::{DisconnectedOverlay, OverlayState};
    use extension::ExtensionHostProxy;
    use fs::FakeFs;
    use gpui::{
        AppContext, ClickEvent, Entity, Focusable as _, FutureExt as _, TestAppContext,
        UpdateGlobal as _,
    };
    use http_client::BlockedHttpClient;
    use language::Point;
    use picker::PickerDelegate as _;
    use project::Project;
    use remote::RemoteClient;
    use remote_server::{HeadlessAppState, HeadlessProject};
    use rpc::proto;
    use serde_json::json;
    use std::{cell::Cell, cell::RefCell, rc::Rc, time::Duration};
    use util::path;
    use workspace::{
        MultiWorkspaceEvent, ReconnectError,
        notifications::simple_message_notification::MessageNotification,
    };

    const OPEN_TIMEOUT: Duration = Duration::from_secs(60);

    /// Opens the project and returns its window.
    async fn open_remote_project(
        opts: RemoteConnectionOptions,
        paths: Vec<PathBuf>,
        app_state: Arc<AppState>,
        open_options: workspace::OpenOptions,
        cx: &mut AsyncApp,
    ) -> Result<WindowHandle<MultiWorkspace>> {
        match super::open_remote_project(opts, paths, app_state, open_options, cx).await? {
            RemoteOpenOutcome::Opened(window) => Ok(window),
            outcome => anyhow::bail!("the project did not open: {outcome:?}"),
        }
    }

    async fn find_existing_remote_workspace(
        paths: &[PathBuf],
        open_options: &workspace::OpenOptions,
        connection_options: &RemoteConnectionOptions,
        cx: &mut AsyncApp,
    ) -> Option<WorkspaceOpenTarget> {
        let plan = remote_root_plan(paths, connection_options, None, cx).await?;
        find_existing_workspace(
            &plan,
            open_options,
            &SerializedWorkspaceLocation::Remote(connection_options.clone()),
            cx,
        )
    }

    /// Opens the paths as `zed -r` does: no matching across windows, but a
    /// workspace of the window is reused.
    async fn reopen_in_window(
        opts: &RemoteConnectionOptions,
        paths: Vec<PathBuf>,
        app_state: &Arc<AppState>,
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> WindowHandle<MultiWorkspace> {
        open_in_window(
            opts,
            paths,
            workspace::WorkspaceMatching::None,
            app_state,
            window,
            cx,
        )
        .await
    }

    async fn open_in_window(
        opts: &RemoteConnectionOptions,
        paths: Vec<PathBuf>,
        workspace_matching: workspace::WorkspaceMatching,
        app_state: &Arc<AppState>,
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> WindowHandle<MultiWorkspace> {
        // A second project that no server was registered for never finishes
        // opening, and its heartbeats keep advancing the clock, so this fails
        // instead of hanging.
        let opened = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions {
                workspace_matching,
                requesting_window: Some(window),
                ..workspace::OpenOptions::default()
            },
            &mut cx.to_async(),
        )
        .with_timeout(OPEN_TIMEOUT, &cx.executor())
        .await
        .unwrap_or_else(|_| panic!("{paths:?} should open"))
        .unwrap();
        cx.executor().run_until_parked();
        opened
    }

    // Each remote path style is set explicitly, so the client and remote styles differ on every
    // platform the tests run on.
    #[gpui::test]
    async fn test_determine_paths_with_positions_converts_url_paths_for_remote_path_style(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        init_test(cx);
        // As parsed from `ssh://host/C:/`, `ssh://host/C:/project/src/lib.rs` and `ssh://host/a:12`.
        let url_paths = ["/C:/", "/C:/project/src/lib.rs", "/a:12"];
        for (path_style, expected_paths) in [
            (PathStyle::Windows, ["C:/", "C:/project/src/lib.rs", "/a"]),
            (PathStyle::Unix, ["/C:/", "/C:/project/src/lib.rs", "/a"]),
        ] {
            let (opts, _server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
            cx.update(|cx| remote::MockConnection::set_path_style(&opts, path_style, cx));
            drop(connect_guard);
            let connection =
                remote::connect(opts, Arc::new(remote::MockDelegate), &mut cx.to_async())
                    .await
                    .unwrap();

            let (paths, paths_with_positions) = determine_paths_with_positions(
                &connection,
                url_paths.iter().map(PathBuf::from).collect(),
            )
            .await;

            let expected_paths = expected_paths.map(PathBuf::from).to_vec();
            assert_eq!(paths, expected_paths, "{path_style:?}");
            assert_eq!(
                paths_with_positions
                    .iter()
                    .map(|path| (path.path.clone(), path.row))
                    .collect::<Vec<_>>(),
                expected_paths
                    .into_iter()
                    .zip([None, None, Some(12)])
                    .collect::<Vec<_>>(),
                "{path_style:?}"
            );
        }
    }

    // A remote workspace on a Unix host cannot hold a `C:` path, so this needs a Windows host.
    #[cfg(target_os = "windows")]
    #[gpui::test]
    async fn test_drive_letter_url_path_matches_saved_connection_with_other_options(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let host = || SshConnectionOptions {
            host: "example.com".to_string().into(),
            ..Default::default()
        };
        // A saved connection keeps its timeout; options built without settings leave it unset.
        let saved = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            connection_timeout: Some(30),
            ..host()
        });
        cx.update(|cx| remote::MockConnection::report_connection_options(&opts, saved, cx));
        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts,
            vec![PathBuf::from(path!("/project"))],
            app_state,
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        let found = find_existing_remote_workspace(
            &[PathBuf::from("/C:/project/src/lib.rs")],
            &workspace::OpenOptions::default(),
            &RemoteConnectionOptions::Ssh(host()),
            &mut async_cx,
        )
        .await;

        assert_eq!(found.map(|target| target.window), Some(window));
    }

    // A retained workspace on a Windows host matches the requested host, which now answers with a
    // Unix path style, as when an SSH alias is repointed. Its style must not leak into the paths
    // sent over the fresh connection. It stays connected because the mock disconnect looks the
    // connection up by its reported options; no lookup here depends on connection state.
    #[gpui::test]
    async fn test_url_path_reaches_fresh_connection_unconverted(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let requested_paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        cx.update(|cx| {
            remote::MockConnection::set_path_style(&opts, PathStyle::Unix, cx);
            remote::MockConnection::intercept_messages(
                &opts,
                cx,
                {
                    let requested_paths = requested_paths.clone();
                    move |envelope| {
                        if let Some(proto::envelope::Payload::AddWorktree(request)) =
                            envelope.payload.as_mut()
                        {
                            // Record the path, then open one the fake server has.
                            let path = path!("/project/src/lib.rs").to_string();
                            let requested = std::mem::replace(&mut request.path, path);
                            requested_paths.lock().unwrap().push(requested);
                        }
                    }
                },
                |_| {},
            );
        });

        let (stale_opts, stale_session, stale_guard) = RemoteClient::fake_server(cx, server_cx);
        let ping_handler = server_cx.new(|_| ());
        stale_session.add_request_handler::<proto::Ping, _, _, _>(
            ping_handler.downgrade(),
            |_, _, _| async { Ok(proto::Ack {}) },
        );
        cx.update(|cx| {
            remote::MockConnection::set_path_style(&stale_opts, PathStyle::Windows, cx);
            remote::MockConnection::report_connection_options(&stale_opts, opts.clone(), cx);
        });
        drop(stale_guard);
        let stale_client = RemoteClient::connect_mock(stale_opts, cx).await;
        let stale_project = cx.update(|cx| {
            Project::remote(
                stale_client.clone(),
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        });
        cx.add_window(|window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(None, stale_project.clone(), app_state.clone(), window, cx)
            });
            MultiWorkspace::new(workspace, window, cx)
        });
        cx.executor().run_until_parked();
        assert_eq!(
            stale_project.read_with(cx, |project, cx| project.path_style(cx)),
            PathStyle::Windows
        );

        // As parsed from `ssh://host/C:/project/src/lib.rs`, opened with `--new`.
        open_remote_project(
            opts,
            vec![PathBuf::from("/C:/project/src/lib.rs")],
            app_state,
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        assert_eq!(
            *requested_paths.lock().unwrap(),
            vec!["/C:/project/src/lib.rs".to_string()]
        );
    }

    // A remote workspace on a Unix host cannot hold a `C:` path, so this needs a Windows host.
    #[cfg(target_os = "windows")]
    #[gpui::test]
    async fn test_drive_letter_url_path_reuses_open_remote_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let mut async_cx = cx.to_async();

        let window = open_remote_project(
            opts.clone(),
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        // As parsed from `ssh://host/C:/project/src/lib.rs`.
        open_remote_project(
            opts,
            vec![PathBuf::from("/C:/project/src/lib.rs")],
            app_state,
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "a drive-letter URL path into the open project should reuse its window"
        );
        let opened = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_item(cx)
                    .and_then(|item| item.project_path(cx))
                    .map(|project_path| project_path.path.as_unix_str().to_owned())
            })
            .unwrap();
        assert_eq!(opened.as_deref(), Some("src/lib.rs"));
    }

    #[gpui::test]
    async fn test_open_remote_project_with_mock_connection(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs.clone(),
                    http_client,
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        let paths = vec![PathBuf::from(path!("/project"))];
        let open_options = workspace::OpenOptions::default();

        let mut async_cx = cx.to_async();
        let result = open_remote_project(opts, paths, app_state, open_options, &mut async_cx).await;

        executor.run_until_parked();

        assert!(result.is_ok(), "open_remote_project should succeed");

        let windows = cx.update(|cx| cx.windows().len());
        assert_eq!(windows, 1, "Should have opened a window");

        let multi_workspace_handle =
            cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        multi_workspace_handle
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let project = workspace.project().read(cx);
                    assert!(project.is_remote(), "Project should be a remote project");
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_reopening_remote_project_into_its_window_reuses_its_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/local"), json!({}))
            .await;
        let mut async_cx = cx.to_async();

        let window = open_remote_project(
            opts.clone(),
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        // The local workspace that hosted the connection dialog is gone, so
        // nothing can open into it where no project leads back.
        let remote_workspace = window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().clone();
                assert!(workspace.read(cx).project().read(cx).is_remote());
                assert_eq!(
                    multi_workspace.workspaces().collect::<Vec<_>>(),
                    vec![&workspace]
                );
                workspace
            })
            .unwrap();
        let local_workspace = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.open_project(vec![path!("/local").into()], window, cx)
            })
            .unwrap()
            .await
            .unwrap();
        cx.executor().run_until_parked();

        // `zed -r ssh://...` names its window and matches nothing across windows,
        // `zed ssh://...` matches and names none. Only the host can tell where
        // `~` and a symlink lead.
        for (command, open_options) in [
            (
                "zed -r",
                workspace::OpenOptions {
                    workspace_matching: workspace::WorkspaceMatching::None,
                    requesting_window: Some(window),
                    ..Default::default()
                },
            ),
            ("zed", workspace::OpenOptions::default()),
        ] {
            for paths in [
                vec![path!("/project")],
                vec![path!("/project"), path!("/project")],
                vec![path!("/link")],
                vec!["/~/link"],
                vec![path!("/project"), path!("/link")],
                vec![path!("/link"), path!("/project/src/main.rs")],
            ] {
                window
                    .update(cx, |multi_workspace, window, cx| {
                        multi_workspace.activate(local_workspace.clone(), None, window, cx);
                    })
                    .unwrap();
                let opened = open_remote_project(
                    opts.clone(),
                    paths.iter().map(PathBuf::from).collect(),
                    app_state.clone(),
                    open_options.clone(),
                    &mut async_cx,
                )
                .with_timeout(OPEN_TIMEOUT, &cx.executor())
                .await
                .unwrap_or_else(|_| panic!("{command} {paths:?} should open"))
                .unwrap();
                cx.executor().run_until_parked();

                assert_eq!(opened, window, "{command} {paths:?}");
                assert_eq!(cx.update(|cx| cx.windows().len()), 1, "{command} {paths:?}");
                window
                    .read_with(cx, |multi_workspace, _| {
                        assert_eq!(
                            multi_workspace.workspace(),
                            &remote_workspace,
                            "{command} {paths:?}"
                        );
                        assert_eq!(
                            multi_workspace.workspaces().collect::<Vec<_>>(),
                            vec![&remote_workspace, &local_workspace],
                            "{command} {paths:?}"
                        );
                    })
                    .unwrap();
            }
        }
        let opened_item = remote_workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
                .map(|project_path| project_path.path.as_unix_str().to_owned())
        });
        assert_eq!(opened_item.as_deref(), Some("src/main.rs"));
    }

    #[gpui::test]
    async fn test_saved_remote_project_is_not_replaced_by_its_outer_root(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let outer_root = PathBuf::from(path!("/project"));
        let roots = vec![PathBuf::from(path!("/project/src")), outer_root.clone()];
        let window = open_remote_project(
            opts.clone(),
            roots.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.executor()
            .advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();

        let _outer_headless = serve_another_project(&opts, cx, server_cx).await;
        let window = open_remote_project(
            opts.clone(),
            vec![outer_root.clone()],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();
        assert_eq!(workspace_roots(window, cx), vec![vec![outer_root.clone()]]);

        // As Open Recent asks, with the paths in the order they are stored in.
        let _headless = serve_another_project(&opts, cx, server_cx).await;
        for _ in 0..2 {
            let opened = open_remote_project(
                opts.clone(),
                vec![roots[1].clone(), roots[0].clone()],
                app_state.clone(),
                workspace::OpenOptions {
                    requesting_window: Some(window),
                    ..workspace::OpenOptions::default()
                },
                &mut cx.to_async(),
            )
            .with_timeout(OPEN_TIMEOUT, &cx.executor())
            .await
            .unwrap()
            .unwrap();
            cx.run_until_parked();

            assert_eq!(opened, window);
            assert_eq!(
                workspace_roots(window, cx),
                vec![vec![outer_root.clone()], roots.clone()]
            );
            window
                .read_with(cx, |multi_workspace, _| {
                    assert_eq!(
                        multi_workspace.workspaces().last(),
                        Some(multi_workspace.workspace())
                    );
                })
                .unwrap();
        }
    }

    // A path is a root unless it lies inside an earlier root, as in a new
    // project: `/project/outside` leads to `/elsewhere`, but it belongs to the
    // worktree of `/project` when it comes after it, while `/link/outside` is a
    // root of its own, as `/link` opens the worktree of `/project`, and so is
    // `/link/src/main.rs` after `/project`. And `/project/src` is a root of
    // its own when it comes first. Matching, as the remote projects picker
    // asks, and none, as `zed -r` asks, agree.
    #[gpui::test]
    async fn test_remote_roots_follow_the_order_of_the_paths(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        use workspace::WorkspaceMatching::{MatchExact, None as NoMatching};

        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let unrelated_root = PathBuf::from(path!("/unrelated"));
        let window = open_remote_project(
            opts.clone(),
            vec![unrelated_root.clone()],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();

        let outer_root = PathBuf::from(path!("/project"));
        let inner_root = PathBuf::from(path!("/project/src"));
        let symlink_target = PathBuf::from(path!("/elsewhere"));
        let mut servers = Vec::new();
        for (paths, workspace_matching, opens_project, expected_roots) in [
            (
                vec![path!("/project"), path!("/project/outside")],
                NoMatching,
                true,
                vec![vec![unrelated_root.clone()], vec![outer_root.clone()]],
            ),
            (
                vec![path!("/link"), path!("/link/outside")],
                NoMatching,
                true,
                vec![
                    vec![unrelated_root.clone()],
                    vec![outer_root.clone()],
                    vec![outer_root.clone(), symlink_target.clone()],
                ],
            ),
            (
                vec![path!("/link"), path!("/link/outside")],
                MatchExact,
                false,
                vec![
                    vec![unrelated_root.clone()],
                    vec![outer_root.clone()],
                    vec![outer_root.clone(), symlink_target.clone()],
                ],
            ),
            (
                vec![path!("/project/src"), path!("/project")],
                MatchExact,
                true,
                vec![
                    vec![unrelated_root.clone()],
                    vec![outer_root.clone()],
                    vec![outer_root.clone(), symlink_target.clone()],
                    vec![inner_root.clone(), outer_root.clone()],
                ],
            ),
            (
                vec![
                    path!("/project/src"),
                    path!("/project"),
                    path!("/project/src/main.rs"),
                ],
                NoMatching,
                false,
                vec![
                    vec![unrelated_root.clone()],
                    vec![outer_root.clone()],
                    vec![outer_root.clone(), symlink_target.clone()],
                    vec![inner_root.clone(), outer_root.clone()],
                ],
            ),
            // A file reached through a symlink is a root of its own.
            (
                vec![path!("/project"), path!("/link/src/main.rs")],
                NoMatching,
                true,
                vec![
                    vec![unrelated_root.clone()],
                    vec![outer_root.clone()],
                    vec![outer_root.clone(), symlink_target.clone()],
                    vec![inner_root.clone(), outer_root.clone()],
                    vec![
                        outer_root.clone(),
                        PathBuf::from(path!("/project/src/main.rs")),
                    ],
                ],
            ),
        ] {
            if opens_project {
                servers.push(serve_another_project(&opts, cx, server_cx).await);
            }
            let opened = open_in_window(
                &opts,
                paths.iter().map(PathBuf::from).collect(),
                workspace_matching,
                &app_state,
                window,
                cx,
            )
            .await;

            assert_eq!(opened, window, "{paths:?}");
            assert_eq!(workspace_roots(window, cx), expected_roots, "{paths:?}");
        }
    }

    // A remote project reopens in the new window over a connection of its
    // own, its roots in their order, and its old window keeps the rest.
    #[gpui::test]
    async fn test_remote_project_moves_to_a_new_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let unrelated_root = PathBuf::from(path!("/unrelated"));
        let window = open_remote_project(
            opts.clone(),
            vec![unrelated_root.clone()],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();
        let moved_roots = vec![
            PathBuf::from(path!("/project/src")),
            PathBuf::from(path!("/project")),
        ];
        let _server = serve_another_project(&opts, cx, server_cx).await;
        open_in_window(
            &opts,
            moved_roots.clone(),
            workspace::WorkspaceMatching::None,
            &app_state,
            window,
            cx,
        )
        .await;
        let moved = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        let _server = serve_another_project(&opts, cx, server_cx).await;
        let windows_before = cx.windows();
        let moving = cx
            .update_window(window.into(), |root, window, cx| {
                let multi_workspace = root.downcast::<MultiWorkspace>().unwrap();
                crate::move_to_new_window(&multi_workspace, vec![moved], window, cx)
            })
            .unwrap();
        moving
            .with_timeout(OPEN_TIMEOUT, &cx.executor())
            .await
            .expect("the project should reopen")
            .unwrap();
        cx.run_until_parked();

        let new_windows = cx
            .windows()
            .into_iter()
            .filter(|window| !windows_before.contains(window))
            .collect::<Vec<_>>();
        assert_eq!(new_windows.len(), 1);
        let new_window = new_windows[0].downcast::<MultiWorkspace>().unwrap();
        assert_eq!(workspace_roots(new_window, cx), vec![moved_roots]);
        let new_options = new_window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_connection_options(cx)
                    .cloned()
            })
            .unwrap();
        assert_eq!(new_options, Some(opts));
        assert_eq!(workspace_roots(window, cx), vec![vec![unrelated_root]]);
    }

    // A remote project opens as the open mode says, as a local one does: in
    // the background of the requesting window, in it, or in a new one.
    #[gpui::test]
    async fn test_remote_project_opens_as_the_open_mode_says(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let first_root = PathBuf::from(path!("/unrelated"));
        let window = open_remote_project(
            opts.clone(),
            vec![first_root.clone()],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();
        let shown_roots = |window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext| {
            window
                .read_with(cx, |multi_workspace, cx| {
                    let root_paths = multi_workspace.workspace().read(cx).root_paths(cx);
                    root_paths
                        .iter()
                        .map(|path| path.to_path_buf())
                        .collect::<Vec<_>>()
                })
                .unwrap()
        };

        let background_root = PathBuf::from(path!("/elsewhere"));
        let other_root = PathBuf::from(path!("/project/src"));
        let mut servers = Vec::new();
        // The second open in the background finds the project in the window.
        for (open_mode, root, opens_in_window, expected_shown, expected_count) in [
            (OpenMode::Add, &background_root, true, &first_root, 2),
            (OpenMode::Add, &background_root, true, &first_root, 2),
            (OpenMode::Activate, &other_root, true, &other_root, 3),
            (OpenMode::NewWindow, &other_root, false, &other_root, 1),
        ] {
            servers.push(serve_another_project(&opts, cx, server_cx).await);
            let opened = open_remote_project(
                opts.clone(),
                vec![root.clone()],
                app_state.clone(),
                workspace::OpenOptions {
                    workspace_matching: workspace::WorkspaceMatching::None,
                    requesting_window: Some(window),
                    open_mode,
                    ..Default::default()
                },
                &mut cx.to_async(),
            )
            .with_timeout(OPEN_TIMEOUT, &cx.executor())
            .await
            .expect("the project should open")
            .unwrap();
            cx.run_until_parked();

            assert_eq!(opened == window, opens_in_window, "{open_mode:?} {root:?}");
            assert_eq!(
                shown_roots(opened, cx),
                vec![expected_shown.clone()],
                "{open_mode:?} {root:?}"
            );
            assert_eq!(
                workspace_roots(opened, cx).len(),
                expected_count,
                "{open_mode:?} {root:?}"
            );
        }

        // So does a project whose connection the caller makes.
        servers.push(serve_another_project(&opts, cx, server_cx).await);
        let open_task = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.find_or_create_workspace(
                    workspace::PathList::new(&[path!("/project")]),
                    Some(opts.clone()),
                    None,
                    |options, _, cx| remote_connection::connect_reusing_pool(options, cx),
                    None,
                    OpenMode::Add,
                    None,
                    window,
                    cx,
                )
            })
            .unwrap();
        open_task
            .with_timeout(OPEN_TIMEOUT, &cx.executor())
            .await
            .expect("the project should open")
            .unwrap();
        assert_eq!(workspace_roots(window, cx).len(), 4);
        assert_eq!(shown_roots(window, cx), vec![other_root]);
    }

    // Only a window opened for the project closes with it.
    #[gpui::test]
    async fn test_remote_project_that_does_not_open_is_reported(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let root = PathBuf::from(path!("/project"));
        let window = open_remote_project(
            opts.clone(),
            vec![root.clone()],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();

        for requesting_window in [Some(window), None] {
            let _server = serve_another_project(&opts, cx, server_cx).await;
            let opening = cx.spawn({
                let opts = opts.clone();
                let app_state = app_state.clone();
                async move |mut cx| {
                    super::open_remote_project(
                        opts,
                        vec![PathBuf::from(path!("/missing/file.rs"))],
                        app_state,
                        workspace::OpenOptions {
                            workspace_matching: workspace::WorkspaceMatching::None,
                            requesting_window,
                            ..Default::default()
                        },
                        &mut cx,
                    )
                    .await
                }
            });
            cx.run_until_parked();
            assert!(cx.has_pending_prompt());
            cx.simulate_prompt_answer("Cancel");
            let outcome = opening
                .with_timeout(OPEN_TIMEOUT, &cx.executor())
                .await
                .expect("the request should end")
                .unwrap();
            cx.run_until_parked();

            assert_eq!(outcome, RemoteOpenOutcome::Failed);
            assert_eq!(cx.windows(), vec![window.into()]);
            assert_eq!(workspace_roots(window, cx), vec![vec![root.clone()]]);
        }
    }

    // Cancelling the connection of a project that moves closes the window that
    // was opened for it.
    #[gpui::test]
    async fn test_cancelled_connection_of_a_moved_project_leaves_no_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let kept_root = PathBuf::from(path!("/unrelated"));
        let window = open_remote_project(
            opts.clone(),
            vec![kept_root.clone()],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();
        let _server = serve_another_project(&opts, cx, server_cx).await;
        let moved_root = PathBuf::from(path!("/project"));
        reopen_in_window(&opts, vec![moved_root], &app_state, window, cx).await;
        let moved = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        // The host accepts the connection but never answers its first ping.
        let (silent_server, connect_guard) =
            RemoteClient::fake_server_with_opts(&opts, cx, server_cx);
        let handler = server_cx.new(|_| ());
        silent_server
            .add_request_handler::<proto::Ping, _, _, _>(handler.downgrade(), |_, _, _| {
                std::future::pending()
            });
        drop(connect_guard);
        let moving = cx
            .update_window(window.into(), |root, window, cx| {
                let multi_workspace = root.downcast::<MultiWorkspace>().unwrap();
                crate::move_to_new_window(&multi_workspace, vec![moved], window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        let new_windows = cx
            .windows()
            .into_iter()
            .filter(|other| *other != window.into())
            .collect::<Vec<_>>();
        assert_eq!(new_windows.len(), 1);
        cx.dispatch_action(new_windows[0], menu::Cancel);
        moving
            .with_timeout(OPEN_TIMEOUT, &cx.executor())
            .await
            .expect("cancelling should end the move")
            .unwrap();
        cx.run_until_parked();

        assert_eq!(cx.windows(), vec![window.into()]);
        assert_eq!(workspace_roots(window, cx), vec![vec![kept_root]]);
    }

    // Moving several projects keeps the most recently shown one in front, and
    // one that fails to reopen leaves the others to open in their own window.
    #[gpui::test]
    async fn test_remote_projects_move_to_a_new_window_together(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/local"), json!({}))
            .await;
        let (first_opts, _first_server) = init_remote_server(cx, server_cx).await;
        let (second_opts, _second_server) = init_remote_server(cx, server_cx).await;
        let first_root = PathBuf::from(path!("/elsewhere"));
        let second_root = PathBuf::from(path!("/project/src"));

        for second_is_gone in [false, true] {
            let mut servers = vec![
                serve_another_project(&first_opts, cx, server_cx).await,
                serve_another_project(&second_opts, cx, server_cx).await,
            ];
            let window = cx
                .update(|cx| {
                    workspace::open_paths(
                        &[PathBuf::from(path!("/local"))],
                        app_state.clone(),
                        workspace::OpenOptions {
                            workspace_matching: workspace::WorkspaceMatching::None,
                            ..Default::default()
                        },
                        cx,
                    )
                })
                .await
                .unwrap()
                .window;
            let mut moved = Vec::new();
            for (opts, root) in [(&first_opts, &first_root), (&second_opts, &second_root)] {
                reopen_in_window(opts, vec![root.clone()], &app_state, window, cx).await;
                moved.push(
                    window
                        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
                        .unwrap(),
                );
            }

            servers.push(serve_another_project(&first_opts, cx, server_cx).await);
            let second_server = serve_another_project(&second_opts, cx, server_cx).await;
            if second_is_gone {
                let remote_fs = second_server.read_with(server_cx, |server, _| server.fs.clone());
                remote_fs
                    .remove_dir(
                        path!("/project").as_ref(),
                        fs::RemoveOptions {
                            recursive: true,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            servers.push(second_server);
            let windows_before = cx.windows();
            let mut moving = cx
                .update_window(window.into(), |root, window, cx| {
                    let multi_workspace = root.downcast::<MultiWorkspace>().unwrap();
                    crate::move_to_new_window(&multi_workspace, moved, window, cx)
                })
                .unwrap();
            if second_is_gone {
                cx.run_until_parked();
                assert!(cx.has_pending_prompt());
                cx.simulate_prompt_answer("Cancel");
            }
            (&mut moving)
                .with_timeout(OPEN_TIMEOUT, &cx.executor())
                .await
                .expect("the projects should reopen")
                .unwrap();
            cx.run_until_parked();

            let new_windows = cx
                .windows()
                .into_iter()
                .filter(|window| !windows_before.contains(window))
                .collect::<Vec<_>>();
            assert_eq!(new_windows.len(), 1);
            let new_window = new_windows[0].downcast::<MultiWorkspace>().unwrap();
            let (expected_roots, expected_front) = if second_is_gone {
                (vec![vec![first_root.clone()]], &first_root)
            } else {
                (
                    vec![vec![second_root.clone()], vec![first_root.clone()]],
                    &second_root,
                )
            };
            assert_eq!(workspace_roots(new_window, cx), expected_roots);
            let front_roots = new_window
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace.workspace().read(cx).root_paths(cx)
                })
                .unwrap();
            assert_eq!(front_roots, vec![Arc::from(expected_front.as_path())]);
            assert_eq!(
                workspace_roots(window, cx),
                vec![vec![PathBuf::from(path!("/local"))]]
            );
        }
    }

    // A window opened for a new project, as the worktree picker opens one,
    // shows it in a stand-in workspace until the project's own replaces it.
    #[gpui::test]
    async fn test_project_opened_in_its_own_window_gets_its_own_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let remote_client = RemoteClient::connect_mock(opts.clone(), cx).await;
        let project = cx.update(|cx| {
            Project::remote(
                remote_client,
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        });
        let window = cx.add_window(|window, cx| {
            let workspace =
                cx.new(|cx| Workspace::new(None, project.clone(), app_state.clone(), window, cx));
            MultiWorkspace::with_stand_in(workspace, window, cx)
        });
        let stand_in = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        let (workspace, _) = workspace::open_remote_project_with_existing_connection(
            opts,
            project,
            vec![PathBuf::from(path!("/project"))],
            app_state,
            window,
            Placement::Activate { source: None },
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();

        assert_ne!(workspace, stand_in);
        assert!(workspace.read_with(cx, |workspace, _| workspace.database_id().is_some()));
        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspace(), &workspace);
            })
            .unwrap();
    }

    // `zed -r ssh://host/project ssh://host/missing/file.rs`: only the new
    // project finds that the second path cannot be opened, and so that its
    // roots are those of the open workspace.
    #[gpui::test]
    async fn test_path_that_fails_to_open_reuses_the_workspace_of_the_rest(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let root = PathBuf::from(path!("/project"));
        let window = open_remote_project(
            opts.clone(),
            vec![root.clone()],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let notifications_before =
            workspace.read_with(cx, |workspace, _| workspace.notification_ids().len());

        let _headless = serve_another_project(&opts, cx, server_cx).await;
        let opened = reopen_in_window(
            &opts,
            vec![root.clone(), PathBuf::from(path!("/missing/file.rs"))],
            &app_state,
            window,
            cx,
        )
        .await;

        assert_eq!(opened, window);
        assert_eq!(workspace_roots(window, cx), vec![vec![root]]);
        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspace(), &workspace);
            })
            .unwrap();
        workspace.read_with(cx, |workspace, cx| {
            let notifications = workspace.notification_views();
            assert_eq!(notifications.len(), notifications_before + 1);
            let notification = notifications
                .last()
                .unwrap()
                .clone()
                .downcast::<MessageNotification>()
                .unwrap_or_else(|_| panic!("expected an error message"));
            assert_eq!(
                notification
                    .read(cx)
                    .copied_text()
                    .map(|text| text.as_ref()),
                Some(format!("'{}' does not exist", path!("/missing/file.rs")).as_str())
            );
        });
    }

    #[gpui::test]
    async fn test_saved_remote_project_is_restored_with_nested_roots(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let outer_root = PathBuf::from(path!("/project"));
        let inner_root = PathBuf::from(path!("/project/src"));
        let root_paths = |window: WindowHandle<MultiWorkspace>, cx: &TestAppContext| {
            window
                .read_with(cx, |multi_workspace, cx| {
                    let root_paths = multi_workspace.workspace().read(cx).root_paths(cx);
                    root_paths
                        .iter()
                        .map(|path| path.to_path_buf())
                        .collect::<Vec<_>>()
                })
                .unwrap()
        };

        let window = open_remote_project(
            opts.clone(),
            vec![inner_root.clone(), outer_root.clone()],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();
        cx.executor()
            .advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.executor().run_until_parked();
        assert_eq!(
            root_paths(window, cx),
            vec![inner_root.clone(), outer_root.clone()]
        );

        window
            .update(cx, |multi_workspace, _, cx| {
                let project = multi_workspace.workspace().read(cx).project().clone();
                let remote_client = project.read(cx).remote_client().unwrap();
                remote_client.update(cx, |client, cx| client.force_server_not_running(cx));
            })
            .unwrap();
        cx.executor().run_until_parked();
        let (server_session, connect_guard) =
            RemoteClient::fake_server_with_opts(&opts, cx, server_cx);
        let _restarted_headless = serve_project(server_session, server_cx).await;
        drop(connect_guard);

        let window = open_remote_project(
            opts,
            vec![outer_root.clone(), inner_root.clone()],
            app_state,
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();
        assert_eq!(root_paths(window, cx), vec![inner_root, outer_root]);
    }

    // `zed -r ssh://host/project/README.md:1:3`: the suffix is only known to be
    // a position once the connection finds no file named with it.
    #[gpui::test]
    async fn test_position_suffix_reuses_single_file_workspace_in_its_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let mut async_cx = cx.to_async();

        let window = open_remote_project(
            opts.clone(),
            vec![PathBuf::from(path!("/project/README.md"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();
        let file_workspace = window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().clone();
                assert_eq!(
                    workspace.read(cx).root_paths(cx),
                    vec![Path::new(path!("/project/README.md")).into()]
                );
                workspace
            })
            .unwrap();

        for (path, expected_cursor) in [
            (path!("/project/README.md:1:3"), Point::new(0, 2)),
            (path!("/link/README.md:1:5"), Point::new(0, 4)),
        ] {
            let opened =
                reopen_in_window(&opts, vec![PathBuf::from(path)], &app_state, window, cx).await;
            cx.executor().run_until_parked();

            assert_eq!(opened, window, "{path}");
            window
                .read_with(cx, |multi_workspace, _| {
                    assert_eq!(
                        multi_workspace.workspaces().collect::<Vec<_>>(),
                        vec![&file_workspace],
                        "{path}"
                    );
                })
                .unwrap();
            let cursor = file_workspace.update(cx, |workspace, cx| {
                let editor = workspace.active_item_as::<Editor>(cx).unwrap();
                editor.update(cx, |editor, cx| {
                    let snapshot = editor.display_snapshot(cx);
                    editor.selections.newest::<Point>(&snapshot).head()
                })
            });
            assert_eq!(cursor, expected_cursor, "{path}");
        }
    }

    #[gpui::test]
    async fn test_missing_file_reuses_its_workspace_in_its_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let mut async_cx = cx.to_async();
        let paths = vec![PathBuf::from("/~/link/new.txt")];

        let window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();
        let workspace = window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().clone();
                assert_eq!(
                    workspace.read(cx).root_paths(cx),
                    vec![Path::new(path!("/project/new.txt")).into()]
                );
                workspace
            })
            .unwrap();

        let opened = reopen_in_window(&opts, paths, &app_state, window, cx).await;

        assert_eq!(opened, window);
        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(
                    multi_workspace.workspaces().collect::<Vec<_>>(),
                    vec![&workspace]
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_cancel_while_host_resolves_paths(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        // This host answers pings but never says where a path leads.
        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let handler = server_cx.new(|_| ());
        server_session
            .add_request_handler::<proto::Ping, _, _, _>(handler.downgrade(), |_, _, _| async {
                Ok(proto::Ack {})
            });
        let resolved_paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        server_session.add_request_handler::<proto::GetPathMetadata, _, _, _>(
            handler.downgrade(),
            {
                let resolved_paths = resolved_paths.clone();
                move |_, envelope, _| {
                    resolved_paths.lock().unwrap().push(envelope.payload.path);
                    std::future::pending()
                }
            },
        );
        drop(connect_guard);
        let remote_client = RemoteClient::connect_mock(opts.clone(), cx).await;
        let remote_project = cx.update(|cx| {
            Project::remote(
                remote_client,
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        });
        let window = cx.add_window(|window, cx| {
            let workspace =
                cx.new(|cx| Workspace::new(None, remote_project, app_state.clone(), window, cx));
            MultiWorkspace::new(workspace, window, cx)
        });
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        let open_task = cx.spawn({
            let app_state = app_state.clone();
            async move |mut cx| {
                super::open_remote_project(
                    opts,
                    vec![
                        PathBuf::from(path!("/project/src")),
                        PathBuf::from(path!("/project")),
                        PathBuf::from(path!("/project/src/main.rs")),
                    ],
                    app_state,
                    workspace::OpenOptions {
                        workspace_matching: workspace::WorkspaceMatching::None,
                        requesting_window: Some(window),
                        ..workspace::OpenOptions::default()
                    },
                    &mut cx,
                )
                .await
            }
        });
        cx.run_until_parked();
        // Only the roots are resolved: the file joins the worktree of
        // `/project/src`, which comes before `/project` and so is a root.
        let mut resolved_paths = resolved_paths.lock().unwrap().clone();
        resolved_paths.sort();
        assert_eq!(
            resolved_paths,
            vec![
                path!("/project").to_owned(),
                path!("/project/src").to_owned()
            ]
        );
        let connection_modal = |cx: &mut TestAppContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.active_modal::<RemoteConnectionModal>(cx)
            })
        };
        assert!(connection_modal(cx).is_some());

        cx.dispatch_action(window.into(), menu::Cancel);
        let opened = open_task
            .with_timeout(OPEN_TIMEOUT, &cx.executor())
            .await
            .expect("cancelling should end the open")
            .unwrap();

        assert_eq!(opened, RemoteOpenOutcome::Cancelled(window));
        assert!(connection_modal(cx).is_none());
        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(
                    multi_workspace.workspaces().collect::<Vec<_>>(),
                    vec![&workspace]
                );
            })
            .unwrap();
    }

    /// Links to `/project` in the root and in the home directory, which the
    /// host expands `~` to.
    async fn insert_project_links(remote_fs: &FakeFs) {
        let home_dir = std::env::home_dir().unwrap();
        remote_fs.insert_tree(&home_dir, json!({})).await;
        for link in [PathBuf::from(path!("/link")), home_dir.join("link")] {
            remote_fs
                .insert_symlink(link, PathBuf::from(path!("/project")))
                .await;
        }
    }

    async fn init_remote_server(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (RemoteConnectionOptions, Entity<HeadlessProject>) {
        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let headless = serve_project(server_session, server_cx).await;
        drop(connect_guard);

        (opts, headless)
    }

    /// Registers a server for the next project that is opened on the host.
    async fn serve_another_project(
        opts: &RemoteConnectionOptions,
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> Entity<HeadlessProject> {
        let (server_session, connect_guard) =
            RemoteClient::fake_server_with_opts(opts, cx, server_cx);
        drop(connect_guard);
        serve_project(server_session, server_cx).await
    }

    /// The roots of each workspace in the window.
    fn workspace_roots(
        window: WindowHandle<MultiWorkspace>,
        cx: &TestAppContext,
    ) -> Vec<Vec<PathBuf>> {
        window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspaces()
                    .map(|workspace| {
                        let root_paths = workspace.read(cx).root_paths(cx);
                        root_paths.iter().map(|path| path.to_path_buf()).collect()
                    })
                    .collect()
            })
            .unwrap()
    }

    async fn serve_project(
        server_session: rpc::AnyProtoClient,
        server_cx: &mut TestAppContext,
    ) -> Entity<HeadlessProject> {
        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                        "lib.rs": "pub fn hello() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        for directory in [path!("/elsewhere"), path!("/unrelated")] {
            remote_fs.insert_tree(directory, json!({})).await;
        }
        remote_fs
            .insert_symlink(
                path!("/project/outside"),
                PathBuf::from(path!("/elsewhere")),
            )
            .await;
        insert_project_links(&remote_fs).await;
        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs.clone(),
                    http_client,
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        })
    }

    #[gpui::test]
    async fn test_find_existing_workspace_does_not_reuse_workspace_from_another_remote(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();
        let (opts, _headless) = init_remote_server(cx, server_cx).await;

        // First open: create a new window for the remote project.
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        open_remote_project(
            opts.clone(),
            paths,
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("first open_remote_project should succeed");

        executor.run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "First open should create exactly one window"
        );

        let first_window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let first_workspace = first_window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        let (other_opts, other_server_session, other_connect_guard) =
            RemoteClient::fake_server(cx, server_cx);
        let ping_handler = server_cx.new(|_| ());
        other_server_session.add_request_handler::<proto::Ping, _, _, _>(
            ping_handler.downgrade(),
            |_, _, _| async { Ok(proto::Ack {}) },
        );
        drop(other_connect_guard);
        let other_remote_client = RemoteClient::connect_mock(other_opts.clone(), cx).await;
        let other_project = cx.update(|cx| {
            Project::remote(
                other_remote_client,
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        });
        first_window
            .update(cx, |multi_workspace, window, cx| {
                let other_workspace =
                    cx.new(|cx| Workspace::new(None, other_project, app_state.clone(), window, cx));
                multi_workspace.add(other_workspace, window, cx);
            })
            .unwrap();

        let search_paths = vec![PathBuf::from(path!("/project/src/lib.rs"))];
        let found = find_existing_remote_workspace(
            &search_paths,
            &workspace::OpenOptions::default(),
            &other_opts,
            &mut async_cx,
        )
        .await;

        assert!(
            found.is_none(),
            "a matching path on another remote must not satisfy the request"
        );

        // Verify find_existing_workspace discovers the remote workspace.
        let found = find_existing_remote_workspace(
            &search_paths,
            &workspace::OpenOptions::default(),
            &opts,
            &mut async_cx,
        )
        .await;

        assert!(
            found.is_some(),
            "find_existing_workspace should locate the existing remote workspace"
        );
        let found = found.unwrap();
        assert_eq!(
            found.window, first_window,
            "find_existing_workspace should return the same window"
        );
        assert_eq!(
            found.workspace, first_workspace,
            "find_existing_workspace should return the workspace for the requested remote"
        );

        // Second open with the same connection options should reuse the window.
        let second_paths = vec![PathBuf::from(path!("/project/src/lib.rs"))];
        open_remote_project(
            opts.clone(),
            second_paths,
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("second open_remote_project should succeed via reuse");

        executor.run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "Second open should reuse the existing window, not create a new one"
        );

        let still_first_window =
            cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        assert_eq!(
            still_first_window, first_window,
            "The window handle should be the same after reuse"
        );
    }

    #[gpui::test]
    async fn test_local_file_reuses_local_workspace_when_remote_workspace_is_active(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let window = open_remote_project(
            opts,
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "project": { "src": { "lib.rs": "" } }, "local": {} }),
            )
            .await;
        let remote_workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let local_workspace = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.open_project(vec![path!("/local").into()], window, cx)
            })
            .unwrap()
            .await
            .unwrap();
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(remote_workspace.clone(), None, window, cx);
                assert!(
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .project()
                        .read(cx)
                        .is_via_remote_server()
                );
                window.activate_window();
            })
            .unwrap();

        let result = cx
            .update(|cx| {
                workspace::open_paths(
                    &[PathBuf::from(path!("/project/src/lib.rs"))],
                    app_state,
                    workspace::OpenOptions::default(),
                    cx,
                )
            })
            .await
            .unwrap();

        assert_eq!(result.window, window);
        assert_eq!(result.workspace, local_workspace);
        assert_eq!(cx.windows().len(), 1);
        assert!(matches!(result.opened_items.as_slice(), [Some(Ok(_))]));
    }

    #[gpui::test]
    async fn test_reopen_existing_remote_root_treats_root_as_directory(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        let remote_home = paths::home_dir();
        let canonical_project_path = remote_home.join("remote-reopen-root-project");
        remote_fs
            .insert_tree(
                &canonical_project_path,
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs.clone(),
                    http_client,
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts,
            vec![canonical_project_path.clone()],
            app_state,
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open_remote_project should succeed");

        executor.run_until_parked();

        let open_results = window
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    workspace.open_paths(
                        vec![canonical_project_path.clone()],
                        workspace::OpenOptions {
                            visible: Some(workspace::OpenVisible::All),
                            ..Default::default()
                        },
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;

        assert_eq!(open_results.len(), 1, "should return one open result");
        assert!(
            open_results[0].is_none(),
            "reopening a remote root directory should not try to open it as a file"
        );
    }

    #[gpui::test]
    async fn test_lost_project_reopened_in_another_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let disconnected_workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let workspace_id = disconnected_workspace
            .read_with(cx, |workspace, _| workspace.database_id())
            .unwrap();
        window_remote_client(window, cx)
            .update(cx, |client, cx| client.force_server_not_running(cx));
        cx.run_until_parked();

        let _restarted_headless = serve_another_project(&opts, cx, server_cx).await;
        // Without matching, as an open that matches reconnects the lost project in
        // its place.
        let connected_window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..workspace::OpenOptions::default()
            },
            &mut cx.to_async(),
        )
        .with_timeout(OPEN_TIMEOUT, &cx.executor())
        .await
        .unwrap()
        .unwrap();
        cx.run_until_parked();
        assert_ne!(connected_window, window);

        // The connected one is found, even from the window of the other.
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        let target = find_existing_remote_workspace(
            &paths,
            &workspace::OpenOptions::default(),
            &opts,
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        assert_eq!(target.window, connected_window);

        // Closing the disconnected one leaves the saved state in the session.
        let removed = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.remove(
                    [disconnected_workspace],
                    workspace::RemovalIntent::KeepProject,
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        assert!(removed);
        cx.run_until_parked();
        let (session_id, database) = cx.update(|cx| {
            (
                app_state.session.read(cx).id().to_owned(),
                workspace::WorkspaceDb::global(cx),
            )
        });
        let saved_workspaces = database
            .last_session_workspace_locations(&session_id, None, app_state.fs.as_ref())
            .await
            .unwrap();
        assert!(
            saved_workspaces
                .iter()
                .any(|workspace| workspace.workspace_id == workspace_id)
        );

        // A workspace that still has its connection keeps its saved state when another
        // window opens the project too.
        let _second_headless = serve_another_project(&opts, cx, server_cx).await;
        let open_task = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.find_or_create_workspace(
                    workspace::PathList::new(&paths),
                    Some(opts),
                    None,
                    |options, _, cx| remote_connection::connect_reusing_pool(options, cx),
                    None,
                    OpenMode::Activate,
                    None,
                    window,
                    cx,
                )
            })
            .unwrap();
        let second_workspace = open_task
            .with_timeout(OPEN_TIMEOUT, &cx.executor())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(second_workspace, target.workspace);
        assert_eq!(
            target
                .workspace
                .read_with(cx, |workspace, _| workspace.database_id()),
            Some(workspace_id)
        );
    }

    #[gpui::test]
    async fn test_open_waits_for_reconnecting_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let remote_workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let client = window_remote_client(window, cx);
        let local_workspace = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.open_project(vec![path!("/local").into()], window, cx)
            })
            .unwrap()
            .await
            .unwrap();

        // `zed -a` also matches a folder inside the project.
        for (paths, workspace_matching) in [
            (paths, workspace::WorkspaceMatching::MatchExact),
            (
                vec![PathBuf::from(path!("/project/src"))],
                workspace::WorkspaceMatching::MatchSubdirectory,
            ),
        ] {
            window
                .update(cx, |multi_workspace, window, cx| {
                    multi_workspace.activate(local_workspace.clone(), None, window, cx);
                })
                .unwrap();
            cx.run_until_parked();
            let shown = record_shown_workspaces(window, &client, cx);
            client.update(cx, |client, cx| client.force_heartbeat_timeout(0, cx));
            assert_eq!(
                client.read_with(cx, |client, _| client.connection_state()),
                ConnectionState::Reconnecting
            );

            let opened_window = open_remote_project(
                opts.clone(),
                paths,
                app_state.clone(),
                workspace::OpenOptions {
                    workspace_matching,
                    ..Default::default()
                },
                &mut cx.to_async(),
            )
            .with_timeout(OPEN_TIMEOUT, &cx.executor())
            .await
            .expect("the paths should open")
            .unwrap();

            assert_eq!(opened_window, window);
            assert_eq!(cx.update(|cx| cx.windows().len()), 1);
            assert_eq!(
                client.read_with(cx, |client, _| client.connection_state()),
                ConnectionState::Connected
            );
            assert_eq!(
                *shown.borrow(),
                vec![(remote_workspace.clone(), ConnectionState::Reconnecting)],
                "the workspace is shown while the request waits for it"
            );
        }
    }

    #[gpui::test]
    async fn test_open_does_not_wait_for_another_reconnecting_project(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, _paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let reconnecting_workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let reconnecting_client = window_remote_client(window, cx);
        let _other_headless = serve_another_project(&opts, cx, server_cx).await;
        let unrelated_root = PathBuf::from(path!("/unrelated"));
        reopen_in_window(&opts, vec![unrelated_root.clone()], &app_state, window, cx).await;
        let connected_workspace = window
            .update(cx, |multi_workspace, window, cx| {
                let connected_workspace = multi_workspace.workspace().clone();
                multi_workspace.activate(reconnecting_workspace.clone(), None, window, cx);
                connected_workspace
            })
            .unwrap();
        cx.run_until_parked();
        let shown = record_shown_workspaces(window, &reconnecting_client, cx);
        reconnecting_client.update(cx, |client, cx| client.force_heartbeat_timeout(0, cx));

        let opened_window = open_remote_project(
            opts,
            vec![unrelated_root],
            app_state,
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();

        assert_eq!(opened_window, window);
        assert_eq!(
            *shown.borrow(),
            vec![(connected_workspace, ConnectionState::Reconnecting)]
        );
    }

    #[gpui::test]
    async fn test_open_of_another_project_does_not_wait_for_a_reconnect(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, _paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let client = window_remote_client(window, cx);
        let _other_headless = serve_another_project(&opts, cx, server_cx).await;
        client.update(cx, |client, cx| client.force_heartbeat_timeout(0, cx));
        let state_at_new_window = Rc::new(RefCell::new(None));
        cx.update(|cx| {
            let client = client.clone();
            let state_at_new_window = state_at_new_window.clone();
            cx.observe_new(move |_: &mut MultiWorkspace, _, cx| {
                state_at_new_window
                    .borrow_mut()
                    .get_or_insert(client.read(cx).connection_state());
            })
            .detach();
        });

        let opened_window = open_remote_project(
            opts,
            vec![PathBuf::from(path!("/unrelated"))],
            app_state,
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .with_timeout(OPEN_TIMEOUT, &cx.executor())
        .await
        .expect("the project should open")
        .unwrap();

        assert_ne!(opened_window, window);
        assert_eq!(
            *state_at_new_window.borrow(),
            Some(ConnectionState::Reconnecting)
        );
    }

    /// Each workspace the window shows from now on, with the state `client`
    /// was in then.
    fn record_shown_workspaces(
        window: WindowHandle<MultiWorkspace>,
        client: &Entity<RemoteClient>,
        cx: &mut TestAppContext,
    ) -> Rc<RefCell<Vec<(Entity<Workspace>, ConnectionState)>>> {
        let shown = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let client = client.clone();
            let shown = shown.clone();
            cx.subscribe(
                &window.entity(cx).unwrap(),
                move |multi_workspace, event: &MultiWorkspaceEvent, cx| {
                    if let MultiWorkspaceEvent::ActiveWorkspaceChanged { .. } = event {
                        shown.borrow_mut().push((
                            multi_workspace.read(cx).workspace().clone(),
                            client.read(cx).connection_state(),
                        ));
                    }
                },
            )
            .detach();
        });
        shown
    }

    #[gpui::test]
    async fn test_symlink_reuses_reconnecting_workspace_in_its_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, _paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let client = window_remote_client(window, cx);
        client.update(cx, |client, cx| client.force_heartbeat_timeout(0, cx));
        assert_eq!(
            client.read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Reconnecting
        );

        let opened_window = reopen_in_window(
            &opts,
            vec![PathBuf::from(path!("/link"))],
            &app_state,
            window,
            cx,
        )
        .await;

        assert_eq!(opened_window, window);
        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(
                    multi_workspace.workspaces().collect::<Vec<_>>(),
                    vec![&workspace]
                );
            })
            .unwrap();
        assert_eq!(
            client.read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Connected
        );
    }

    #[gpui::test]
    async fn test_new_connection_stops_reconnecting_client_of_same_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let old_client = window_remote_client(window, cx);
        old_client.update(cx, |client, cx| client.force_heartbeat_timeout(0, cx));

        let new_window = open_remote_project(
            opts,
            paths,
            app_state,
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();

        assert_ne!(new_window, window);
        assert_eq!(
            old_client.read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Disconnected
        );
        assert_eq!(
            window_remote_client(new_window, cx)
                .read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Connected
        );
    }

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            // Tests run in parallel, and each saves and looks up workspaces
            // by connection, which a database they shared would mix up.
            cx.set_global(db::AppDatabase::test_new());
            let state = AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
            state
        })
    }

    async fn open_connected_remote_project(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (
        RemoteConnectionOptions,
        Vec<PathBuf>,
        Arc<AppState>,
        WindowHandle<MultiWorkspace>,
        Entity<HeadlessProject>,
    ) {
        let paths = vec![PathBuf::from(path!("/project"))];
        let (opts, app_state, window, headless) =
            open_remote_project_with_roots(paths.clone(), cx, server_cx).await;
        (opts, paths, app_state, window, headless)
    }

    fn window_remote_client(
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> Entity<RemoteClient> {
        window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_client()
                    .unwrap()
            })
            .unwrap()
    }

    #[gpui::test]
    async fn test_reconnect_button_reconnects_disconnected_project(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        stop_active_server(window, cx);
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Disconnected]
        );

        let _new_headless = start_server(&opts, cx, server_cx).await;
        let overlay = active_overlay(window, cx).expect("the dialog should be open");
        cx.update_window(window.into(), |_, window, cx| {
            overlay.update(cx, |overlay, cx| {
                overlay.handle_reconnect(&ClickEvent::default(), window, cx)
            });
        })
        .unwrap();
        cx.run_until_parked();

        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        assert_eq!(active_workspace_paths(window, cx), paths);
        assert_eq!(active_overlay(window, cx), None);
    }

    #[gpui::test]
    async fn test_showing_a_disconnected_member_reconnects_it_in_its_place(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, _paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let disconnected = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        stop_active_server(window, cx);
        let events = record_events(window, cx);

        // Showing it again while it is shown asks for nothing; its dialog is open.
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(disconnected.clone(), None, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(events.borrow().as_slice(), &[] as &[&str]);

        let local = open_local_project(window, &app_state, cx).await;
        let members_before = window
            .read_with(cx, |multi_workspace, _| {
                multi_workspace.workspaces().cloned().collect::<Vec<_>>()
            })
            .unwrap();
        let index = members_before
            .iter()
            .position(|member| *member == disconnected)
            .unwrap();
        events.borrow_mut().clear();

        let _new_headless = start_server(&opts, cx, server_cx).await;
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(disconnected.clone(), None, window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        assert_eq!(
            events.borrow().as_slice(),
            &[
                "ActiveWorkspaceChanged",
                "ReconnectRequested",
                "WorkspaceAdded",
                "WorkspaceReplaced",
                "WorkspaceRemoved",
                "ActiveWorkspaceChanged",
            ]
        );
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        let members_after = window
            .read_with(cx, |multi_workspace, _| {
                multi_workspace.workspaces().cloned().collect::<Vec<_>>()
            })
            .unwrap();
        assert_eq!(members_after.len(), members_before.len());
        assert!(members_after.contains(&local));
        assert_ne!(members_after[index], disconnected);
        assert_eq!(
            window
                .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
                .unwrap(),
            members_after[index]
        );

        let released = disconnected.downgrade();
        drop((disconnected, members_before));
        cx.run_until_parked();
        assert!(released.upgrade().is_none());
    }

    #[gpui::test]
    async fn test_repeated_reconnects_leave_one_member(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let members = member_count(window, cx);
        let mut headless_projects = Vec::new();
        for _ in 0..3 {
            stop_active_server(window, cx);
            headless_projects.push(start_server(&opts, cx, server_cx).await);
            switch_to_paths(window, &opts, &paths, cx).await.unwrap();
        }

        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        assert_eq!(member_count(window, cx), members);
    }

    #[gpui::test]
    async fn test_unsaved_edits_move_to_the_reconnected_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        check_unsaved_edits_move(true, cx, server_cx).await;
    }

    #[gpui::test]
    async fn test_unsaved_edits_move_without_restoring_unsaved_buffers(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        check_unsaved_edits_move(false, cx, server_cx).await;
    }

    async fn check_unsaved_edits_move(
        restore_unsaved_buffers: bool,
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        set_restore_unsaved_buffers(restore_unsaved_buffers, cx);
        edit_main_file(window, cx).await;
        // An edit that no editor shows, as an agent makes.
        let lib_buffer = window
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.project().update(cx, |project, cx| {
                        let project_path = project
                            .find_project_path(path!("/project/src/lib.rs"), cx)
                            .unwrap();
                        project.open_buffer(project_path, cx)
                    })
                })
            })
            .unwrap()
            .await
            .unwrap();
        lib_buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "unsaved ")], None, cx));
        // An untitled buffer in an editor is a document; one that only a view uses,
        // as a commit message is, is not.
        let project = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace().read(cx).project().clone()
            })
            .unwrap();
        for (text, shown) in [("scratch", true), ("internal", false)] {
            let buffer = project
                .update(cx, |project, cx| project.create_buffer(None, shown, cx))
                .await
                .unwrap();
            buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
            if shown {
                window
                    .update(cx, |multi_workspace, window, cx| {
                        multi_workspace.workspace().update(cx, |workspace, cx| {
                            let editor = cx.new(|cx| {
                                editor::Editor::for_buffer(
                                    buffer,
                                    Some(project.clone()),
                                    window,
                                    cx,
                                )
                            });
                            workspace.add_item_to_active_pane(
                                Box::new(editor),
                                None,
                                true,
                                window,
                                cx,
                            );
                        })
                    })
                    .unwrap();
            }
        }
        cx.executor()
            .advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        stop_active_server(window, cx);

        let _new_headless = start_server(&opts, cx, server_cx).await;
        let reconnected = switch_to_paths(window, &opts, &paths, cx).await.unwrap();

        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        assert_eq!(
            editor_texts(&reconnected, cx),
            vec![
                "scratch".to_string(),
                "unsaved fn main() {}".to_string(),
                "unsaved pub fn hello() {}".to_string()
            ]
        );
        assert_eq!(
            untitled_texts(&reconnected, cx),
            vec!["scratch".to_string()]
        );
    }

    #[gpui::test]
    async fn test_text_of_a_root_gone_from_the_host_moves_to_an_untitled_buffer(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let roots = vec![
            PathBuf::from(path!("/project")),
            PathBuf::from(path!("/other/notes")),
        ];
        let (opts, _app_state, window, _headless) =
            open_remote_project_with_roots(roots.clone(), cx, server_cx).await;
        let open_task = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_abs_path(
                        PathBuf::from(path!("/other/notes/notes.txt")),
                        workspace::OpenOptions::default(),
                        window,
                        cx,
                    )
                })
            })
            .unwrap();
        let editor = open_task
            .await
            .unwrap()
            .downcast::<editor::Editor>()
            .unwrap();
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.insert("unsaved ", window, cx));
            })
            .unwrap();
        drop(editor);
        stop_active_server(window, cx);

        let (server_session, connect_guard) =
            RemoteClient::fake_server_with_opts(&opts, cx, server_cx);
        drop(connect_guard);
        let _new_headless = new_headless_project(server_session, project_tree(), server_cx).await;
        let reconnected = switch_to_paths(window, &opts, &roots, cx).await.unwrap();

        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        assert_eq!(
            untitled_texts(&reconnected, cx),
            vec!["unsaved notes".to_string()]
        );
        assert_eq!(
            editor_texts(&reconnected, cx),
            vec!["unsaved notes".to_string()]
        );
        // One for the missing root and one for the text that moved.
        let notification_count =
            reconnected.read_with(cx, |workspace, _| workspace.notification_ids().len());
        assert_eq!(notification_count, 2);
    }

    #[gpui::test]
    async fn test_failed_reconnects_leave_the_member_in_place(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, _app_state, window, _headless) = open_remote_project_with_roots(
            vec![PathBuf::from(path!("/project/src"))],
            cx,
            server_cx,
        )
        .await;
        let disconnected = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        stop_active_server(window, cx);

        let cancelled = reconnect_with(
            window,
            &disconnected,
            |_, _, _| gpui::Task::ready(Ok(None)),
            cx,
        )
        .await;
        assert!(matches!(cancelled, Err(ReconnectError::Cancelled)));

        let connect_failed = reconnect_with(
            window,
            &disconnected,
            |_, _, _| gpui::Task::ready(Err(anyhow::anyhow!("the host is unreachable"))),
            cx,
        )
        .await;
        assert!(matches!(connect_failed, Err(ReconnectError::Connect(_))));

        let (server_session, connect_guard) =
            RemoteClient::fake_server_with_opts(&opts, cx, server_cx);
        drop(connect_guard);
        let _empty_headless =
            new_headless_project(server_session, json!({ "elsewhere": {} }), server_cx).await;
        let roots_missing = reconnect_with(
            window,
            &disconnected,
            |options, _, cx| remote_connection::connect_reusing_pool(options, cx),
            cx,
        )
        .await;
        assert!(matches!(
            roots_missing,
            Err(ReconnectError::RootsMissing(_))
        ));

        window
            .read_with(cx, |multi_workspace, _| {
                assert!(multi_workspace.pending_reconnect(&disconnected).is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_member_removed_while_connecting_stays_removed(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, _paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let disconnected = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        stop_active_server(window, cx);
        let local = open_local_project(window, &app_state, cx).await;
        let members = member_count(window, cx);

        let _new_headless = start_server(&opts, cx, server_cx).await;
        let (connect_tx, connect_rx) = oneshot::channel::<()>();
        let reconnect = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.reconnect(
                    &disconnected,
                    Box::new(move |options, _, cx| {
                        let connect = remote_connection::connect_reusing_pool(options, cx);
                        cx.spawn(async move |_, _| {
                            connect_rx.await.ok();
                            connect.await
                        })
                    }),
                    window,
                    cx,
                )
            })
            .unwrap();
        let remove = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.remove(
                    [disconnected.clone()],
                    workspace::RemovalIntent::CloseProject,
                    window,
                    cx,
                )
            })
            .unwrap();
        assert!(remove.await.unwrap());
        connect_tx.send(()).unwrap();

        assert!(matches!(
            reconnect.await,
            Err(ReconnectError::MemberRemoved)
        ));
        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspace(), &local);
                assert!(
                    !multi_workspace
                        .workspaces()
                        .any(|member| *member == disconnected)
                );
            })
            .unwrap();
        assert_eq!(member_count(window, cx), members - 1);
        assert_eq!(remote_connection_states(window, cx), vec![]);
    }

    #[gpui::test]
    async fn test_concurrent_reconnects_share_one_connection(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, _paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let disconnected = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        stop_active_server(window, cx);
        let _new_headless = start_server(&opts, cx, server_cx).await;

        let connect_count = Rc::new(Cell::new(0));
        let reconnects = (0..2)
            .map(|_| {
                let connect_count = connect_count.clone();
                window
                    .update(cx, |multi_workspace, window, cx| {
                        multi_workspace.reconnect(
                            &disconnected,
                            Box::new(move |options, _, cx| {
                                connect_count.set(connect_count.get() + 1);
                                remote_connection::connect_reusing_pool(options, cx)
                            }),
                            window,
                            cx,
                        )
                    })
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let reconnected = futures::future::join_all(reconnects).await;

        assert_eq!(connect_count.get(), 1);
        let first = reconnected[0].clone().unwrap();
        assert_eq!(reconnected[1].clone().unwrap(), first);
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        window
            .read_with(cx, |multi_workspace, _| {
                assert!(multi_workspace.pending_reconnect(&disconnected).is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_opening_a_file_of_a_disconnected_project_reconnects_it(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, _paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        stop_active_server(window, cx);

        let _new_headless = start_server(&opts, cx, server_cx).await;
        let opened_window = open_remote_project(
            opts,
            vec![PathBuf::from(path!("/project/src/lib.rs"))],
            app_state,
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();

        assert_eq!(opened_window, window);
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        assert_eq!(active_editor_text(window, cx), "pub fn hello() {}");
    }

    #[gpui::test]
    async fn test_reconnecting_keeps_nested_roots_in_order(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        // A folder stays a root beside its parent only when it is opened first.
        let roots = vec![
            PathBuf::from(path!("/project/src")),
            PathBuf::from(path!("/project")),
        ];
        let (opts, _app_state, window, _headless) =
            open_remote_project_with_roots(roots.clone(), cx, server_cx).await;
        assert_eq!(active_workspace_paths(window, cx), roots);
        stop_active_server(window, cx);

        let _new_headless = start_server(&opts, cx, server_cx).await;
        switch_to_paths(window, &opts, &roots, cx).await.unwrap();

        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        assert_eq!(active_workspace_paths(window, cx), roots);
    }

    #[gpui::test]
    async fn test_project_picker_reconnects_disconnected_project(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, _paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        stop_active_server(window, cx);
        open_local_project(window, &app_state, cx).await;

        let _new_headless = start_server(&opts, cx, server_cx).await;
        pick_remote_project(window, cx);
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        assert_eq!(active_overlay(window, cx), None);
    }

    #[gpui::test]
    async fn test_dialog_shows_why_the_project_is_still_disconnected(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (_opts, _paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let disconnected = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        stop_active_server(window, cx);
        let overlay = active_overlay(window, cx).unwrap();

        let reconnect_failing_with = |error: Option<&'static str>, cx: &mut TestAppContext| {
            window
                .update(cx, |multi_workspace, window, cx| {
                    DisconnectedOverlay::reconnect(
                        multi_workspace,
                        &disconnected,
                        Box::new(move |_, _, _| {
                            gpui::Task::ready(match error {
                                Some(error) => Err(anyhow::anyhow!(error)),
                                None => Ok(None),
                            })
                        }),
                        window,
                        cx,
                    )
                })
                .unwrap();
            cx.run_until_parked();
        };

        reconnect_failing_with(Some("the host is unreachable"), cx);
        overlay.read_with(cx, |overlay, _| match overlay.state() {
            OverlayState::Failed(error) => assert_eq!(error.as_ref(), "the host is unreachable"),
            _ => panic!("the dialog should show the failure"),
        });

        reconnect_failing_with(None, cx);
        overlay.read_with(cx, |overlay, _| {
            assert!(matches!(overlay.state(), OverlayState::Disconnected))
        });
        assert_eq!(active_overlay(window, cx), Some(overlay));
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Disconnected]
        );
    }

    #[gpui::test]
    async fn test_collab_project_that_stopped_sharing_is_not_reconnected(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/guest"), json!({}))
            .await;
        let project = Project::test(app_state.fs.clone(), [path!("/guest").as_ref()], cx).await;
        project.update(cx, |project, cx| {
            project.mark_as_collab_for_testing();
            project.disconnected_from_host(cx);
        });
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let events = record_events(window, cx);
        let local = open_local_project(window, &app_state, cx).await;
        let guest = window
            .read_with(cx, |multi_workspace, _| {
                multi_workspace
                    .workspaces()
                    .find(|workspace| **workspace != local)
                    .unwrap()
                    .clone()
            })
            .unwrap();
        assert!(guest.read_with(cx, |guest, cx| !guest.needs_reconnect(cx)));
        events.borrow_mut().clear();

        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(guest.clone(), None, window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        assert_eq!(events.borrow().as_slice(), &["ActiveWorkspaceChanged"]);
        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspace(), &guest);
            })
            .unwrap();
    }

    async fn open_remote_project_with_roots(
        roots: Vec<PathBuf>,
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (
        RemoteConnectionOptions,
        Arc<AppState>,
        WindowHandle<MultiWorkspace>,
        Entity<HeadlessProject>,
    ) {
        let app_state = init_test(cx);
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let mut tree = project_tree();
        tree["other"] = json!({ "notes": { "notes.txt": "notes" } });
        let headless = new_headless_project(server_session, tree, server_cx).await;
        drop(connect_guard);

        let window = open_remote_project(
            opts.clone(),
            roots,
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.executor()
            .advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        (opts, app_state, window, headless)
    }

    /// The files of a host, from its root.
    fn project_tree() -> serde_json::Value {
        json!({
            "project": {
                "src": {
                    "main.rs": "fn main() {}",
                    "lib.rs": "pub fn hello() {}",
                }
            }
        })
    }

    /// Registers a server that the next connection to `opts` reaches.
    async fn start_server(
        opts: &RemoteConnectionOptions,
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> Entity<HeadlessProject> {
        let (server_session, connect_guard) =
            RemoteClient::fake_server_with_opts(opts, cx, server_cx);
        drop(connect_guard);
        new_headless_project(server_session, project_tree(), server_cx).await
    }

    /// A server whose files are `tree`.
    async fn new_headless_project(
        server_session: rpc::AnyProtoClient,
        tree: serde_json::Value,
        server_cx: &mut TestAppContext,
    ) -> Entity<HeadlessProject> {
        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs.insert_tree(path!("/"), tree).await;
        insert_project_links(&remote_fs).await;
        server_cx.update(HeadlessProject::init);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs,
                    http_client: Arc::new(BlockedHttpClient),
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages,
                    extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        })
    }

    fn stop_active_server(window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext) {
        window_remote_client(window, cx)
            .update(cx, |client, cx| client.force_server_not_running(cx));
        cx.run_until_parked();
    }

    fn set_restore_unsaved_buffers(restore_unsaved_buffers: bool, cx: &mut TestAppContext) {
        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .session
                        .get_or_insert_default()
                        .restore_unsaved_buffers = Some(restore_unsaved_buffers);
                });
            });
        });
    }

    /// The names of the events `window` emits from now on.
    fn record_events(
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> Rc<RefCell<Vec<&'static str>>> {
        let events = Rc::new(RefCell::new(Vec::new()));
        window
            .update(cx, |_, _, cx| {
                let events = events.clone();
                cx.subscribe(&cx.entity(), move |_, _, event, _| {
                    events.borrow_mut().push(match event {
                        MultiWorkspaceEvent::ActiveWorkspaceChanged { .. } => {
                            "ActiveWorkspaceChanged"
                        }
                        MultiWorkspaceEvent::WorkspaceAdded(_) => "WorkspaceAdded",
                        MultiWorkspaceEvent::WorkspaceRemoved(_) => "WorkspaceRemoved",
                        MultiWorkspaceEvent::WorkspaceReplaced { .. } => "WorkspaceReplaced",
                        MultiWorkspaceEvent::ReconnectRequested(_) => "ReconnectRequested",
                        MultiWorkspaceEvent::ProjectGroupsChanged => "ProjectGroupsChanged",
                        MultiWorkspaceEvent::MoveToNewWindowRequested(_) => {
                            "MoveToNewWindowRequested"
                        }
                    })
                })
                .detach();
            })
            .unwrap();
        events
    }

    async fn open_local_project(
        window: WindowHandle<MultiWorkspace>,
        app_state: &Arc<AppState>,
        cx: &mut TestAppContext,
    ) -> Entity<Workspace> {
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/local"), json!({}))
            .await;
        let open_task = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.open_project(vec![PathBuf::from(path!("/local"))], window, cx)
            })
            .unwrap();
        let local = open_task.await.unwrap();
        cx.run_until_parked();
        local
    }

    async fn reconnect_with(
        window: WindowHandle<MultiWorkspace>,
        member: &Entity<Workspace>,
        connect: impl FnOnce(
            RemoteConnectionOptions,
            &mut gpui::Window,
            &mut gpui::Context<MultiWorkspace>,
        ) -> gpui::Task<Result<Option<Entity<RemoteClient>>>>
        + 'static,
        cx: &mut TestAppContext,
    ) -> Result<Entity<Workspace>, ReconnectError> {
        let reconnect = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.reconnect(member, Box::new(connect), window, cx)
            })
            .unwrap();
        let result = reconnect.await;
        cx.run_until_parked();
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Disconnected]
        );
        window
            .read_with(cx, |multi_workspace, _| {
                assert!(
                    multi_workspace
                        .workspaces()
                        .any(|workspace| workspace == member)
                );
            })
            .unwrap();
        result
    }

    fn member_count(window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext) -> usize {
        window
            .read_with(cx, |multi_workspace, _| {
                multi_workspace.workspaces().count()
            })
            .unwrap()
    }

    fn remote_connection_states(
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> Vec<ConnectionState> {
        window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspaces()
                    .filter_map(|workspace| {
                        let client = workspace.read(cx).project().read(cx).remote_client()?;
                        Some(client.read(cx).connection_state())
                    })
                    .collect()
            })
            .unwrap()
    }

    fn active_workspace_paths(
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> Vec<PathBuf> {
        window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                let root_paths = workspace.root_paths(cx);
                root_paths.iter().map(|path| path.to_path_buf()).collect()
            })
            .unwrap()
    }

    fn active_overlay(
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> Option<Entity<DisconnectedOverlay>> {
        window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace().read(cx).active_modal(cx)
            })
            .unwrap()
    }

    fn pick_remote_project(window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext) {
        let picker = window
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let focus_handle = workspace.read(cx).focus_handle(cx);
                let window_projects = multi_workspace.navigation(cx);
                let popover = crate::RecentProjects::popover(
                    workspace.downgrade(),
                    window_projects,
                    Some(false),
                    focus_handle,
                    window,
                    cx,
                );
                popover.read(cx).picker.clone()
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                picker.update(cx, |picker, cx| {
                    let delegate = &picker.delegate;
                    let index = delegate
                        .filtered_entries
                        .iter()
                        .position(|entry| match entry {
                            crate::ProjectPickerEntry::ProjectGroup(hit) => delegate
                                .window_projects
                                .get(hit.candidate_id)
                                .is_some_and(|entry| entry.project_group_key(cx).host().is_some()),
                            _ => false,
                        })
                        .expect("the remote project should be listed");
                    picker.delegate.set_selected_index(index, window, cx);
                    picker.delegate.confirm(false, window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
    }

    /// Opens `paths` the way switching to a worktree does.
    async fn switch_to_paths(
        window: WindowHandle<MultiWorkspace>,
        opts: &RemoteConnectionOptions,
        paths: &[PathBuf],
        cx: &mut TestAppContext,
    ) -> Result<Entity<Workspace>> {
        let switch_task = window
            .update(cx, |multi_workspace, window, cx| {
                let active_workspace = multi_workspace.workspace().clone();
                multi_workspace.find_or_create_workspace(
                    util::path_list::PathList::new(paths),
                    Some(opts.clone()),
                    None,
                    move |options, window, cx| {
                        remote_connection::connect_with_modal(
                            &active_workspace,
                            options,
                            window,
                            cx,
                        )
                    },
                    None,
                    workspace::OpenMode::Activate,
                    None,
                    window,
                    cx,
                )
            })
            .unwrap();
        let workspace = switch_task.await;
        cx.executor()
            .advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        workspace
    }

    async fn edit_main_file(window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext) {
        let open_task = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_abs_path(
                        PathBuf::from(path!("/project/src/main.rs")),
                        workspace::OpenOptions::default(),
                        window,
                        cx,
                    )
                })
            })
            .unwrap();
        let editor = open_task
            .await
            .unwrap()
            .downcast::<editor::Editor>()
            .unwrap();
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.insert("unsaved ", window, cx));
            })
            .unwrap();
        cx.executor()
            .advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
    }

    fn active_editor_text(window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext) -> String {
        window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                let editor = workspace.active_item_as::<editor::Editor>(cx).unwrap();
                editor.read(cx).text(cx)
            })
            .unwrap()
    }

    /// The texts of the untitled buffers of `workspace`, sorted.
    fn untitled_texts(workspace: &Entity<Workspace>, cx: &mut TestAppContext) -> Vec<String> {
        workspace.read_with(cx, |workspace, cx| {
            let mut texts = workspace
                .project()
                .read(cx)
                .opened_buffers(cx)
                .into_iter()
                .filter(|buffer| buffer.read(cx).file().is_none())
                .map(|buffer| buffer.read(cx).text())
                .collect::<Vec<_>>();
            texts.sort();
            texts
        })
    }

    /// The texts of the editors of `workspace`, sorted.
    fn editor_texts(workspace: &Entity<Workspace>, cx: &mut TestAppContext) -> Vec<String> {
        workspace.read_with(cx, |workspace, cx| {
            let mut texts = workspace
                .items_of_type::<editor::Editor>(cx)
                .map(|editor| editor.read(cx).text(cx))
                .collect::<Vec<_>>();
            texts.sort();
            texts
        })
    }
}
