use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::FutureExt as _;
use futures::future::Shared;

use gpui::{
    AnyView, App, Context, Corners, DragMoveEvent, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, ManagedView, MouseButton, Pixels, Render, Subscription, Task, TaskExt, WeakEntity,
    Window, WindowId, actions, deferred, px,
};
pub use project::ProjectGroupKey;
use project::{DisableAiSettings, Project, WorktreePaths};
use remote::{RemoteClient, RemoteConnectionOptions};
use settings::Settings;
pub use settings::SidebarSide;
use std::cell::Cell;
use std::fmt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use ui::prelude::*;
use util::ResultExt;
use util::path_list::PathList;
use zed_actions::agents_sidebar::{ImportThreads, ToggleThreadSwitcher};

use agent_settings::AgentSettings;
use settings::SidebarDockPosition;
use ui::{ContextMenu, right_click_menu};

const SIDEBAR_RESIZE_HANDLE_SIZE: Pixels = px(6.0);

use crate::open_remote_project_with_existing_connection;
use crate::{
    AppState, CloseIntent, CloseWindow, DockPosition, Event as WorkspaceEvent, Item, ModalView,
    OpenMode, OpenOptions, Panel, ProjectIdentity, Workspace, WorkspaceId, WorkspaceMatching,
    client_side_decorations_with_rounded_corners, local_root_plan, open_items, open_paths,
    persistence::{
        WorkspaceDb,
        model::{MultiWorkspaceState, SerializedWorkspaceLocation, SessionWorkspace},
    },
    project_identity, restore_toolchains,
};

actions!(
    multi_workspace,
    [
        /// Toggles the workspace switcher sidebar.
        ToggleWorkspaceSidebar,
        /// Closes the workspace sidebar.
        CloseWorkspaceSidebar,
        /// Moves focus to or from the workspace sidebar without closing it.
        FocusWorkspaceSidebar,
        /// Activates the next project in the window.
        NextProject,
        /// Activates the previous project in the window.
        PreviousProject,
        /// Moves the active project up in the window's project list.
        MoveProjectUp,
        /// Moves the active project down in the window's project list.
        MoveProjectDown,
        /// Activates the next thread in sidebar order.
        NextThread,
        /// Activates the previous thread in sidebar order.
        PreviousThread,
        /// Creates a new thread in the current workspace.
        NewThread,
        /// Moves the active project to a new window.
        MoveProjectToNewWindow,
    ]
);

#[derive(Default)]
pub struct SidebarRenderState {
    pub open: bool,
    pub side: SidebarSide,
}

pub fn sidebar_side_context_menu(
    id: impl Into<ElementId>,
    cx: &App,
) -> ui::RightClickMenu<ContextMenu> {
    let current_position = AgentSettings::get_global(cx).threads_sidebar.position;
    right_click_menu(id).menu(move |window, cx| {
        let fs = <dyn fs::Fs>::global(cx);
        ContextMenu::build(window, cx, move |mut menu, _, _cx| {
            let positions: [(SidebarDockPosition, &str); 2] = [
                (SidebarDockPosition::Left, "Left"),
                (SidebarDockPosition::Right, "Right"),
            ];
            for (position, label) in positions {
                let fs = fs.clone();
                menu = menu.toggleable_entry(
                    label,
                    position == current_position,
                    IconPosition::Start,
                    None,
                    move |_window, cx| {
                        let side = match position {
                            SidebarDockPosition::Left => "left",
                            SidebarDockPosition::Right => "right",
                        };
                        telemetry::event!("Sidebar Side Changed", side = side);
                        settings::update_settings_file(fs.clone(), cx, move |settings, _cx| {
                            settings
                                .agent
                                .get_or_insert_default()
                                .set_threads_sidebar_position(Some(position));
                        });
                    },
                );
            }
            menu
        })
    })
}

pub enum MultiWorkspaceEvent {
    ActiveWorkspaceChanged {
        source_workspace: Option<WeakEntity<Workspace>>,
    },
    WorkspaceAdded(Entity<Workspace>),
    WorkspaceRemoved(EntityId),
    /// A member was swapped for the workspace that reconnected its project.
    /// Emitted between `WorkspaceAdded(new)` and `WorkspaceRemoved(old)`.
    WorkspaceReplaced {
        old: EntityId,
        new: Entity<Workspace>,
    },
    /// The shown member lost its remote connection and should reconnect.
    ReconnectRequested(Entity<Workspace>),
    ProjectGroupsChanged,
    /// The user asked to move a member to a new window, which only the crate
    /// that opens remote projects can reopen.
    MoveToNewWindowRequested(Entity<Workspace>),
}

/// Establishes the connection for a reconnect; resolves to `None` when cancelled.
pub type ConnectRemote = Box<
    dyn FnOnce(
        RemoteConnectionOptions,
        &mut Window,
        &mut Context<MultiWorkspace>,
    ) -> Task<Result<Option<Entity<RemoteClient>>>>,
>;

pub type ReconnectTask = Shared<Task<Result<Entity<Workspace>, ReconnectError>>>;

/// Why a reconnect left the member in place.
#[derive(Clone, Debug)]
pub enum ReconnectError {
    /// The connection prompt was cancelled.
    Cancelled,
    /// Connecting to the host failed.
    Connect(Arc<anyhow::Error>),
    /// None of the member's roots opened on the new connection.
    RootsMissing(Arc<anyhow::Error>),
    /// The member left the window while connecting.
    MemberRemoved,
}

impl fmt::Display for ReconnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "The connection was cancelled"),
            Self::Connect(error) | Self::RootsMissing(error) => write!(f, "{error:#}"),
            Self::MemberRemoved => write!(f, "The project was closed while connecting"),
        }
    }
}

impl std::error::Error for ReconnectError {}

pub enum SidebarEvent {
    SerializeNeeded,
}

pub trait Sidebar: Focusable + Render + EventEmitter<SidebarEvent> + Sized {
    fn width(&self, cx: &App) -> Pixels;
    fn set_width(&mut self, width: Option<Pixels>, cx: &mut Context<Self>);
    fn has_notifications(&self, cx: &App) -> bool;
    fn side(&self, _cx: &App) -> SidebarSide;

    fn is_threads_list_view_active(&self) -> bool {
        true
    }
    /// Whether the sidebar still lists, under the old group, saved threads or terminals that do not move with the re-keyed workspace.
    fn retains_project_group(
        &self,
        _old_worktree_paths: &WorktreePaths,
        _new_git_worktree_paths: &WorktreePaths,
        _cx: &App,
    ) -> bool {
        false
    }
    /// Makes focus reset back to the search editor upon toggling the sidebar from outside
    fn prepare_for_focus(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}
    /// Opens or cycles the thread switcher popup.
    fn toggle_thread_switcher(
        &mut self,
        _select_last: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    /// Activates the next or previous thread in sidebar order.
    fn cycle_thread(&mut self, _forward: bool, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Opens the modal that imports threads from external agents.
    fn import_threads(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Return an opaque JSON blob of sidebar-specific state to persist.
    fn serialized_state(&self, _cx: &App) -> Option<String> {
        None
    }

    /// Restore sidebar state from a previously-serialized blob.
    fn restore_serialized_state(
        &mut self,
        _state: &str,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
}

pub trait SidebarHandle: 'static + Send + Sync {
    fn width(&self, cx: &App) -> Pixels;
    fn set_width(&self, width: Option<Pixels>, cx: &mut App);
    fn focus_handle(&self, cx: &App) -> FocusHandle;
    fn focus(&self, window: &mut Window, cx: &mut App);
    fn prepare_for_focus(&self, window: &mut Window, cx: &mut App);
    fn has_notifications(&self, cx: &App) -> bool;
    fn to_any(&self) -> AnyView;
    fn entity_id(&self) -> EntityId;
    fn toggle_thread_switcher(&self, select_last: bool, window: &mut Window, cx: &mut App);
    fn cycle_thread(&self, forward: bool, window: &mut Window, cx: &mut App);
    fn import_threads(&self, window: &mut Window, cx: &mut App);

    fn is_threads_list_view_active(&self, cx: &App) -> bool;
    fn retains_project_group(
        &self,
        old_worktree_paths: &WorktreePaths,
        new_git_worktree_paths: &WorktreePaths,
        cx: &App,
    ) -> bool;

    fn side(&self, cx: &App) -> SidebarSide;
    fn serialized_state(&self, cx: &App) -> Option<String>;
    fn restore_serialized_state(&self, state: &str, window: &mut Window, cx: &mut App);
}

#[derive(Clone)]
pub struct DraggedSidebar;

impl Render for DraggedSidebar {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

impl<T: Sidebar> SidebarHandle for Entity<T> {
    fn width(&self, cx: &App) -> Pixels {
        self.read(cx).width(cx)
    }

    fn set_width(&self, width: Option<Pixels>, cx: &mut App) {
        self.update(cx, |this, cx| this.set_width(width, cx))
    }

    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        let handle = self.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    fn prepare_for_focus(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.prepare_for_focus(window, cx));
    }

    fn has_notifications(&self, cx: &App) -> bool {
        self.read(cx).has_notifications(cx)
    }

    fn to_any(&self) -> AnyView {
        self.clone().into()
    }

    fn entity_id(&self) -> EntityId {
        Entity::entity_id(self)
    }

    fn toggle_thread_switcher(&self, select_last: bool, window: &mut Window, cx: &mut App) {
        let entity = self.clone();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.toggle_thread_switcher(select_last, window, cx);
            });
        });
    }

    fn cycle_thread(&self, forward: bool, window: &mut Window, cx: &mut App) {
        let entity = self.clone();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.cycle_thread(forward, window, cx);
            });
        });
    }

    fn import_threads(&self, window: &mut Window, cx: &mut App) {
        let entity = self.clone();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.import_threads(window, cx);
            });
        });
    }

    fn is_threads_list_view_active(&self, cx: &App) -> bool {
        self.read(cx).is_threads_list_view_active()
    }

    fn retains_project_group(
        &self,
        old_worktree_paths: &WorktreePaths,
        new_git_worktree_paths: &WorktreePaths,
        cx: &App,
    ) -> bool {
        self.read(cx)
            .retains_project_group(old_worktree_paths, new_git_worktree_paths, cx)
    }

    fn side(&self, cx: &App) -> SidebarSide {
        self.read(cx).side(cx)
    }

    fn serialized_state(&self, cx: &App) -> Option<String> {
        self.read(cx).serialized_state(cx)
    }

    fn restore_serialized_state(&self, state: &str, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| {
            this.restore_serialized_state(state, window, cx)
        })
    }
}

#[derive(Clone)]
pub struct ProjectGroup {
    pub key: ProjectGroupKey,
    pub workspaces: Vec<Entity<Workspace>>,
    pub expanded: bool,
}

