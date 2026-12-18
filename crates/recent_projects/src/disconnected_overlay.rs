use gpui::{
    ClickEvent, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Task,
    WeakEntity,
};
use project::{Project, project_settings::ProjectSettings};
use remote::{ConnectionIdentifier, RemoteConnectionOptions};
use remote_connection::RemoteConnectionPrompt;
use settings::Settings;
use ui::{ElevationIndex, Modal, ModalFooter, ModalHeader, Section, prelude::*};
use workspace::{
    ConnectRemote, ModalView, MultiWorkspace, MultiWorkspaceEvent, ReconnectError, Workspace,
};

enum Host {
    CollabGuestProject,
    RemoteServerProject(RemoteConnectionOptions, bool),
}

impl Host {
    fn of(project: &Entity<Project>, server_not_running: bool, cx: &App) -> Self {
        match project.read(cx).remote_connection_options(cx) {
            Some(options) => Self::RemoteServerProject(options.clone(), server_not_running),
            None => Self::CollabGuestProject,
        }
    }
}

pub(crate) enum OverlayState {
    Disconnected,
    Connecting(Entity<RemoteConnectionPrompt>),
    Failed(SharedString),
}

/// The dialog of a workspace whose project lost its connection. A remote project
/// reconnects from it, and the connection prompt is shown in it.
pub struct DisconnectedOverlay {
    workspace: WeakEntity<Workspace>,
    host: Host,
    state: OverlayState,
    focus_handle: FocusHandle,
    finished: bool,
}

impl EventEmitter<DismissEvent> for DisconnectedOverlay {}
impl Focusable for DisconnectedOverlay {
    fn focus_handle(&self, _cx: &gpui::App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}
impl ModalView for DisconnectedOverlay {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) -> workspace::DismissDecision {
        workspace::DismissDecision::Dismiss(self.finished)
    }
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl DisconnectedOverlay {
    pub fn register(
        workspace: &mut Workspace,
        window: Option<&mut Window>,
        cx: &mut Context<Workspace>,
    ) {
        let Some(window) = window else {
            return;
        };
        cx.subscribe_in(
            workspace.project(),
            window,
            |workspace, project, event, window, cx| {
                let server_not_running = match event {
                    project::Event::DisconnectedFromHost => false,
                    project::Event::DisconnectedFromRemote { server_not_running } => {
                        *server_not_running
                    }
                    _ => return,
                };
                let host = Host::of(project, server_not_running, cx);
                let handle = cx.entity().downgrade();
                workspace.toggle_modal(window, cx, |_, cx| Self::new(handle, host, cx));
            },
        )
        .detach();
    }

    /// Reconnects the members of a window that ask for it.
    pub fn register_reconnects(
        _: &mut MultiWorkspace,
        window: Option<&mut Window>,
        cx: &mut Context<MultiWorkspace>,
    ) {
        let Some(window) = window else {
            return;
        };
        cx.subscribe_in(
            &cx.entity(),
            window,
            |multi_workspace, _, event, window, cx| {
                if let MultiWorkspaceEvent::ReconnectRequested(member) = event {
                    let connect = Self::connect_remote(member.downgrade());
                    Self::reconnect(multi_workspace, member, connect, window, cx);
                }
            },
        )
        .detach();
    }

    fn new(workspace: WeakEntity<Workspace>, host: Host, cx: &mut Context<Self>) -> Self {
        Self {
            workspace,
            host,
            state: OverlayState::Disconnected,
            focus_handle: cx.focus_handle(),
            finished: false,
        }
    }

    /// Reconnects `member` and shows in its dialog why it is still disconnected.
    pub(crate) fn reconnect(
        multi_workspace: &mut MultiWorkspace,
        member: &Entity<Workspace>,
        connect: ConnectRemote,
        window: &mut Window,
        cx: &mut Context<MultiWorkspace>,
    ) {
        let reconnect = multi_workspace.reconnect(member, connect, window, cx);
        let member = member.downgrade();
        cx.spawn_in(window, async move |_, cx| {
            let state = match reconnect.await {
                Ok(_) | Err(ReconnectError::MemberRemoved) => return,
                Err(ReconnectError::Cancelled) => OverlayState::Disconnected,
                Err(error) => OverlayState::Failed(error.to_string().into()),
            };
            member
                .update(cx, |member, cx| {
                    if let Some(overlay) = member.active_modal::<Self>(cx) {
                        overlay.update(cx, |overlay, cx| overlay.set_state(state, cx));
                    }
                })
                .ok();
        })
        .detach();
    }

    /// Connects for `member`: silently over a connection that is still up, or else
    /// with the connection prompt in the member's dialog.
    fn connect_remote(member: WeakEntity<Workspace>) -> ConnectRemote {
        Box::new(move |connection_options, window, cx| {
            if remote::has_active_connection(&connection_options, cx) {
                return remote_connection::connect_reusing_pool(connection_options, cx);
            }
            let Some(member) = member.upgrade() else {
                return Task::ready(Ok(None));
            };
            let Some(overlay) = Self::show(&member, window, cx) else {
                return Task::ready(Err(anyhow::anyhow!("Failed to open the connection dialog")));
            };
            let prompt = cx
                .new(|cx| RemoteConnectionPrompt::for_connection(&connection_options, window, cx));
            overlay.update(cx, |overlay, cx| {
                overlay.set_state(OverlayState::Connecting(prompt.clone()), cx)
            });
            remote_connection::connect(
                ConnectionIdentifier::setup(),
                connection_options,
                prompt,
                window,
                cx,
            )
        })
    }

    /// The dialog of `member`, opened again if it was closed.
    fn show(member: &Entity<Workspace>, window: &mut Window, cx: &mut App) -> Option<Entity<Self>> {
        if let Some(overlay) = member.read(cx).active_modal::<Self>(cx) {
            return Some(overlay);
        }
        let host = Host::of(member.read(cx).project(), false, cx);
        let handle = member.downgrade();
        member.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |_, cx| Self::new(handle, host, cx));
            workspace.active_modal::<Self>(cx)
        })
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> &OverlayState {
        &self.state
    }

    fn set_state(&mut self, state: OverlayState, cx: &mut Context<Self>) {
        self.state = state;
        cx.notify();
    }

    pub(crate) fn handle_reconnect(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(multi_workspace) = workspace
            .read(cx)
            .multi_workspace()
            .and_then(|multi_workspace| multi_workspace.upgrade())
        else {
            return;
        };
        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.request_reconnect(&workspace, cx);
        });
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if let OverlayState::Connecting(prompt) = &self.state {
            prompt.update(cx, |prompt, cx| prompt.confirm(window, cx));
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        // Dropping the prompt cancels the connection.
        if let OverlayState::Connecting(_) = self.state {
            self.set_state(OverlayState::Disconnected, cx);
            return;
        }
        self.finished = true;
        cx.emit(DismissEvent)
    }

    fn message(&self, cx: &App) -> String {
        match &self.host {
            Host::CollabGuestProject => {
                "Your connection to the remote project has been lost.".to_string()
            }
            Host::RemoteServerProject(options, server_not_running) => {
                let autosave = if ProjectSettings::get_global(cx)
                    .session
                    .restore_unsaved_buffers
                {
                    "\nUnsaved changes are stored locally."
                } else {
                    ""
                };
                let reason = if *server_not_running {
                    "process exiting unexpectedly"
                } else {
                    "not responding"
                };
                format!(
                    "Your connection to {} has been lost due to the server {reason}.{autosave}",
                    options.display_name(),
                )
            }
        }
    }
}

