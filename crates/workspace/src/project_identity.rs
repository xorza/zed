//! What makes two workspaces the same project.

use gpui::App;
use project::{Project, root_plan::RootPlan};
use remote::RemoteConnectionOptions;
use util::path_list::PathList;

use crate::persistence::model::SerializedWorkspaceLocation;

/// A project's machine and its visible worktree roots, as created.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectIdentity {
    pub location: SerializedWorkspaceLocation,
    pub roots: PathList,
}

impl ProjectIdentity {
    /// `None` for a collaboration guest's project, whose paths are on the
    /// host's machine although no remote connection leads there.
    pub fn of(project: &Project, cx: &App) -> Option<Self> {
        let location = if let Some(options) = project.remote_connection_options(cx) {
            SerializedWorkspaceLocation::Remote(options.clone())
        } else if project.is_local() {
            SerializedWorkspaceLocation::Local
        } else {
            return None;
        };
        let roots = project
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path())
            .collect::<Vec<_>>();
        Some(Self {
            location,
            roots: PathList::new(&roots),
        })
    }

    /// The project that opening the plan's paths on the location creates.
    pub fn planned(plan: &RootPlan, location: SerializedWorkspaceLocation) -> Self {
        Self {
            location,
            roots: PathList::new(plan.roots()),
        }
    }

    /// Whether both name one project: the same roots, in any order, on the same
    /// machine. A project without roots is never the same as another.
    pub fn same_project(&self, other: &Self) -> bool {
        !self.roots.is_empty()
            && self.roots == other.roots
            && same_location(&self.location, &other.location)
    }
}

/// Whether two locations name one machine as the same user. SSH arguments can
/// override the host and user, and a container runs as its remote user.
fn same_location(
    location: &SerializedWorkspaceLocation,
    other: &SerializedWorkspaceLocation,
) -> bool {
    match (location, other) {
        (SerializedWorkspaceLocation::Local, SerializedWorkspaceLocation::Local) => true,
        (
            SerializedWorkspaceLocation::Remote(options),
            SerializedWorkspaceLocation::Remote(other),
        ) => same_remote_host(options, other),
        _ => false,
    }
}

/// Whether the project is on the location's machine, as its user.
pub(crate) fn is_at(project: &Project, location: &SerializedWorkspaceLocation, cx: &App) -> bool {
    match location {
        SerializedWorkspaceLocation::Local => project.is_local(),
        SerializedWorkspaceLocation::Remote(options) => project
            .remote_connection_options(cx)
            .is_some_and(|connection| same_remote_host(connection, options)),
    }
}

fn same_remote_host(options: &RemoteConnectionOptions, other: &RemoteConnectionOptions) -> bool {
    if !matches_remote_location(options, other) {
        return false;
    }
    match (options, other) {
        (RemoteConnectionOptions::Ssh(options), RemoteConnectionOptions::Ssh(other)) => {
            // Normalize the args to make None == Some(vec![]) for comparison.
            options.args.as_deref().unwrap_or_default() == other.args.as_deref().unwrap_or_default()
        }
        (RemoteConnectionOptions::Docker(options), RemoteConnectionOptions::Docker(other)) => {
            options.remote_user == other.remote_user
        }
        _ => true,
    }
}

fn matches_remote_location(
    connection: &RemoteConnectionOptions,
    requested: &RemoteConnectionOptions,
) -> bool {
    match (connection, requested) {
        (RemoteConnectionOptions::Ssh(_), RemoteConnectionOptions::Ssh(_)) => {
            connection.identity() == requested.identity()
        }
        (RemoteConnectionOptions::Wsl(connection), RemoteConnectionOptions::Wsl(requested)) => {
            // The WSL username is not consistently populated in the workspace location, so ignore it for now.
            connection.distro_name == requested.distro_name
        }
        (
            RemoteConnectionOptions::Docker(connection),
            RemoteConnectionOptions::Docker(requested),
        ) => connection.container_id == requested.container_id,
        #[cfg(any(test, feature = "test-support"))]
        (RemoteConnectionOptions::Mock(connection), RemoteConnectionOptions::Mock(requested)) => {
            connection.id == requested.id
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use remote::{DockerConnectionOptions, SshConnectionOptions};

    #[test]
    fn test_same_project() {
        let ssh = |args: Option<Vec<String>>| {
            SerializedWorkspaceLocation::Remote(RemoteConnectionOptions::Ssh(
                SshConnectionOptions {
                    host: "example".into(),
                    username: Some("user".into()),
                    args,
                    ..SshConnectionOptions::default()
                },
            ))
        };
        let docker = |remote_user: &str| {
            SerializedWorkspaceLocation::Remote(RemoteConnectionOptions::Docker(
                DockerConnectionOptions {
                    name: "box".into(),
                    container_id: "1".into(),
                    remote_user: remote_user.into(),
                    ..DockerConnectionOptions::default()
                },
            ))
        };
        let identity = |location: &SerializedWorkspaceLocation, roots: &[&str]| ProjectIdentity {
            location: location.clone(),
            roots: PathList::new(roots),
        };
        let local = SerializedWorkspaceLocation::Local;
        let ab = ["/a", "/b"];
        let ba = ["/b", "/a"];

        for (left, right, same) in [
            (identity(&local, &ab), identity(&local, &ab), true),
            (identity(&local, &ab), identity(&local, &ba), true),
            (identity(&local, &ab), identity(&local, &["/a"]), false),
            (identity(&local, &[]), identity(&local, &[]), false),
            (identity(&local, &ab), identity(&ssh(None), &ab), false),
            (
                identity(&ssh(None), &ab),
                identity(&ssh(Some(Vec::new())), &ab),
                true,
            ),
            (
                identity(&ssh(None), &ab),
                identity(&ssh(Some(vec!["-p".into(), "2222".into()])), &ab),
                false,
            ),
            (
                identity(&docker("root"), &ab),
                identity(&docker("root"), &ab),
                true,
            ),
            (
                identity(&docker("root"), &ab),
                identity(&docker("dev"), &ab),
                false,
            ),
        ] {
            assert_eq!(left.same_project(&right), same, "{left:?} vs {right:?}");
            assert_eq!(right.same_project(&left), same, "{right:?} vs {left:?}");
        }
    }
}