pub struct SerializedProjectGroupState {
    pub key: ProjectGroupKey,
    pub expanded: bool,
}

#[derive(Clone)]
pub struct ProjectGroupState {
    pub key: ProjectGroupKey,
    pub expanded: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RemovalIntent {
    KeepProject,
    CloseProject,
}

/// What a held workspace is to its window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// Shown until the window's first member arrives, as a window always shows
    /// a workspace. It is never listed or matched, and showing a member drops it.
    StandIn,
    /// A workspace of the window, listed in its navigation.
    Member,
}

/// One row per workspace held by this window. The displayed workspace is
/// always one of these rows; `activated_at` records when it was last displayed.
struct HeldWorkspace {
    workspace: Entity<Workspace>,
    role: Role,
    activated_at: Option<u64>,
}

/// How [`MultiWorkspace::place`] shows the workspace it places.
#[derive(Clone)]
pub enum Placement {
    /// Shows it, remembering the workspace it was opened from.
    Activate {
        source: Option<WeakEntity<Workspace>>,
    },
    /// Adds it without showing it.
    Background,
    /// Shows it under a project group that its roots do not give yet, as a
    /// remote project's roots are only known once it is connected.
    Provisional(ProjectGroupKey),
}

/// Where [`MultiWorkspace::place`] put a workspace.
#[derive(Clone, Debug, PartialEq)]
pub enum Placed {
    /// A connected member was this project already, so the candidate was not
    /// added: it is dropped with its project unless its caller keeps it.
    Existing(Entity<Workspace>),
    /// The candidate is a member now.
    Inserted(Entity<Workspace>),
}

impl Placed {
    /// The member that is the project now.
    pub fn workspace(&self) -> &Entity<Workspace> {
        match self {
            Self::Existing(workspace) | Self::Inserted(workspace) => workspace,
        }
    }
}

/// A row of the window's navigation, in the order "This Window" lists them and
/// Next/Previous Project steps through them.
#[derive(Clone, Debug, PartialEq)]
pub enum WindowProject {
    /// A member workspace. Members follow their project group's position;
    /// those in no group, such as one without roots, come last.
    Workspace(Entity<Workspace>),
    /// A project group restored from the session, with no workspace open yet.
    Unopened(ProjectGroupKey),
}

impl WindowProject {
    /// The project group it belongs to.
    pub fn project_group_key(&self, cx: &App) -> ProjectGroupKey {
        match self {
            Self::Workspace(workspace) => workspace.read(cx).project_group_key(cx),
            Self::Unopened(key) => key.clone(),
        }
    }

    /// A workspace's roots, which differ from its group's in a linked
    /// worktree, or an unopened group's paths.
    pub fn paths(&self, cx: &App) -> PathList {
        match self {
            Self::Workspace(workspace) => PathList::new(&workspace.read(cx).root_paths(cx)),
            Self::Unopened(key) => key.path_list().clone(),
        }
    }
}

pub struct MultiWorkspace {
    window_id: WindowId,
    held: Vec<HeldWorkspace>,
    project_groups: Vec<ProjectGroupState>,
    /// Source of truth for which workspace is presented in this window, shared
    /// with each member `Workspace` so they can tell whether they own the
    /// platform window's title and edited indicator. This only exists to prevent
    /// Workspaces from having to read their parent MultiWorkspace to check
    /// chrome ownership, as that might cause a double lease. Kept in sync with
    /// `active_workspace`.
    active_workspace_id: Rc<Cell<EntityId>>,
    sidebar: Option<Box<dyn SidebarHandle>>,
    sidebar_open: bool,
    sidebar_overlay: Option<AnyView>,
    pending_bindings_popup: Option<AnyView>,
    pending_removal_tasks: Vec<Task<()>>,
    /// In-flight reconnects by the member they revive, at most one per member;
    /// each task removes its entry when it resolves.
    reconnects: HashMap<EntityId, ReconnectTask>,
    _serialize_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    previous_focus_handle: Option<FocusHandle>,
}

impl EventEmitter<MultiWorkspaceEvent> for MultiWorkspace {}

impl MultiWorkspace {
    pub fn sidebar_side(&self, cx: &App) -> SidebarSide {
        self.sidebar
            .as_ref()
            .map_or(SidebarSide::Left, |s| s.side(cx))
    }

    pub fn sidebar_render_state(&self, cx: &App) -> SidebarRenderState {
        SidebarRenderState {
            open: self.sidebar_open() && self.sidebar_enabled(cx),
            side: self.sidebar_side(cx),
        }
    }

    /// A window whose first member is `workspace`.
    pub fn new(workspace: Entity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::with_first_workspace(workspace, Role::Member, window, cx);
        let key = this.workspace().read(cx).project_group_key(cx);
        this.ensure_project_group_state(key);
        this
    }

    /// A window that shows `stand_in` until its first member is shown, such as
    /// one that hosts a connection dialog while its project connects.
    pub fn with_stand_in(
        stand_in: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_first_workspace(stand_in, Role::StandIn, window, cx)
    }

    fn with_first_workspace(
        workspace: Entity<Workspace>,
        role: Role,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let release_subscription = cx.on_release(|this: &mut MultiWorkspace, _cx| {
            if let Some(task) = this._serialize_task.take() {
                task.detach();
            }
            for task in std::mem::take(&mut this.pending_removal_tasks) {
                task.detach();
            }
        });
        let settings_subscription =
            cx.observe_global_in::<settings::SettingsStore>(window, |this, window, cx| {
                if this.sidebar_open() && !this.sidebar_enabled(cx) {
                    this.close_sidebar(window, cx);
                }
            });
        Self::subscribe_to_workspace(&workspace, window, cx);
        let weak_self = cx.weak_entity();
        let active_workspace_id = Rc::new(Cell::new(workspace.entity_id()));
        workspace.update(cx, |workspace, cx| {
            workspace.set_multi_workspace(weak_self, active_workspace_id.clone(), cx);
        });
        Self {
            window_id: window.window_handle().window_id(),
            held: vec![HeldWorkspace {
                workspace,
                role,
                activated_at: Some(0),
            }],
            project_groups: Vec::new(),
            active_workspace_id,
            sidebar: None,
            sidebar_open: false,
            sidebar_overlay: None,
            pending_bindings_popup: None,
            pending_removal_tasks: Vec::new(),
            reconnects: HashMap::default(),
            _serialize_task: None,
            _subscriptions: vec![release_subscription, settings_subscription],
            previous_focus_handle: None,
        }
    }

    pub fn register_sidebar<T: Sidebar>(&mut self, sidebar: Entity<T>, cx: &mut Context<Self>) {
        self._subscriptions
            .push(cx.observe(&sidebar, |_this, _, cx| {
                cx.notify();
            }));
        self._subscriptions
            .push(cx.subscribe(&sidebar, |this, _, event, cx| match event {
                SidebarEvent::SerializeNeeded => {
                    this.serialize(cx);
                }
            }));
        self.sidebar = Some(Box::new(sidebar));
    }

    pub fn sidebar(&self) -> Option<&dyn SidebarHandle> {
        self.sidebar.as_deref()
    }

    pub fn set_sidebar_overlay(&mut self, overlay: Option<AnyView>, cx: &mut Context<Self>) {
        self.sidebar_overlay = overlay;
        cx.notify();
    }

    /// Shows the which-key popup for the pending key sequence. It is drawn above the modal layer
    /// instead of in it, so the chord can still complete in an open modal.
    pub fn set_pending_bindings_popup(&mut self, popup: Option<AnyView>, cx: &mut Context<Self>) {
        // Which-key clears the popup on every keystroke that leaves no pending input, and
        // observers of this entity, like the agent panel's terminal notification, react to notify.
        if popup.is_none() && self.pending_bindings_popup.is_none() {
            return;
        }
        self.pending_bindings_popup = popup;
        cx.notify();
    }

    pub fn pending_bindings_popup(&self) -> Option<&AnyView> {
        self.pending_bindings_popup.as_ref()
    }

    pub fn sidebar_open(&self) -> bool {
        self.sidebar_open
    }

    pub fn sidebar_has_notifications(&self, cx: &App) -> bool {
        self.sidebar
            .as_ref()
            .map_or(false, |s| s.has_notifications(cx))
    }

    pub fn is_threads_list_view_active(&self, cx: &App) -> bool {
        self.sidebar
            .as_ref()
            .map_or(false, |s| s.is_threads_list_view_active(cx))
    }

    pub fn sidebar_enabled(&self, cx: &App) -> bool {
        !DisableAiSettings::get_global(cx).disable_ai && AgentSettings::get_global(cx).enabled
    }

    pub fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sidebar_enabled(cx) {
            return;
        }