impl Render for DisconnectedOverlay {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let can_reconnect = matches!(self.host, Host::RemoteServerProject(..));
        let connecting = matches!(self.state, OverlayState::Connecting(_));
        let (headline, body, reconnect_label) = match &self.state {
            OverlayState::Disconnected => (
                "Disconnected",
                Label::new(self.message(cx)).into_any_element(),
                "Reconnect",
            ),
            OverlayState::Connecting(prompt) => {
                ("Reconnecting", prompt.clone().into_any_element(), "")
            }
            OverlayState::Failed(error) => (
                "Failed to Reconnect",
                Label::new(error.clone()).into_any_element(),
                "Retry",
            ),
        };

        div()
            .track_focus(&self.focus_handle(cx))
            .elevation_3(cx)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .occlude()
            .w(rems(24.))
            .max_h(rems(40.))
            .child(
                Modal::new("disconnected", None)
                    .header(
                        ModalHeader::new()
                            .show_dismiss_button(!connecting)
                            .child(Headline::new(headline).size(HeadlineSize::Small)),
                    )
                    .section(Section::new().child(body))
                    .footer(
                        ModalFooter::new().end_slot(
                            h_flex()
                                .gap_2()
                                .when(connecting, |el| {
                                    el.child(
                                        Button::new("cancel-reconnect", "Cancel")
                                            .style(ButtonStyle::Filled)
                                            .layer(ElevationIndex::ModalSurface)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.cancel(&menu::Cancel, window, cx)
                                            })),
                                    )
                                })
                                .when(!connecting, |el| {
                                    el.child(
                                        Button::new("close-window", "Close Window")
                                            .style(ButtonStyle::Filled)
                                            .layer(ElevationIndex::ModalSurface)
                                            .on_click(cx.listener(move |_, _, window, _| {
                                                window.remove_window();
                                            })),
                                    )
                                })
                                .when(can_reconnect && !connecting, |el| {
                                    el.child(
                                        Button::new("reconnect", reconnect_label)
                                            .style(ButtonStyle::Filled)
                                            .layer(ElevationIndex::ModalSurface)
                                            .start_icon(Icon::new(IconName::ArrowCircle))
                                            .on_click(cx.listener(Self::handle_reconnect)),
                                    )
                                }),
                        ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use workspace::AppState;

    #[gpui::test]
    async fn test_cancel_while_connecting_keeps_the_dialog(cx: &mut TestAppContext) {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
            app_state
        });
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let options = RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: 1 });
        workspace.update_in(cx, |workspace, window, cx| {
            let handle = cx.entity().downgrade();
            let host = Host::RemoteServerProject(options.clone(), false);
            workspace.toggle_modal(window, cx, |_, cx| {
                DisconnectedOverlay::new(handle, host, cx)
            });
        });
        let active_overlay = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.active_modal::<DisconnectedOverlay>(cx)
            })
        };
        let overlay = active_overlay(cx).unwrap();

        overlay.update_in(cx, |overlay, window, cx| {
            let prompt = cx.new(|cx| RemoteConnectionPrompt::for_connection(&options, window, cx));
            overlay.set_state(OverlayState::Connecting(prompt), cx);
            overlay.cancel(&menu::Cancel, window, cx);
            assert!(matches!(overlay.state, OverlayState::Disconnected));
        });
        cx.run_until_parked();
        assert_eq!(active_overlay(cx), Some(overlay.clone()));

        overlay.update_in(cx, |overlay, window, cx| {
            overlay.cancel(&menu::Cancel, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(active_overlay(cx), None);
    }
}