        if self.sidebar_open() {
            self.close_sidebar(window, cx);
        } else {
            self.previous_focus_handle = window.focused(cx);
            self.open_sidebar(cx);
            if let Some(sidebar) = &self.sidebar {
                sidebar.prepare_for_focus(window, cx);
                sidebar.focus(window, cx);
            }
        }
    }

    pub fn close_sidebar_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sidebar_enabled(cx) {
            return;
        }

        if self.sidebar_open() {
            self.close_sidebar(window, cx);
        }
    }

    pub fn focus_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sidebar_enabled(cx) {
            return;
        }

        if self.sidebar_open() {
            let sidebar_is_focused = self
                .sidebar
                .as_ref()
                .is_some_and(|s| s.focus_handle(cx).contains_focused(window, cx));

            if sidebar_is_focused {
                self.restore_previous_focus(false, window, cx);
            } else {
                self.previous_focus_handle = window.focused(cx);
                if let Some(sidebar) = &self.sidebar {
                    sidebar.prepare_for_focus(window, cx);
                    sidebar.focus(window, cx);
                }
            }
        } else {
            self.previous_focus_handle = window.focused(cx);
            self.open_sidebar(cx);
            if let Some(sidebar) = &self.sidebar {
                sidebar.prepare_for_focus(window, cx);
                sidebar.focus(window, cx);
            }
        }
    }

    pub fn open_sidebar(&mut self, cx: &mut Context<Self>) {
        let side = match self.sidebar_side(cx) {
            SidebarSide::Left => "left",
            SidebarSide::Right => "right",
        };
        telemetry::event!("Sidebar Toggled", action = "open", side = side);
        self.apply_open_sidebar(cx);
    }

    /// Restores the sidebar to open state from persisted session data without
    /// firing a telemetry event, since this is not a user-initiated action.
    pub(crate) fn restore_open_sidebar(&mut self, cx: &mut Context<Self>) {
        self.apply_open_sidebar(cx);
    }

    fn apply_open_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = true;
        let sidebar_focus_handle = self.sidebar.as_ref().map(|s| s.focus_handle(cx));
        for workspace in self.workspaces().cloned().collect::<Vec<_>>() {
            workspace.update(cx, |workspace, _cx| {
                workspace.set_sidebar_focus_handle(sidebar_focus_handle.clone());
            });
        }
        self.serialize(cx);
        cx.notify();
    }

    pub fn close_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let side = match self.sidebar_side(cx) {
            SidebarSide::Left => "left",
            SidebarSide::Right => "right",
        };
        telemetry::event!("Sidebar Toggled", action = "close", side = side);
        self.sidebar_open = false;
        for workspace in self.workspaces().cloned().collect::<Vec<_>>() {
            workspace.update(cx, |workspace, _cx| {
                workspace.set_sidebar_focus_handle(None);
            });
        }
        let sidebar_has_focus = self
            .sidebar
            .as_ref()
            .is_some_and(|s| s.focus_handle(cx).contains_focused(window, cx));
        if sidebar_has_focus {
            self.restore_previous_focus(true, window, cx);
        } else {
            self.previous_focus_handle.take();
        }
        self.serialize(cx);
        cx.notify();
    }

    fn restore_previous_focus(&mut self, clear: bool, window: &mut Window, cx: &mut Context<Self>) {
        let focus_handle = if clear {
            self.previous_focus_handle.take()
        } else {
            self.previous_focus_handle.clone()
        };

        match focus_handle.filter(|focus_handle| focus_handle.is_rendered(window)) {
            Some(previous_focus) => previous_focus.focus(window, cx),
            None => self.focus_active_workspace(window, cx),
        }
    }

    pub fn close_window(&mut self, _: &CloseWindow, window: &mut Window, cx: &mut Context<Self>) {
        let Some(window_handle) = window.window_handle().downcast::<Self>() else {
            log::error!("cannot close a window whose root is not a MultiWorkspace");
            return;
        };
        cx.spawn(async move |_, cx| {
            if !crate::prepare_window_to_close(window_handle, CloseIntent::CloseWindow, cx)
                .await
                .context("preparing the window to close")?
            {
                return anyhow::Ok(());
            }

            crate::flush_windows_serialization(&[window_handle], cx).await;

            window_handle
                .update(cx, |_, window, _cx| {
                    window.remove_window();
                })
                .context("removing the closed window")?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn subscribe_to_workspace(
        workspace: &Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let project = workspace.read(cx).project().clone();
        cx.subscribe_in(&project, window, {
            let workspace = workspace.downgrade();
            move |this, _project, event, _window, cx| match event {
                project::Event::WorktreePathsChanged { old_worktree_paths } => {
                    if let Some(workspace) = workspace.upgrade() {
                        let host = workspace
                            .read(cx)
                            .project()
                            .read(cx)
                            .remote_connection_options(cx)
                            .cloned();
                        let old_key =
                            ProjectGroupKey::from_worktree_paths(old_worktree_paths, host);
                        this.handle_project_group_key_change(
                            &workspace,
                            &old_key,
                            old_worktree_paths,
                            cx,
                        );
                    }
                }
                _ => {}
            }
        })
        .detach();

        cx.subscribe_in(workspace, window, |this, workspace, event, window, cx| {
            if let WorkspaceEvent::Activate = event {
                this.activate(workspace.clone(), None, window, cx);
            }
        })
        .detach();
    }

    fn handle_project_group_key_change(
        &mut self,
        workspace: &Entity<Workspace>,
        old_key: &ProjectGroupKey,
        old_worktree_paths: &WorktreePaths,
        cx: &mut Context<Self>,
    ) {
        if !self.is_member(workspace) {
            return;
        }

        let new_key = workspace.read(cx).project_group_key(cx);
        if new_key.path_list().paths().is_empty() {
            return;
        }

        // The Project already emitted WorktreePathsChanged which the
        // sidebar handles for thread migration.
        let project = workspace.read(cx).project().read(cx);
        let new_git_worktree_paths = project.git_worktree_paths(cx);
        let sidebar_retains_old_key = project.is_local()
            && self.sidebar.as_ref().is_some_and(|sidebar| {
                sidebar.retains_project_group(old_worktree_paths, &new_git_worktree_paths, cx)
            });
        self.rekey_project_group(old_key, &new_key, sidebar_retains_old_key, cx);
        self.serialize(cx);
        cx.notify();
    }

    fn held_index(&self, workspace: &Entity<Workspace>) -> Option<usize> {
        self.held
            .iter()
            .position(|held| held.workspace == *workspace)
    }

    pub fn is_member(&self, workspace: &Entity<Workspace>) -> bool {
        self.held
            .iter()
            .any(|held| held.role == Role::Member && held.workspace == *workspace)
    }

    /// The member workspaces, which paths can be opened in, the displayed one
    /// first.
    pub fn members(&self) -> impl Iterator<Item = &Entity<Workspace>> {
        let displayed = self.displayed_index();
        std::iter::once(&self.held[displayed])
            .chain(
                self.held
                    .iter()
                    .enumerate()
                    .filter(move |(index, _)| *index != displayed)
                    .map(|(_, held)| held),
            )
            .filter(|held| held.role == Role::Member)
            .map(|held| &held.workspace)
    }

    /// The window's navigation: each project group in its order, as its member
    /// workspaces or, with none open, as the group itself, then the members in
    /// no group.
    pub fn navigation(&self, cx: &App) -> Vec<WindowProject> {
        let members = self
            .held
            .iter()
            .filter(|held| held.role == Role::Member)
            .map(|held| {
                (
                    &held.workspace,
                    held.workspace.read(cx).project_group_key(cx),
                )
            })
            .collect::<Vec<_>>();
        let mut entries = Vec::with_capacity(members.len() + self.project_groups.len());
        for group in &self.project_groups {
            let entries_before_group = entries.len();
            entries.extend(
                members
                    .iter()
                    .filter(|(_, key)| *key == group.key)
                    .map(|(workspace, _)| WindowProject::Workspace((*workspace).clone())),
            );
            if entries.len() == entries_before_group {
                entries.push(WindowProject::Unopened(group.key.clone()));
            }
        }
        entries.extend(
            members
                .iter()
                .filter(|(_, key)| self.project_groups.iter().all(|group| group.key != *key))
                .map(|(workspace, _)| WindowProject::Workspace((*workspace).clone())),
        );
        entries
    }

    /// The navigation entry after the displayed workspace, or before it when
    /// not `forward`, wrapping around. The first entry when the displayed
    /// workspace is not listed, as a stand-in is not.
    pub fn navigation_neighbor(&self, forward: bool, cx: &App) -> Option<WindowProject> {
        let mut entries = self.navigation(cx);
        let count = entries.len();
        let displayed = WindowProject::Workspace(self.workspace().clone());
        let index = match entries.iter().position(|entry| *entry == displayed) {
            Some(position) if forward => (position + 1) % count,
            Some(position) => (position + count - 1) % count,
            None => 0,
        };
        (index < count).then(|| entries.swap_remove(index))
    }

    /// Whether these members can move to a new window: each is saved, which a
    /// collaboration guest's project never is, and the window keeps another
    /// project.
    pub fn can_move_to_new_window(&self, workspaces: &[Entity<Workspace>], cx: &App) -> bool {
        !workspaces.is_empty()
            && workspaces.iter().all(|workspace| {
                self.is_member(workspace) && workspace.read(cx).session_workspace(cx).is_some()
            })
            && self.navigation(cx).iter().any(|entry| match entry {
                WindowProject::Workspace(workspace) => !workspaces.contains(workspace),
                WindowProject::Unopened(_) => true,
            })
    }

    /// The displayed workspace is the most recently activated row.
    fn displayed_index(&self) -> usize {
        self.held
            .iter()
            .enumerate()
            .max_by_key(|(_, held)| held.activated_at)
            .expect("a window always holds at least one workspace")
            .0
    }

    /// Ensures a project group exists for `key`, creating one if needed.
    fn ensure_project_group_state(&mut self, key: ProjectGroupKey) {
        if key.path_list().paths().is_empty() {
            return;
        }

        if self.project_groups.iter().any(|group| group.key == key) {
            return;
        }

        self.project_groups.insert(
            0,
            ProjectGroupState {
                key,
                expanded: true,
            },
        );
    }

    /// Transitions a project group from `old_key` to `new_key`.
    ///
    /// On collision (both keys have groups), the active workspace's
    /// Re-keys a project group from `old_key` to `new_key`, handling
    /// collisions. When two groups collide, the active workspace's
    /// group always wins. Otherwise the old key's state is preserved
    /// — it represents the group the user or system just acted on.
    /// The losing group is removed, and the winner is re-keyed in
    /// place to preserve sidebar order.
    fn rekey_project_group(
        &mut self,
        old_key: &ProjectGroupKey,
        new_key: &ProjectGroupKey,
        sidebar_retains_old_key: bool,
        cx: &App,
    ) {
        if old_key == new_key {
            return;
        }

        if new_key.path_list().paths().is_empty() {
            return;
        }

        let old_key_exists = self.project_groups.iter().any(|g| g.key == *old_key);
        let new_key_exists = self.project_groups.iter().any(|g| g.key == *new_key);

        if !old_key_exists {
            self.ensure_project_group_state(new_key.clone());
            return;
        }

        // If another retained workspace still has the old key (e.g. a
        // linked worktree workspace), re-create the old group so it
        // remains reachable in the sidebar.
        let other_workspace_needs_old_key = self.held.iter().any(|held| {
            held.role == Role::Member && held.workspace.read(cx).project_group_key(cx) == *old_key
        });
        if sidebar_retains_old_key && !other_workspace_needs_old_key {
            let old_group = self
                .project_groups
                .iter()
                .enumerate()
                .find(|(_, group)| group.key == *old_key)
                .map(|(index, group)| (index, group.expanded));
            if !new_key_exists && let Some((old_index, expanded)) = old_group {
                self.project_groups.insert(
                    old_index,
                    ProjectGroupState {
                        key: new_key.clone(),
                        expanded,
                    },
                );
            }
            return;
        }

        if new_key_exists {
            let active_key = self.workspace().read(cx).project_group_key(cx);
            if active_key == *new_key {
                self.project_groups.retain(|g| g.key != *old_key);
            } else {
                self.project_groups.retain(|g| g.key != *new_key);
                if let Some(group) = self.project_groups.iter_mut().find(|g| g.key == *old_key) {
                    group.key = new_key.clone();
                }
            }
        } else {
            if let Some(group) = self.project_groups.iter_mut().find(|g| g.key == *old_key) {
                group.key = new_key.clone();
            }
        }

        if other_workspace_needs_old_key {
            self.ensure_project_group_state(old_key.clone());
        }
    }

    /// Makes the new `workspace` a member under the project group `group`.
    fn admit(
        &mut self,
        workspace: Entity<Workspace>,
        group: ProjectGroupKey,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.register_workspace(&workspace, window, cx);
        self.held.push(HeldWorkspace {
            workspace: workspace.clone(),
            role: Role::Member,
            activated_at: None,
        });
        self.ensure_project_group_state(group);
        cx.emit(MultiWorkspaceEvent::WorkspaceAdded(workspace));
    }

    fn register_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        Self::subscribe_to_workspace(workspace, window, cx);
        let weak_self = cx.weak_entity();
        let active_workspace_id = self.active_workspace_id.clone();
        workspace.update(cx, |workspace, cx| {
            workspace.set_multi_workspace(weak_self, active_workspace_id, cx);
        });

        let entity = cx.entity();
        cx.defer({
            let workspace = workspace.clone();
            move |cx| {
                entity.update(cx, |this, cx| {
                    this.sync_sidebar_to_workspace(&workspace, cx);
                })
            }
        });
    }

    pub fn project_group_key_for_workspace(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> ProjectGroupKey {
        workspace.read(cx).project_group_key(cx)
    }

    pub fn restore_project_groups(
        &mut self,
        groups: Vec<SerializedProjectGroupState>,
        _cx: &mut Context<Self>,
    ) {
        let mut restored: Vec<ProjectGroupState> = Vec::new();
        for SerializedProjectGroupState { key, expanded } in groups {
            if key.path_list().paths().is_empty() {
                continue;
            }
            if restored.iter().any(|group| group.key == key) {
                continue;
            }
            restored.push(ProjectGroupState { key, expanded });
        }
        for existing in std::mem::take(&mut self.project_groups) {
            if !restored.iter().any(|group| group.key == existing.key) {
                restored.push(existing);
            }
        }
        self.project_groups = restored;
    }

    pub fn replace_project_group(
        &mut self,
        old_key: &ProjectGroupKey,
        new_keys: Vec<ProjectGroupKey>,
        cx: &mut Context<Self>,
    ) {
        let Some(mut index) = self
            .project_groups
            .iter()
            .position(|group| group.key == *old_key)
        else {
            return;
        };
        let ProjectGroupState { expanded, .. } = self.project_groups.remove(index);
        for key in new_keys {
            if self.project_groups.iter().all(|group| group.key != key) {
                self.project_groups
                    .insert(index, ProjectGroupState { key, expanded });
                index += 1;
            }
        }
        self.serialize(cx);
        cx.notify();
    }

    pub fn project_group_keys(&self) -> Vec<ProjectGroupKey> {
        self.project_groups
            .iter()
            .map(|group| group.key.clone())
            .collect()
    }

    pub fn project_groups(&self, cx: &App) -> Vec<ProjectGroup> {
        self.project_groups
            .iter()
            .map(|group| ProjectGroup {
                key: group.key.clone(),
                workspaces: self
                    .workspaces_for_project_group(&group.key, cx)
                    .cloned()
                    .collect(),
                expanded: group.expanded,
            })
            .collect()
    }

    pub fn last_active_workspace_for_group(
        &self,
        key: &ProjectGroupKey,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        self.held
            .iter()
            .filter(|held| held.workspace.read(cx).project_group_key(cx) == *key)
            .filter_map(|held| Some((held.activated_at?, &held.workspace)))
            .max_by_key(|(activated_at, _)| *activated_at)
            .map(|(_, workspace)| workspace.clone())
    }

    pub fn group_state_by_key(&self, key: &ProjectGroupKey) -> Option<&ProjectGroupState> {
        self.project_groups.iter().find(|group| group.key == *key)
    }

    pub fn group_state_by_key_mut(
        &mut self,
        key: &ProjectGroupKey,
    ) -> Option<&mut ProjectGroupState> {
        self.project_groups
            .iter_mut()
            .find(|group| group.key == *key)
    }

    pub fn set_all_groups_expanded(&mut self, expanded: bool) {
        for group in &mut self.project_groups {
            group.expanded = expanded;
        }
    }

    pub fn move_project_group_up(&mut self, key: &ProjectGroupKey, cx: &mut Context<Self>) -> bool {
        let Some(index) = self
            .project_groups
            .iter()
            .position(|group| group.key == *key)
        else {
            return false;
        };
        if index == 0 {
            return false;
        }
        self.project_groups.swap(index - 1, index);
        cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
        self.serialize(cx);
        cx.notify();
        true
    }

    pub fn move_project_group_down(
        &mut self,
        key: &ProjectGroupKey,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self
            .project_groups
            .iter()
            .position(|group| group.key == *key)
        else {
            return false;
        };
        if index + 1 >= self.project_groups.len() {
            return false;
        }
        self.project_groups.swap(index, index + 1);
        cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
        self.serialize(cx);
        cx.notify();
        true
    }

    pub fn workspaces_for_project_group<'a>(
        &'a self,
        key: &'a ProjectGroupKey,
        cx: &'a App,
    ) -> impl Iterator<Item = &'a Entity<Workspace>> {
        self.held
            .iter()
            .filter(|held| held.role == Role::Member)
            .map(|held| &held.workspace)
            .filter(move |workspace| workspace.read(cx).project_group_key(cx) == *key)
    }

    pub fn remove_project_group(
        &mut self,
        group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>> {
        let workspaces = self
            .workspaces_for_project_group(group_key, cx)
            .cloned()
            .collect::<Vec<_>>();
        if workspaces.is_empty() {
            let previous_group_count = self.project_groups.len();
            self.project_groups.retain(|group| group.key != *group_key);
            if self.project_groups.len() != previous_group_count {
                cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
                self.serialize(cx);
                cx.notify();
                return Task::ready(Ok(true));
            }
            return Task::ready(Ok(false));
        }

        self.remove(workspaces, RemovalIntent::CloseProject, window, cx)
    }

    /// Returns the nearest retained workspace outside the project group at
    /// `group_index`.
    ///
    /// Searches project groups by increasing distance, preferring the following
    /// group over the preceding group at equal distances. Within each group,
    /// prefers its last active workspace before falling back to any retained
    /// workspace. Workspaces in `excluded_workspaces` are ignored by both
    /// lookups.
    ///
    /// The `group_index` must identify a project group that is still present in
    /// [`Self::project_groups`].
    /// The keys of the other project groups, nearest first, preferring the
    /// following group over the preceding group at equal distances. Without an
    /// index, every group key in display order.
    fn neighbor_group_keys(&self, group_index: Option<usize>) -> Vec<ProjectGroupKey> {
        let Some(index) = group_index else {
            return self
                .project_groups
                .iter()
                .map(|group| group.key.clone())
                .collect();
        };

        (1..self.project_groups.len())
            .flat_map(|distance| [index.checked_add(distance), index.checked_sub(distance)])
            .flatten()
            .filter_map(|index| self.project_groups.get(index))
            .map(|group| group.key.clone())
            .collect()
    }

    #[cfg(test)]
    pub(super) fn nearest_retained_workspace(
        &self,
        group_index: usize,
        excluded_workspaces: &[Entity<Workspace>],
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        self.neighbor_group_keys(Some(group_index))
            .into_iter()
            .find_map(|key| self.live_member_for_group(&key, excluded_workspaces, cx))
    }

    /// Takes members out of the window to reopen in a new one, and returns
    /// what reopens each, the most recently shown first: nothing when the user
    /// cancels closing them. Going through the database leaves no pending task
    /// of theirs pointing at this window.
    pub fn take_for_new_window(
        &mut self,
        workspaces: Vec<Entity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<SessionWorkspace>>> {
        if !self.can_move_to_new_window(&workspaces, cx) {
            return Task::ready(Err(anyhow::anyhow!(
                "these projects cannot move to a new window"
            )));
        }

        let mut held = self
            .held
            .iter()
            .filter(|held| workspaces.contains(&held.workspace))
            .collect::<Vec<_>>();
        held.sort_by_key(|held| std::cmp::Reverse(held.activated_at));
        let saved = held
            .iter()
            .filter_map(|held| held.workspace.read(cx).session_workspace(cx))
            .collect::<Vec<_>>();
        let serialization_tasks = workspaces
            .iter()
            .map(|workspace| {
                workspace.update(cx, |workspace, cx| {
                    workspace.flush_serialization(window, cx)
                })
            })
            .collect::<Vec<_>>();
        let removal = self.remove(workspaces, RemovalIntent::CloseProject, window, cx);

        cx.spawn(async move |_, _| {
            futures::future::join_all(serialization_tasks).await;
            Ok(if removal.await? { saved } else { Vec::new() })
        })
    }

    /// Finds an existing workspace whose root paths and host exactly match,
    /// preferring a connected one.
    pub fn workspace_for_paths(
        &self,
        path_list: &PathList,
        host: Option<&RemoteConnectionOptions>,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        self.members()
            .filter(|workspace| {
                let workspace = workspace.read(cx);
                workspace.project().read(cx).remote_connection_options(cx) == host
                    && PathList::new(&workspace.root_paths(cx)) == *path_list
            })
            .min_by_key(|workspace| workspace.read(cx).project().read(cx).is_disconnected(cx))
            .cloned()
    }

    /// Finds an existing workspace whose paths match, or creates a new one.
    ///
    /// For local projects (`host` is `None`), this delegates to
    /// [`Self::find_or_create_local_workspace`]. For remote projects, it
    /// tries an exact path match and, if no existing workspace is found,
    /// calls `connect_remote` to establish a connection and creates a new
    /// remote workspace.
    ///
    /// The `connect_remote` closure is responsible for any user-facing
    /// connection UI (e.g. password prompts). It receives the connection
    /// options and should return a [`Task`] that resolves to the
    /// [`RemoteClient`] session, or `None` if the connection was
    /// cancelled.
    pub fn find_or_create_workspace(
        &mut self,
        paths: PathList,
        host: Option<RemoteConnectionOptions>,
        provisional_project_group_key: Option<ProjectGroupKey>,
        connect_remote: impl FnOnce(
            RemoteConnectionOptions,
            &mut Window,
            &mut Context<Self>,
        ) -> Task<Result<Option<Entity<remote::RemoteClient>>>>
        + 'static,
        init: Option<Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + Send>>,
        open_mode: OpenMode,
        source_workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        // A collaboration guest's project names no host, though its paths are on one.
        if let Some(workspace) = self
            .workspace_for_paths(&paths, host.as_ref(), cx)
            .filter(|workspace| workspace.read(cx).identity(cx).is_some())
        {
            self.show_and_reconnect(workspace.clone(), source_workspace, window, cx);
            if !workspace.read(cx).needs_reconnect(cx) {
                return Task::ready(Ok(workspace));
            }
            // The reconnect is registered when this update's events are handled.
            return cx.spawn(async move |this, cx| {
                let pending_reconnect =
                    this.read_with(cx, |this, _| this.pending_reconnect(&workspace))?;
                match pending_reconnect {
                    Some(reconnect) => Ok(reconnect.await?),
                    None => Ok(workspace),
                }
            });
        }

        let Some(connection_options) = host else {
            return self.find_or_create_local_workspace(
                paths,
                provisional_project_group_key,
                init,
                open_mode,
                source_workspace,
                window,
                cx,
            );
        };

        let app_state = self.workspace().read(cx).app_state().clone();
        let window_handle = window.window_handle().downcast::<MultiWorkspace>();
        let connect_task = connect_remote(connection_options.clone(), window, cx);
        let paths_vec = paths.ordered_paths().cloned().collect::<Vec<_>>();

        cx.spawn(async move |_this, cx| {
            let session = connect_task
                .await?
                .ok_or_else(|| anyhow::anyhow!("Remote connection was cancelled"))?;

            let new_project = cx.update(|cx| {
                Project::remote(
                    session,
                    app_state.client.clone(),
                    app_state.managed_resources.clone(),
                    app_state.user_store.clone(),
                    app_state.languages.clone(),
                    app_state.fs.clone(),
                    true,
                    cx,
                )
            });

            let effective_paths_vec =
                if let Some(project_group) = provisional_project_group_key.as_ref() {
                    let resolve_tasks = cx.update(|cx| {
                        let project = new_project.read(cx);
                        paths_vec
                            .iter()
                            .map(|path| project.resolve_abs_path(&path.to_string_lossy(), cx))
                            .collect::<Vec<_>>()
                    });
                    let resolved = futures::future::join_all(resolve_tasks).await;
                    // `resolve_abs_path` returns `None` for both "definitely
                    // absent" and transport errors (it swallows the error via
                    // `log_err`). This is a weaker guarantee than the local
                    // `Ok(None)` check, but it matches how the rest of the
                    // codebase consumes this API.
                    let all_paths_missing =
                        !paths_vec.is_empty() && resolved.iter().all(|resolved| resolved.is_none());

                    if all_paths_missing {
                        project_group.path_list().ordered_paths().cloned().collect()
                    } else {
                        paths_vec
                    }
                } else {
                    paths_vec
                };

            let window_handle =
                window_handle.ok_or_else(|| anyhow::anyhow!("Window is not a MultiWorkspace"))?;

            let placement = match (provisional_project_group_key, open_mode) {
                (Some(key), _) => Placement::Provisional(key),
                (None, OpenMode::Add) => Placement::Background,
                (None, OpenMode::Activate | OpenMode::NewWindow) => Placement::Activate {
                    source: source_workspace,
                },
            };
            let (workspace, _items) = open_remote_project_with_existing_connection(
                connection_options,
                new_project,
                effective_paths_vec,
                app_state,
                window_handle,
                placement,
                cx,
            )
            .await?;
            Ok(workspace)
        })
    }

    pub fn workspaces_on_host<'a>(
        &'a self,
        host: &'a SerializedWorkspaceLocation,
        cx: &'a App,
    ) -> impl Iterator<Item = &'a Entity<Workspace>> {
        self.members().filter(move |workspace| {
            project_identity::is_at(workspace.read(cx).project().read(cx), host, cx)
        })
    }

    /// The connected member that is this project: the most recently shown
    /// one when a folder edit left several.
    pub fn find(&self, identity: &ProjectIdentity, cx: &App) -> Option<Entity<Workspace>> {
        self.held
            .iter()
            .filter(|held| held.role == Role::Member)
            .filter(|held| {
                let workspace = held.workspace.read(cx);
                !workspace.project().read(cx).is_disconnected(cx)
                    && workspace
                        .identity(cx)
                        .is_some_and(|other| other.same_project(identity))
            })
            .max_by_key(|held| held.activated_at)
            .map(|held| held.workspace.clone())
    }

    /// Finds an existing workspace in this multi-workspace whose paths match,
    /// or creates a new one (deserializing its saved state from the database).
    /// Never searches other windows or matches workspaces with a superset of
    /// the requested paths.
    pub fn find_or_create_local_workspace(
        &mut self,
        path_list: PathList,
        project_group: Option<ProjectGroupKey>,
        init: Option<Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + Send>>,
        open_mode: OpenMode,
        source_workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        let app_state = self.workspace().read(cx).app_state().clone();
        let requesting_window = window.window_handle().downcast::<MultiWorkspace>();
        let fs = app_state.fs.clone();

        cx.spawn(async move |_this, cx| {
            let effective_path_list = if let Some(project_group) = project_group {
                let paths = path_list.paths();
                let metadata_tasks: Vec<_> = paths
                    .iter()
                    .map(|path| fs.metadata(path.as_path()))
                    .collect();
                let metadata_results = futures::future::join_all(metadata_tasks).await;
                // Only fall back when every path is definitely absent; real
                // filesystem errors should not be treated as "missing".
                let all_paths_missing = !paths.is_empty()
                    && metadata_results
                        .into_iter()
                        // Ok(None) means the path is definitely absent
                        .all(|result| matches!(result, Ok(None)));

                if all_paths_missing {
                    project_group.path_list().clone()
                } else {
                    path_list
                }
            } else {
                path_list
            };

            // In their order, as a folder inside another is a root only before it.
            let paths = effective_path_list
                .ordered_paths()
                .cloned()
                .collect::<Vec<_>>();
            let plan = local_root_plan(app_state.fs.clone(), &paths, cx).await;
            let identity = ProjectIdentity::planned(&plan, SerializedWorkspaceLocation::Local);
            if let Some(requesting_window) = requesting_window
                && let Some(workspace) = requesting_window
                    .update(cx, |multi_workspace, window, cx| {
                        multi_workspace.find(&identity, cx).inspect(|workspace| {
                            multi_workspace.activate(
                                workspace.clone(),
                                source_workspace.clone(),
                                window,
                                cx,
                            );
                        })
                    })
                    .ok()
                    .flatten()
            {
                return Ok(workspace);
            }

            let result = cx
                .update(|cx| {
                    Workspace::new_local_planned(
                        Task::ready(plan),
                        app_state,
                        requesting_window,
                        None,
                        init,
                        open_mode,
                        cx,
                    )
                })
                .await?;
            Ok(result.workspace)
        })
    }

    pub fn workspace(&self) -> &Entity<Workspace> {
        &self.held[self.displayed_index()].workspace
    }

    pub fn workspaces(&self) -> impl Iterator<Item = &Entity<Workspace>> {
        self.held.iter().map(|held| &held.workspace)
    }

    /// Places a new workspace in this window, the one way a workspace joins
    /// it. When a connected member is the same project, that member is shown
    /// per `placement` and the candidate is left out, so no open adds a
    /// project twice; checking and inserting in this one update keeps
    /// concurrent opens from both inserting.
    #[track_caller]
    pub fn place(
        &mut self,
        workspace: Entity<Workspace>,
        placement: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Placed {
        assert!(
            self.held_index(&workspace).is_none(),
            "a workspace is placed once: a member is shown"
        );
        let existing = workspace
            .read(cx)
            .identity(cx)
            .and_then(|identity| self.find(&identity, cx));
        if let Some(existing) = existing {
            match placement {
                Placement::Activate { source } => {
                    self.activate(existing.clone(), source, window, cx)
                }
                Placement::Provisional(_) => self.activate(existing.clone(), None, window, cx),
                Placement::Background => {}
            }
            return Placed::Existing(existing);
        }

        // `None` when the workspace is not shown.
        let (key, shown_from) = match placement {
            Placement::Activate { source } => {
                (workspace.read(cx).project_group_key(cx), Some(source))
            }
            Placement::Background => (workspace.read(cx).project_group_key(cx), None),
            Placement::Provisional(key) => (key, Some(None)),
        };
        self.admit(workspace.clone(), key, window, cx);
        telemetry::event!("Workspace Added", workspace_count = self.members().count());
        match shown_from {
            Some(source) => self.activate(workspace.clone(), source, window, cx),
            None => cx.notify(),
        }
        Placed::Inserted(workspace)
    }

    /// Places a new workspace in the background.
    #[track_caller]
    pub fn add(
        &mut self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Placed {
        self.place(workspace, Placement::Background, window, cx)
    }

    /// Places `new` for a disconnected member that it reopens. Once inserted,
    /// `new` follows `old` in the window's order and is shown per `placement`,
    /// or in any case when `old` was; `old` gives up its saved state, as a
    /// saved state has one owner that nothing older stores over, and leaves
    /// unless it holds unsaved edits, which may be stored nowhere else.
    pub fn replace(
        &mut self,
        old: &Entity<Workspace>,
        new: Entity<Workspace>,
        placement: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Placed {
        assert!(self.is_member(old), "only a member is replaced");
        assert!(
            old.read(cx).project().read(cx).is_disconnected(cx),
            "only a disconnected member is replaced"
        );
        let placement = match placement {
            Placement::Background if old == self.workspace() => {
                Placement::Activate { source: None }
            }
            placement => placement,
        };
        let placed = self.place(new, placement, window, cx);
        let Placed::Inserted(new) = &placed else {
            return placed;
        };
        old.update(cx, |old, _| old.take_saved_state());
        if let Some(old_index) = self.held_index(old)
            && let Some(new_index) = self.held_index(new)
        {
            debug_assert!(new_index > old_index, "a placed workspace comes last");
            let held = self.held.remove(new_index);
            self.held.insert(old_index + 1, held);
        }
        let has_unsaved_edits = old
            .read(cx)
            .project()
            .read(cx)
            .buffer_store()
            .read(cx)
            .buffers()
            .any(|buffer| buffer.read(cx).has_unsaved_edits());
        if !has_unsaved_edits && old != self.workspace() {
            self.detach_workspace(old, cx);
        }
        cx.notify();
        placed
    }

    /// Shows a member; the previously shown one stays open in this window. A
    /// workspace that was closed since its caller held it stays closed, and a
    /// new one joins through [`Self::place`].
    pub fn activate(
        &mut self,
        workspace: Entity<Workspace>,
        source_workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace() == &workspace {
            self.focus_active_workspace(window, cx);
            return;
        }
        let Some(displayed) = self
            .held_index(&workspace)
            .filter(|index| self.held[*index].role == Role::Member)
        else {
            return;
        };

        // Publish the new active workspace before anyone reads the shared cell
        // to decide who owns the window chrome.
        self.active_workspace_id.set(workspace.entity_id());

        let stamp = self
            .held
            .iter()
            .filter_map(|held| held.activated_at)
            .max()
            .map_or(0, |max| max + 1);
        self.held[displayed].activated_at = Some(stamp);
        let stand_in = self.held.iter().find(|held| held.role == Role::StandIn);
        if let Some(stand_in) = stand_in.map(|held| held.workspace.clone()) {
            self.detach_workspace(&stand_in, cx);
        }

        // The platform window is shared across all workspaces in this window.
        // The previously-active workspace left the title and edited indicator
        // reflecting its own state, so re-apply them from the newly-active
        // workspace (which is now the chrome owner per `owns_window_chrome`).
        workspace.update(cx, |workspace, cx| {
            workspace.refresh_window_state(window, cx);
        });

        cx.emit(MultiWorkspaceEvent::ActiveWorkspaceChanged { source_workspace });
        self.request_reconnect(&workspace, cx);
        self.serialize(cx);
        self.focus_active_workspace(window, cx);
        cx.notify();
    }

    /// Asks for `member` to reconnect if it is the shown member and lost its remote
    /// connection. Showing such a member asks on its own.
    pub fn request_reconnect(&mut self, member: &Entity<Workspace>, cx: &mut Context<Self>) {
        if self.workspace() == member && member.read(cx).needs_reconnect(cx) {
            cx.emit(MultiWorkspaceEvent::ReconnectRequested(member.clone()));
        }
    }

    /// Shows `member` and, if it lost its connection, asks for a reconnect also when
    /// it was shown already.
    pub fn show_and_reconnect(
        &mut self,
        member: Entity<Workspace>,
        source_workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *self.workspace() == member {
            self.focus_active_workspace(window, cx);
            self.request_reconnect(&member, cx);
        } else {
            self.activate(member, source_workspace, window, cx);
        }
    }

    /// The reconnect running for `member`, for an open that waits on it.
    pub fn pending_reconnect(&self, member: &Entity<Workspace>) -> Option<ReconnectTask> {
        self.reconnects.get(&member.entity_id()).cloned()
    }

    /// Reopens the project of `member` on a new connection and puts the resulting
    /// workspace in its place, or joins the reconnect already running for it. On
    /// failure the member stays as it was. A member that needs no reconnect is
    /// its own result.
    pub fn reconnect(
        &mut self,
        member: &Entity<Workspace>,
        connect: ConnectRemote,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ReconnectTask {
        if let Some(reconnect) = self.pending_reconnect(member) {
            return reconnect;
        }
        if !self.is_member(member) {
            return Task::ready(Err(ReconnectError::MemberRemoved)).shared();
        }
        let workspace = member.read(cx);
        let connection_options = workspace
            .project()
            .read(cx)
            .remote_connection_options(cx)
            .cloned();
        let Some(connection_options) = connection_options.filter(|_| workspace.needs_reconnect(cx))
        else {
            return Task::ready(Ok(member.clone())).shared();
        };
        let roots = workspace
            .root_paths(cx)
            .iter()
            .map(|root| root.to_path_buf())
            .collect::<Vec<_>>();
        let app_state = workspace.app_state().clone();

        let connect_task = connect(connection_options, window, cx);
        let member_id = member.entity_id();
        let reconnect = cx
            .spawn_in(window, {
                let old = member.clone();
                async move |this, cx| {
                    let result =
                        reconnect_member(this.clone(), old, connect_task, roots, app_state, cx)
                            .await;
                    this.update(cx, |this, _| this.reconnects.remove(&member_id))
                        .ok();
                    result
                }
            })
            .shared();
        self.reconnects.insert(member_id, reconnect.clone());
        reconnect
    }

    /// Puts `new` in `old`'s row: its activation stamp and with it whether it is
    /// shown carry over.
    fn swap_member(
        &mut self,
        old: &Entity<Workspace>,
        new: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .held_index(old)
            .filter(|index| self.held[*index].role == Role::Member)
        else {
            return;
        };
        let shown = index == self.displayed_index();
        self.register_workspace(&new, window, cx);
        self.held[index].workspace = new.clone();
        self.ensure_project_group_state(new.read(cx).project_group_key(cx));
        cx.emit(MultiWorkspaceEvent::WorkspaceAdded(new.clone()));
        cx.emit(MultiWorkspaceEvent::WorkspaceReplaced {
            old: old.entity_id(),
            new: new.clone(),
        });
        cx.emit(MultiWorkspaceEvent::WorkspaceRemoved(old.entity_id()));
        old.update(cx, |old, _| old.leave_session());

        if shown {
            self.active_workspace_id.set(new.entity_id());
            new.update(cx, |workspace, cx| {
                workspace.refresh_window_state(window, cx)
            });
            cx.emit(MultiWorkspaceEvent::ActiveWorkspaceChanged {
                source_workspace: None,
            });
            self.focus_active_workspace(window, cx);
        }
        self.serialize(cx);
        cx.notify();
    }

    /// Detaches a workspace: clears session state, DB binding, cached
    /// group key, and emits `WorkspaceRemoved`. The DB row is preserved
    /// so the workspace still appears in the recent-projects list.
    fn detach_workspace(&mut self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        if let Some(index) = self.held_index(workspace) {
            assert_ne!(
                index,
                self.displayed_index(),
                "the displayed workspace must be re-pointed before it is detached"
            );
            self.held.remove(index);
        }
        cx.emit(MultiWorkspaceEvent::WorkspaceRemoved(workspace.entity_id()));
        workspace.update(cx, |workspace, _cx| workspace.leave_session());

        if let Some(workspace_id) = workspace.read(cx).database_id() {
            let db = WorkspaceDb::global(cx);
            self.pending_removal_tasks.retain(|task| !task.is_ready());
            self.pending_removal_tasks
                .push(cx.background_spawn(async move {
                    db.set_session_binding(workspace_id, None, None)
                        .await
                        .log_err();
                }));
        }
    }

    fn sync_sidebar_to_workspace(&self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        if self.sidebar_open() {
            let sidebar_focus_handle = self.sidebar.as_ref().map(|s| s.focus_handle(cx));
            workspace.update(cx, |workspace, _| {
                workspace.set_sidebar_focus_handle(sidebar_focus_handle);
            });
        }
    }

    pub fn serialize(&mut self, cx: &mut Context<Self>) {
        self._serialize_task = Some(cx.spawn(async move |this, cx| {
            let Ok(task) = this.update(cx, |this, cx| this.serialize_now(cx)) else {
                return;
            };
            task.await;
        }));
    }

    fn serialize_now(&mut self, cx: &mut Context<Self>) -> impl Future<Output = ()> + use<> {
        let state = MultiWorkspaceState {
            active_workspace_id: self.workspace().read(cx).database_id(),
            project_groups: self
                .project_groups
                .iter()
                .map(|group| {
                    crate::persistence::model::SerializedProjectGroup::from_group(
                        &group.key,
                        group.expanded,
                    )
                })
                .collect::<Vec<_>>(),
            sidebar_open: self.sidebar_open,
            sidebar_state: self.sidebar.as_ref().and_then(|s| s.serialized_state(cx)),
        };
        let window_id = self.window_id;
        let kvp = db::kvp::KeyValueStore::global(cx);
        async move {
            crate::persistence::write_multi_workspace_state(&kvp, window_id, state).await;
        }
    }

    /// Used by the quit handler to ensure pending DB writes
    /// complete before the process exits.
    pub fn flush_serialization(&mut self, cx: &mut Context<Self>) -> Task<()> {
        self._serialize_task.take();
        let serialization = self.serialize_now(cx);
        cx.spawn(async move |_, _| serialization.await)
    }

    pub fn flush_pending_serialization(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Task<()>> {
        let mut tasks = Vec::new();
        for workspace in self.workspaces() {
            tasks.push(workspace.update(cx, |workspace, cx| {
                workspace.flush_serialization(window, cx)
            }));
        }
        tasks.append(&mut self.take_pending_removal_tasks());
        tasks.push(self.flush_serialization(cx));
        tasks
    }

    pub fn focus_active_workspace(&self, window: &mut Window, cx: &mut App) {
        let focus_handle = self.workspace().read(cx).fallback_focus_handle(window, cx);
        window.focus(&focus_handle, cx);
    }

    pub fn panel<T: Panel>(&self, cx: &App) -> Option<Entity<T>> {
        self.workspace().read(cx).panel::<T>(cx)
    }

    pub fn active_modal<V: ManagedView + 'static>(&self, cx: &App) -> Option<Entity<V>> {
        self.workspace().read(cx).active_modal::<V>(cx)
    }

    pub fn add_panel<T: Panel>(
        &mut self,
        panel: Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace().update(cx, |workspace, cx| {
            workspace.add_panel(panel, window, cx);
        });
    }

    pub fn focus_panel<T: Panel>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<T>> {
        self.workspace()
            .update(cx, |workspace, cx| workspace.focus_panel::<T>(window, cx))
    }

    // used in a test
    pub fn toggle_modal<V: ModalView, B>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        build: B,
    ) where
        B: FnOnce(&mut Window, &mut gpui::Context<V>) -> V,
    {
        self.workspace().update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, build);
        });
    }

    pub fn toggle_dock(
        &mut self,
        dock_side: DockPosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace().update(cx, |workspace, cx| {
            workspace.toggle_dock(dock_side, window, cx);
        });
    }

    pub fn active_item_as<I: 'static>(&self, cx: &App) -> Option<Entity<I>> {
        self.workspace().read(cx).active_item_as::<I>(cx)
    }

    pub fn items_of_type<'a, T: Item>(
        &'a self,
        cx: &'a App,
    ) -> impl 'a + Iterator<Item = Entity<T>> {
        self.workspace().read(cx).items_of_type::<T>(cx)
    }

    pub fn database_id(&self, cx: &App) -> Option<WorkspaceId> {
        self.workspace().read(cx).database_id()
    }

    pub fn take_pending_removal_tasks(&mut self) -> Vec<Task<()>> {
        let tasks: Vec<Task<()>> = std::mem::take(&mut self.pending_removal_tasks)
            .into_iter()
            .filter(|task| !task.is_ready())
            .collect();
        tasks
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_expand_all_groups(&mut self) {
        self.set_all_groups_expanded(true);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn assert_project_group_key_integrity(&self, cx: &App) -> anyhow::Result<()> {
        let mut retained_ids: collections::HashSet<EntityId> = Default::default();
        for workspace in self.members() {
            anyhow::ensure!(
                retained_ids.insert(workspace.entity_id()),
                "workspace {:?} is retained more than once",
                workspace.entity_id(),
            );

            let live_key = workspace.read(cx).project_group_key(cx);
            anyhow::ensure!(
                self.project_groups
                    .iter()
                    .any(|group| group.key == live_key),
                "workspace {:?} has live key {:?} but no project-group metadata",
                workspace.entity_id(),
                live_key,
            );
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_random_database_id(&mut self, cx: &mut Context<Self>) {
        self.workspace().update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_new(project: Entity<Project>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace = cx.new(|cx| Workspace::test_new(project, window, cx));
        Self::new(workspace, window, cx)
    }

    /// Adds and shows a workspace for `project`, also when it is another
    /// member's project, as a folder edit can leave two members of one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_add_workspace(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Workspace> {
        let workspace = cx.new(|cx| Workspace::test_new(project, window, cx));
        let key = workspace.read(cx).project_group_key(cx);
        self.admit(workspace.clone(), key, window, cx);
        self.activate(workspace.clone(), None, window, cx);
        workspace
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_add_project_group(&mut self, group: ProjectGroup) {
        self.project_groups.push(ProjectGroupState {
            key: group.key,
            expanded: group.expanded,
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn create_test_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let app_state = self.workspace().read(cx).app_state().clone();
        let project = Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags::default(),
            cx,
        );
        let new_workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
        let new_workspace = self
            .place(
                new_workspace,
                Placement::Activate { source: None },
                window,
                cx,
            )
            .workspace()
            .clone();

        let weak_workspace = new_workspace.downgrade();
        let db = WorkspaceDb::global(cx);
        cx.spawn_in(window, async move |this, cx| {
            let workspace_id = db.next_id().await.unwrap();
            let workspace = weak_workspace.upgrade().unwrap();
            let task: Task<()> = this
                .update_in(cx, |this, window, cx| {
                    let session_id = workspace.read(cx).session_id();
                    let window_id = window.window_handle().window_id().as_u64();
                    workspace.update(cx, |workspace, _cx| {
                        workspace.set_database_id(workspace_id);
                    });
                    this.serialize(cx);
                    let db = db.clone();
                    cx.background_spawn(async move {
                        db.set_session_binding(workspace_id, session_id, Some(window_id))
                            .await
                            .log_err();
                    })
                })
                .unwrap();
            task.await
        })
    }

    /// Assigns random database IDs to all retained workspaces, flushes
    /// workspace serialization (SQLite) and multi-workspace state (KVP),
    /// and writes session bindings so the serialized data can be read
    /// back by `last_session_workspace_locations` +
    /// `read_serialized_multi_workspaces`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn flush_all_serialization(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Task<()>> {
        for workspace in self.workspaces() {
            workspace.update(cx, |ws, _cx| {
                if ws.database_id().is_none() {
                    ws.set_random_database_id();
                }
            });
        }

        let session_id = self.workspace().read(cx).session_id();
        let window_id_u64 = window.window_handle().window_id().as_u64();

        let mut tasks: Vec<Task<()>> = Vec::new();
        for workspace in self.workspaces() {
            tasks.push(workspace.update(cx, |ws, cx| ws.flush_serialization(window, cx)));
            if let Some(db_id) = workspace.read(cx).database_id() {
                let db = WorkspaceDb::global(cx);
                let session_id = session_id.clone();
                tasks.push(cx.background_spawn(async move {
                    db.set_session_binding(db_id, session_id, Some(window_id_u64))
                        .await
                        .log_err();
                }));
            }
        }
        tasks.push(self.flush_serialization(cx));
        tasks
    }

    /// The best replacement candidate within one project group: its most
    /// recently displayed member, else its first member, skipping
    /// `excluding` and disconnected projects.
    fn live_member_for_group(
        &self,
        key: &ProjectGroupKey,
        excluding: &[Entity<Workspace>],
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        let available = |workspace: &Entity<Workspace>| {
            !excluding.contains(workspace)
                && !workspace.read(cx).project().read(cx).is_disconnected(cx)
        };
        self.last_active_workspace_for_group(key, cx)
            .filter(&available)
            .or_else(|| {
                self.workspaces_for_project_group(key, cx)
                    .find(|workspace| available(workspace))
                    .cloned()
            })
    }

    /// Removes one or more workspaces from this multi-workspace.
    ///
    /// Every workspace is first asked for consent (save prompts); no state
    /// changes until all consent. The rows are then deleted and, when the
    /// displayed workspace was among them, a replacement is chosen from what
    /// remains: another workspace in the same project, then a workspace in the
    /// nearest neighboring project, then an empty workspace. When the intent is
    /// `KeepProject` and the project has no other workspace, its root worktrees
    /// are reopened afterwards; the same applies to the adjacent local project
    /// when nothing at all remains.
    ///
    /// Returns `true` if any workspaces were actually removed.
    pub fn remove(
        &mut self,
        workspaces: impl IntoIterator<Item = Entity<Workspace>>,
        intent: RemovalIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>> {
        let workspaces: Vec<_> = workspaces.into_iter().collect();

        if workspaces.is_empty() {
            return Task::ready(Ok(false));
        }

        let original_active = self.workspace().clone();
        let group_key = original_active.read(cx).project_group_key(cx);

        // Record the neighborhood of the project as the user sees it now:
        // callers like `remove_project_group` delete the project row itself
        // before the removal task runs.
        let group_index = self
            .project_groups
            .iter()
            .position(|group| group.key == group_key);
        let neighbor_keys = self.neighbor_group_keys(group_index);
        let adjacent_key = group_index.and_then(|index| {
            self.project_groups
                .get(index + 1)
                .or_else(|| {
                    index
                        .checked_sub(1)
                        .and_then(|previous| self.project_groups.get(previous))
                })
                .map(|group| group.key.clone())
        });

        cx.spawn_in(window, async move |this, cx| {
            // Consent phase: run the standard close lifecycle for every
            // workspace being removed. Prompts only; no state changes.
            for workspace in &workspaces {
                let should_continue = workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.prepare_to_close(CloseIntent::ReplaceWindow, window, cx)
                    })?
                    .await?;

                if !should_continue {
                    return Ok(false);
                }
            }

            // Edit phase: one synchronous update. Delete the rows, then pick
            // the replacement from the rows that actually remain.
            let (removed_any, reopen_key) = this.update_in(cx, |this, window, cx| {
                let mut removed_any = false;
                let displayed_workspace = this.workspace().clone();

                // wait for should_continue to be true before removing project groups
                if intent == RemovalIntent::CloseProject {
                    let workspace_to_delete_keys = workspaces
                        .iter()
                        .map(|workspace| workspace.read(cx).project_group_key(cx))
                        .collect::<Vec<_>>();
                    let retained_keys = this
                        .held
                        .iter()
                        .filter(|held| {
                            held.role == Role::Member && !workspaces.contains(&held.workspace)
                        })
                        .map(|held| held.workspace.read(cx).project_group_key(cx))
                        .collect::<Vec<_>>();

                    this.project_groups.retain(|group| {
                        !workspace_to_delete_keys.contains(&group.key)
                            || retained_keys.contains(&group.key)
                    });
                    cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
                }

                for workspace in &workspaces {
                    if *workspace == displayed_workspace {
                        continue;
                    }
                    if this.held_index(workspace).is_some() {
                        this.detach_workspace(workspace, cx);
                        removed_any = true;
                    }
                }

                let mut reopen_key = None;
                if workspaces.contains(&displayed_workspace) {
                    let doomed = std::slice::from_ref(&displayed_workspace);

                    let same_group = this
                        .held
                        .iter()
                        .filter(|held| {
                            held.role == Role::Member && held.workspace != displayed_workspace
                        })
                        .map(|held| held.workspace.clone())
                        .find(|workspace| workspace.read(cx).project_group_key(cx) == group_key);
                    if intent == RemovalIntent::KeepProject
                        && same_group.is_none()
                        && group_key.host().is_none()
                        && !group_key.path_list().is_empty()
                    {
                        reopen_key = Some(group_key.clone());
                    }

                    let replacement = same_group
                        .or_else(|| {
                            neighbor_keys
                                .iter()
                                .find_map(|key| this.live_member_for_group(key, doomed, cx))
                        })
                        .unwrap_or_else(|| {
                            if reopen_key.is_none() {
                                reopen_key = adjacent_key.clone().filter(|key| {
                                    key.host().is_none() && !key.path_list().is_empty()
                                });
                            }
                            let app_state = displayed_workspace.read(cx).app_state().clone();
                            let project = Project::local(
                                app_state.client.clone(),
                                app_state.managed_resources.clone(),
                                app_state.user_store.clone(),
                                app_state.languages.clone(),
                                app_state.fs.clone(),
                                None,
                                project::LocalProjectFlags::default(),
                                cx,
                            );
                            let workspace =
                                cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
                            this.add(workspace, window, cx).workspace().clone()
                        });

                    this.activate(replacement, None, window, cx);
                    this.detach_workspace(&displayed_workspace, cx);
                    removed_any = true;
                } else if *this.workspace() != original_active
                    && !workspaces.contains(&original_active)
                {
                    // Prompting switched the display away from where the user
                    // was; go back.
                    this.activate(original_active.clone(), None, window, cx);
                }

                if removed_any {
                    this.serialize(cx);
                    cx.notify();
                }

                (removed_any, reopen_key)
            })?;

            if let Some(key) = reopen_key {
                this.update_in(cx, |this, window, cx| {
                    this.find_or_create_local_workspace(
                        key.path_list().clone(),
                        Some(key),
                        None,
                        OpenMode::Activate,
                        None,
                        window,
                        cx,
                    )
                })?
                .await?;
            }

            Ok(removed_any)
        })
    }

    pub fn open_project(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        let empty_workspace = if self
            .workspace()
            .read(cx)
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .is_none()
        {
            Some(self.workspace().clone())
        } else {
            None
        };

        let app_state = self.workspace().read(cx).app_state().clone();
        let requesting_window = window.window_handle().downcast::<MultiWorkspace>();

        cx.spawn_in(window, async move |this, cx| {
            if let Some(empty_workspace) = empty_workspace.as_ref() {
                let should_continue = empty_workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.prepare_to_close(CloseIntent::ReplaceWindow, window, cx)
                    })?
                    .await?;
                if !should_continue {
                    return Ok(empty_workspace.clone());
                }
            }

            let new_workspace = cx
                .update(|_, cx| {
                    open_paths(
                        &paths,
                        app_state,
                        OpenOptions {
                            workspace_matching: WorkspaceMatching::None,
                            requesting_window,
                            ..OpenOptions::default()
                        },
                        cx,
                    )
                })?
                .await?
                .workspace;

            if let Some(empty_workspace) = empty_workspace
                && empty_workspace != new_workspace
            {
                this.update(cx, |this, cx| {
                    if this.is_member(&empty_workspace) {
                        this.detach_workspace(&empty_workspace, cx);
                    }
                })?;
            }

            Ok(new_workspace)
        })
    }
}

impl Render for MultiWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sidebar_enabled = self.sidebar_enabled(cx);
        let sidebar_side = self.sidebar_side(cx);
        let sidebar_on_right = sidebar_side == SidebarSide::Right;

        let sidebar: Option<AnyElement> = if sidebar_enabled && self.sidebar_open() {
            self.sidebar.as_ref().map(|sidebar_handle| {
                let weak = cx.weak_entity();

                let sidebar_width = sidebar_handle.width(cx);
                let resize_handle = deferred(
                    div()
                        .id("sidebar-resize-handle")
                        .absolute()
                        .when(!sidebar_on_right, |el| {
                            el.right(-SIDEBAR_RESIZE_HANDLE_SIZE / 2.)
                        })
                        .when(sidebar_on_right, |el| {
                            el.left(-SIDEBAR_RESIZE_HANDLE_SIZE / 2.)
                        })
                        .top(px(0.))
                        .h_full()
                        .w(SIDEBAR_RESIZE_HANDLE_SIZE)
                        .cursor_col_resize()
                        .on_drag(DraggedSidebar, |dragged, _, _, cx| {
                            cx.stop_propagation();
                            cx.new(|_| dragged.clone())
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_up(MouseButton::Left, move |event, _, cx| {
                            if event.click_count == 2 {
                                weak.update(cx, |this, cx| {
                                    if let Some(sidebar) = this.sidebar.as_mut() {
                                        sidebar.set_width(None, cx);
                                    }
                                    this.serialize(cx);
                                })
                                .ok();
                                cx.stop_propagation();
                            } else {
                                weak.update(cx, |this, cx| {
                                    this.serialize(cx);
                                })
                                .ok();
                            }
                        })
                        .occlude(),
                );

                div()
                    .id("sidebar-container")
                    .relative()
                    .h_full()
                    .w(sidebar_width)
                    .flex_shrink_0()
                    .child(sidebar_handle.to_any())
                    .child(resize_handle)
                    .into_any_element()
            })
        } else {
            None
        };

        let (left_sidebar, right_sidebar) = if sidebar_on_right {
            (None, sidebar)
        } else {
            (sidebar, None)
        };

        let ui_font = theme_settings::setup_ui_font(window, cx);
        let text_color = cx.theme().colors().text;

        let workspace = self.workspace().clone();
        let workspace_key_context = workspace.update(cx, |workspace, cx| workspace.key_context(cx));
        let root = workspace.update(cx, |workspace, cx| workspace.actions(h_flex(), window, cx));
        let (has_title_bar, has_status_bar) = {
            let workspace = workspace.read(cx);
            (
                workspace.titlebar_item().is_some(),
                workspace.status_bar_visible(cx),
            )
        };
        let rounded_corners = Corners {
            top_left: has_title_bar || left_sidebar.is_some(),
            top_right: has_title_bar || right_sidebar.is_some(),
            bottom_right: has_status_bar || right_sidebar.is_some(),
            bottom_left: has_status_bar || left_sidebar.is_some(),
        };

        client_side_decorations_with_rounded_corners(
            root.key_context(workspace_key_context)
                .relative()
                .size_full()
                .font(ui_font)
                .text_color(text_color)
                .on_action(cx.listener(Self::close_window))
                .when(
                    self.can_move_to_new_window(std::slice::from_ref(&workspace), cx),
                    |this| {
                        this.on_action(cx.listener(
                            |this: &mut Self, _: &MoveProjectToNewWindow, _window, cx| {
                                cx.emit(MultiWorkspaceEvent::MoveToNewWindowRequested(
                                    this.workspace().clone(),
                                ));
                            },
                        ))
                    },
                )
                .on_action(
                    cx.listener(|this: &mut Self, _: &MoveProjectUp, _window, cx| {
                        let key = this.project_group_key_for_workspace(this.workspace(), cx);
                        this.move_project_group_up(&key, cx);
                    }),
                )
                .on_action(
                    cx.listener(|this: &mut Self, _: &MoveProjectDown, _window, cx| {
                        let key = this.project_group_key_for_workspace(this.workspace(), cx);
                        this.move_project_group_down(&key, cx);
                    }),
                )
                .when(self.sidebar_enabled(cx), |this| {
                    this.on_action(cx.listener(
                        |this: &mut Self, _: &ToggleWorkspaceSidebar, window, cx| {
                            this.toggle_sidebar(window, cx);
                        },
                    ))
                    .on_action(cx.listener(
                        |this: &mut Self, _: &CloseWorkspaceSidebar, window, cx| {
                            this.close_sidebar_action(window, cx);
                        },
                    ))
                    .on_action(cx.listener(
                        |this: &mut Self, _: &FocusWorkspaceSidebar, window, cx| {
                            this.focus_sidebar(window, cx);
                        },
                    ))
                    .on_action(cx.listener(
                        |this: &mut Self, action: &ToggleThreadSwitcher, window, cx| {
                            if let Some(sidebar) = &this.sidebar {
                                sidebar.toggle_thread_switcher(action.select_last, window, cx);
                            }
                        },
                    ))
                    .on_action(
                        cx.listener(|this: &mut Self, _: &ImportThreads, window, cx| {
                            if let Some(sidebar) = &this.sidebar {
                                sidebar.import_threads(window, cx);
                            }
                        }),
                    )
                    .on_action(cx.listener(|this: &mut Self, _: &NextThread, window, cx| {
                        if let Some(sidebar) = &this.sidebar {
                            sidebar.cycle_thread(true, window, cx);
                        }
                    }))
                    .on_action(cx.listener(
                        |this: &mut Self, _: &PreviousThread, window, cx| {
                            if let Some(sidebar) = &this.sidebar {
                                sidebar.cycle_thread(false, window, cx);
                            }
                        },
                    ))
                })
                .when(self.sidebar_open() && self.sidebar_enabled(cx), |this| {
                    this.on_drag_move(cx.listener(
                        move |this: &mut Self, e: &DragMoveEvent<DraggedSidebar>, window, cx| {
                            if let Some(sidebar) = &this.sidebar {
                                let new_width = if sidebar_on_right {
                                    window.viewport_size().width - e.event.position.x
                                } else {
                                    e.event.position.x
                                };
                                sidebar.set_width(Some(new_width), cx);
                            }
                        },
                    ))
                })
                .children(left_sidebar)
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .size_full()
                        .overflow_hidden()
                        .child(self.workspace().clone()),
                )
                .children(right_sidebar)
                .child(self.workspace().read(cx).modal_layer.clone())
                .children(self.sidebar_overlay.as_ref().map(|view| {
                    deferred(div().absolute().size_full().inset_0().occlude().child(
                        v_flex().h(px(0.0)).top_20().items_center().child(
                            h_flex().occlude().child(view.clone()).on_mouse_down(
                                MouseButton::Left,
                                |_, _, cx| {
                                    cx.stop_propagation();
                                },
                            ),
                        ),
                    ))
                    .with_priority(2)
                }))
                // Above the sidebar overlay, since a chord can be pending inside it too.
                .children(
                    self.pending_bindings_popup
                        .clone()
                        .map(|popup| deferred(popup).with_priority(3)),
                ),
            rounded_corners,
            window,
            cx,
        )
    }
}

async fn reconnect_member(
    this: WeakEntity<MultiWorkspace>,
    old: Entity<Workspace>,
    connect: Task<Result<Option<Entity<RemoteClient>>>>,
    roots: Vec<PathBuf>,
    app_state: Arc<AppState>,
    cx: &mut gpui::AsyncWindowContext,
) -> Result<Entity<Workspace>, ReconnectError> {
    let client = connect
        .await
        .map_err(|error| ReconnectError::Connect(Arc::new(error)))?
        .ok_or(ReconnectError::Cancelled)?;
    let project = cx
        .update(|_, cx| {
            Project::remote(
                client,
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                true,
                cx,
            )
        })
        .map_err(|_| ReconnectError::MemberRemoved)?;

    // Roots are opened in their original order, as a folder inside another root is
    // a root of its own only when it is opened first.
    let mut root_errors = Vec::new();
    for root in &roots {
        let open_root = cx
            .update(|_, cx| Workspace::project_path_for_path(project.clone(), root, true, cx))
            .map_err(|_| ReconnectError::MemberRemoved)?;
        if let Err(error) = open_root.await {
            root_errors.push(error);
        }
    }
    if root_errors.len() == roots.len()
        && let Some(error) = root_errors.pop()
    {
        return Err(ReconnectError::RootsMissing(Arc::new(error)));
    }

    let db = cx
        .update(|_, cx| WorkspaceDb::global(cx))
        .map_err(|_| ReconnectError::MemberRemoved)?;
    if old.read_with(cx, |old, _| old.database_id().is_some()) {
        let flush = cx
            .update(|window, cx| old.update(cx, |old, cx| old.flush_serialization(window, cx)))
            .map_err(|_| ReconnectError::MemberRemoved)?;
        flush.await;
    }
    // A member whose saved state a reopen elsewhere took over starts a new one.
    let fresh_id = if old.read_with(cx, |old, _| old.database_id().is_none()) {
        db.next_id().await.log_err()
    } else {
        None
    };

    let (new, saved_state_id) = this
        .update_in(cx, |this, window, cx| {
            if !this.is_member(&old) {
                return Err(ReconnectError::MemberRemoved);
            }
            let saved_state_id = old.update(cx, |old, _| old.take_saved_state());
            let new = cx.new(|cx| {
                let workspace = Workspace::new(
                    saved_state_id.or(fresh_id),
                    project.clone(),
                    app_state.clone(),
                    window,
                    cx,
                );
                workspace.update_history(cx);
                workspace
            });
            this.swap_member(&old, new.clone(), window, cx);
            Ok((new, saved_state_id))
        })
        .map_err(|_| ReconnectError::MemberRemoved)??;

    if let Some(saved_state_id) = saved_state_id {
        restore_toolchains(&project, saved_state_id, cx)
            .await
            .log_err();
        let serialized_workspace = cx
            .background_spawn({
                let db = db.clone();
                async move { db.workspace_for_id(saved_state_id) }
            })
            .await;
        if let Some(serialized_workspace) = serialized_workspace {
            let open_saved_items = cx.update(|window, cx| {
                new.update(cx, |workspace, cx| {
                    workspace.centered_layout = serialized_workspace.centered_layout;
                    open_items(
                        workspace,
                        Some(serialized_workspace),
                        Vec::new(),
                        window,
                        cx,
                    )
                })
            });
            if let Ok(open_saved_items) = open_saved_items {
                open_saved_items.await.log_err();
            }
        }
    }

    // After the saved items, so that their saved contents never land over the text.
    let unsaved_text = old.read_with(cx, |old, cx| old.unsaved_text(cx));
    if let Ok(restore_unsaved_text) = cx.update(|window, cx| {
        new.update(cx, |workspace, cx| {
            workspace.restore_unsaved_text(unsaved_text, window, cx)
        })
    }) {
        restore_unsaved_text.await;
    }
    new.update(cx, |workspace, cx| {
        workspace.show_project_path_errors(root_errors, cx)
    });
    Ok(new)
}
