//! The roots a new project gets for some paths, which matching and creation
//! both read, so a workspace is reused only when creating it again would give
//! it the same roots.

use std::{
    cmp::Ordering,
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use collections::HashMap;

use anyhow::Result;
use fs::Fs;
use gpui::{Context, Task};
use rpc::{
    AnyProtoClient,
    proto::{self, REMOTE_SERVER_PROJECT_ID},
};
use util::{
    path_list::PathList,
    paths::{PathStyle, SanitizedPath},
    rel_path::RelPath,
};

use crate::{
    ProjectPath,
    worktree_store::{WorktreeStore, worktree_path_for_remote_host},
};

/// How the machine a project is on resolves a path that becomes a root.
pub enum RootResolver {
    Local(Arc<dyn Fs>),
    /// A client of a project on the host, which expands `~` and follows symlinks.
    Remote(AnyProtoClient),
    /// The machine cannot be asked now, so each path is taken to lead nowhere else.
    AsTyped,
}

impl RootResolver {
    /// Where the path leads. A missing path stays as it is, as a new file can
    /// be opened at it.
    pub async fn resolve(&self, path: &Path) -> Result<PathBuf> {
        match self {
            Self::Local(fs) => {
                let resolved = fs
                    .canonicalize(path)
                    .await
                    .unwrap_or_else(|_| path.to_path_buf());
                Ok(SanitizedPath::new(&resolved).as_path().to_path_buf())
            }
            Self::Remote(client) => {
                let response = client
                    .request(proto::GetPathMetadata {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        path: worktree_path_for_remote_host(&path.to_string_lossy()).to_owned(),
                        canonicalize: true,
                    })
                    .await?;
                Ok(PathBuf::from(response.path))
            }
            Self::AsTyped => Ok(path.to_path_buf()),
        }
    }
}

/// The roots a new project gets for some paths, and where each path lands.
#[derive(Debug)]
pub struct RootPlan {
    path_style: PathStyle,
    /// In the order the project creates them.
    roots: Vec<PathBuf>,
    /// In the order of the request.
    paths: Vec<PlannedPath>,
}

#[derive(Debug)]
pub struct PlannedPath {
    pub requested: PathBuf,
    /// An error when the host failed to resolve the path.
    pub target: Result<PlannedTarget, Arc<anyhow::Error>>,
}

impl PlannedPath {
    /// Where the path lands, or the path as typed when it failed to resolve.
    pub fn abs_path(&self) -> &Path {
        match &self.target {
            Ok(target) => &target.abs_path,
            Err(_) => &self.requested,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlannedTarget {
    /// The index of the root the path lands in.
    pub root: usize,
    /// The path as typed when it joins a root, else the root it resolves to.
    pub abs_path: PathBuf,
}

impl RootPlan {
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn paths(&self) -> &[PlannedPath] {
        &self.paths
    }

    /// What to open in a project with these roots: where each path lands, or
    /// the path as typed when it failed to resolve.
    pub fn paths_to_open(&self) -> Vec<PathBuf> {
        self.paths
            .iter()
            .map(|path| path.abs_path().to_path_buf())
            .collect()
    }

    /// Where the paths that resolved land, in request order.
    pub fn abs_paths(&self) -> impl Iterator<Item = &Path> {
        self.paths
            .iter()
            .filter_map(|path| Some(path.target.as_ref().ok()?.abs_path.as_path()))
    }

    /// Whether a root lies inside another one, which a project with only the
    /// outer one would hold too.
    pub fn roots_nest(&self) -> bool {
        let mut roots = self.roots.iter().collect::<Vec<_>>();
        // A path sorts right before the paths inside it.
        roots.sort_by(|left, right| self.path_style.cmp_paths(left, right));
        roots
            .windows(2)
            .any(|pair| self.path_style.starts_with(pair[1], pair[0]))
    }
}

/// The projects a plan can give back, each with its roots in the order it got
/// them.
pub trait KnownProjects {
    /// The roots of an open project whose roots are exactly these paths as
    /// typed. A saved project is not found this way: its paths may lead
    /// elsewhere by now.
    fn open_with_roots(&self, roots: &PathList) -> Option<PathList>;

    /// The roots of an open or saved project whose roots are exactly where
    /// these paths lead.
    fn with_roots(&self, roots: &PathList) -> Option<PathList>;
}

/// Plans the roots for opening `requested` in a new project, the one walk
/// that creation also consumes. A path inside a planned root joins it as
/// typed; any other path resolves and becomes a root.
///
/// When the paths are a known project's, the walk runs again with its roots
/// first, as they are, which gives that project back: a folder inside another
/// one is only a root when it is opened first.
pub async fn plan_roots(
    resolver: &RootResolver,
    path_style: PathStyle,
    requested: &[PathBuf],
    known: &impl KnownProjects,
) -> RootPlan {
    let mut resolved = HashMap::default();
    if requested.is_empty() {
        return walk(resolver, path_style, &[], requested, &mut resolved).await;
    }
    let typed = path_set(requested.iter().map(PathBuf::as_path), path_style);
    if let Some(roots) = known.open_with_roots(&typed) {
        let roots = roots.ordered_paths().cloned().collect::<Vec<_>>();
        return walk(resolver, path_style, &roots, requested, &mut resolved).await;
    }
    let plan = walk(resolver, path_style, &[], requested, &mut resolved).await;
    let planned = path_set(plan.abs_paths(), path_style);
    if planned.is_empty() {
        return plan;
    }
    match known.with_roots(&planned) {
        Some(roots) if roots != PathList::new(&plan.roots) => {
            let roots = roots.ordered_paths().cloned().collect::<Vec<_>>();
            walk(resolver, path_style, &roots, requested, &mut resolved).await
        }
        _ => plan,
    }
}

/// The paths, each once, as a project's roots are.
fn path_set<'a>(paths: impl Iterator<Item = &'a Path>, path_style: PathStyle) -> PathList {
    let mut roots = PlannedRoots::new(path_style);
    for path in paths {
        roots.add(path.to_path_buf());
    }
    PathList::new(&roots.paths)
}

/// A root path, ordered by its components the way the host compares paths.
#[derive(Clone)]
struct RootKey {
    path: PathBuf,
    path_style: PathStyle,
}

impl Ord for RootKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.path_style.cmp_paths(&self.path, &other.path)
    }
}

impl PartialOrd for RootKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for RootKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for RootKey {}

type Resolved = HashMap<PathBuf, Result<PathBuf, Arc<anyhow::Error>>>;

/// The roots planned so far, in creation order, with an index that finds the
/// one a path lies in.
#[derive(Clone)]
struct PlannedRoots {
    path_style: PathStyle,
    paths: Vec<PathBuf>,
    indices: BTreeMap<RootKey, usize>,
}

impl PlannedRoots {
    fn new(path_style: PathStyle) -> Self {
        Self {
            path_style,
            paths: Vec::new(),
            indices: BTreeMap::new(),
        }
    }

    /// The index of the root, added unless it is one already.
    fn add(&mut self, root: PathBuf) -> usize {
        let next_index = self.paths.len();
        let index = *self
            .indices
            .entry(RootKey {
                path: root.clone(),
                path_style: self.path_style,
            })
            .or_insert(next_index);
        if index == next_index {
            self.paths.push(root);
        }
        index
    }

    /// The root that the path equals or lies in: the innermost, as a project
    /// finds a path in the worktree closest to it.
    fn containing(&self, path: &Path) -> Option<usize> {
        std::iter::successors(Some(path), |path| self.path_style.parent(path)).find_map(
            |ancestor| {
                self.indices
                    .get(&RootKey {
                        path: ancestor.to_path_buf(),
                        path_style: self.path_style,
                    })
                    .copied()
            },
        )
    }
}

async fn walk(
    resolver: &RootResolver,
    path_style: PathStyle,
    known_roots: &[PathBuf],
    requested: &[PathBuf],
    resolved: &mut Resolved,
) -> RootPlan {
    let mut roots = PlannedRoots::new(path_style);
    for root in known_roots {
        roots.add(root.clone());
    }

    // A path outside every earlier one becomes a root unless an earlier root
    // leads there, so those resolve at once. A path inside an earlier one that
    // leads elsewhere resolves when it is reached.
    let mut typed_roots = roots.clone();
    let mut unresolved = Vec::new();
    for path in requested {
        if typed_roots.containing(path).is_none() {
            typed_roots.add(path.clone());
            if !resolved.contains_key(path) {
                unresolved.push(path);
            }
        }
    }
    let results =
        futures::future::join_all(unresolved.iter().map(|path| resolver.resolve(path))).await;
    for (path, result) in unresolved.into_iter().zip(results) {
        resolved.insert(path.clone(), result.map_err(Arc::new));
    }

    let mut paths = Vec::with_capacity(requested.len());
    for path in requested {
        let target = match roots.containing(path) {
            Some(root) => Ok(PlannedTarget {
                root,
                abs_path: path.clone(),
            }),
            None => {
                let root_path = match resolved.get(path) {
                    Some(result) => result.clone(),
                    None => {
                        let result = resolver.resolve(path).await.map_err(Arc::new);
                        resolved.insert(path.clone(), result.clone());
                        result
                    }
                };
                root_path.map(|root_path| PlannedTarget {
                    root: roots.add(root_path.clone()),
                    abs_path: root_path,
                })
            }
        };
        paths.push(PlannedPath {
            requested: path.clone(),
            target,
        });
    }
    RootPlan {
        path_style,
        roots: roots.paths,
        paths,
    }
}

impl WorktreeStore {
    /// Creates the plan's roots in their order, and returns where each of its
    /// paths landed, in request order. A root that fails to open fails the
    /// paths in it.
    pub fn open_plan(
        &mut self,
        plan: &RootPlan,
        cx: &mut Context<Self>,
    ) -> Task<Vec<Result<ProjectPath, Arc<anyhow::Error>>>> {
        let roots = plan.roots.clone();
        let targets = plan
            .paths
            .iter()
            .map(|path| path.target.clone())
            .collect::<Vec<_>>();
        let path_style = self.path_style();
        cx.spawn(async move |this, cx| {
            let mut worktrees = Vec::with_capacity(roots.len());
            // One at a time, as a project lists its worktrees in the order they
            // finish opening.
            for root in &roots {
                let worktree =
                    match this.update(cx, |this, cx| this.create_worktree(root, true, cx)) {
                        Ok(task) => task.await.map_err(Arc::new),
                        Err(error) => Err(Arc::new(error)),
                    };
                worktrees.push(worktree);
            }
            cx.update(|cx| {
                targets
                    .into_iter()
                    .map(|target| {
                        let target = target?;
                        let worktree = worktrees[target.root].as_ref().map_err(Arc::clone)?;
                        let relative = path_style
                            .strip_prefix(&target.abs_path, &roots[target.root])
                            .map_err(|_| {
                                Arc::new(anyhow::anyhow!(
                                    "{:?} is not in its root {:?}",
                                    target.abs_path,
                                    roots[target.root]
                                ))
                            })?;
                        let path = RelPath::new(relative, path_style)
                            .map_err(Arc::new)?
                            .into_arc();
                        Ok(ProjectPath {
                            worktree_id: worktree.read(cx).id(),
                            path,
                        })
                    })
                    .collect()
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use serde_json::json;
    use util::path;

    fn paths(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[derive(Default)]
    struct Known {
        open: Vec<PathList>,
        saved: Vec<PathList>,
    }

    impl KnownProjects for Known {
        fn open_with_roots(&self, roots: &PathList) -> Option<PathList> {
            self.open.iter().find(|open| *open == roots).cloned()
        }

        fn with_roots(&self, roots: &PathList) -> Option<PathList> {
            self.open
                .iter()
                .chain(&self.saved)
                .find(|known| *known == roots)
                .cloned()
        }
    }

    #[gpui::test]
    async fn test_plan_roots(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/"),
            json!({
                "project": { "src": { "main.rs": "" }, "README.md": "" },
                "elsewhere": { "lib.rs": "" },
            }),
        )
        .await;
        fs.create_symlink(path!("/link").as_ref(), path!("/project").into())
            .await
            .unwrap();
        fs.create_symlink(
            path!("/project/outside").as_ref(),
            path!("/elsewhere").into(),
        )
        .await
        .unwrap();
        let resolver = RootResolver::Local(fs.clone());
        let path_style = PathStyle::local();

        // (request, roots, where each path lands)
        let cases: &[(&[&str], &[&str], &[(usize, &str)])] = &[
            (&[], &[], &[]),
            (
                &[path!("/project")],
                &[path!("/project")],
                &[(0, path!("/project"))],
            ),
            // A path inside a root joins it as typed, even where it leads
            // elsewhere.
            (
                &[path!("/project"), path!("/project/outside")],
                &[path!("/project")],
                &[(0, path!("/project")), (0, path!("/project/outside"))],
            ),
            // A root resolves through symlinks; a later path joins it only
            // through the resolved path.
            (
                &[path!("/link"), path!("/project/src/main.rs")],
                &[path!("/project")],
                &[(0, path!("/project")), (0, path!("/project/src/main.rs"))],
            ),
            (
                &[path!("/project"), path!("/link/src/main.rs")],
                &[path!("/project"), path!("/project/src/main.rs")],
                &[(0, path!("/project")), (1, path!("/project/src/main.rs"))],
            ),
            // A folder opened before the one it is in is a root of its own.
            (
                &[path!("/project/src"), path!("/project")],
                &[path!("/project/src"), path!("/project")],
                &[(0, path!("/project/src")), (1, path!("/project"))],
            ),
            // Repeats and two ways to one root land on one root.
            (
                &[path!("/project"), path!("/link"), path!("/project")],
                &[path!("/project")],
                &[
                    (0, path!("/project")),
                    (0, path!("/project")),
                    (0, path!("/project")),
                ],
            ),
            // A missing path is a root as typed, where a new file opens.
            (
                &[path!("/new.txt")],
                &[path!("/new.txt")],
                &[(0, path!("/new.txt"))],
            ),
        ];
        for (requested, roots, targets) in cases {
            let plan =
                plan_roots(&resolver, path_style, &paths(requested), &Known::default()).await;
            assert_eq!(plan.roots(), paths(roots), "{requested:?}");
            let planned = plan
                .paths()
                .iter()
                .map(|path| {
                    let target = path.target.as_ref().unwrap();
                    (target.root, target.abs_path.clone())
                })
                .collect::<Vec<_>>();
            let expected = targets
                .iter()
                .map(|(root, path)| (*root, PathBuf::from(path)))
                .collect::<Vec<_>>();
            assert_eq!(planned, expected, "{requested:?}");
            assert_eq!(
                plan.paths()
                    .iter()
                    .map(|path| path.requested.clone())
                    .collect::<Vec<_>>(),
                paths(requested),
            );
        }
    }

    // Paths that lead nowhere else, so only containment decides the roots.
    #[gpui::test]
    async fn test_plan_roots_by_containment(cx: &mut TestAppContext) {
        let resolver = RootResolver::Local(FakeFs::new(cx.executor()));
        for (path_style, requested, roots, roots_nest) in [
            (PathStyle::local(), vec![], vec![], false),
            (
                PathStyle::local(),
                vec![path!("/folder"), path!("/folder/a.txt")],
                vec![path!("/folder")],
                false,
            ),
            // A path is only a root when no earlier one contains it.
            (
                PathStyle::local(),
                vec![path!("/folder/a.txt"), path!("/folder")],
                vec![path!("/folder/a.txt"), path!("/folder")],
                true,
            ),
            (
                PathStyle::local(),
                vec![
                    path!("/project/src"),
                    path!("/project"),
                    path!("/project/src/main.rs"),
                ],
                vec![path!("/project/src"), path!("/project")],
                true,
            ),
            (
                PathStyle::local(),
                vec![path!("/folder/a.txt"), path!("/other"), path!("/folder")],
                vec![path!("/folder/a.txt"), path!("/other"), path!("/folder")],
                true,
            ),
            // Containment is by path component, not by string prefix.
            (
                PathStyle::local(),
                vec![path!("/folder"), path!("/folder2")],
                vec![path!("/folder"), path!("/folder2")],
                false,
            ),
            // Sorted byte-wise, `/folder-x` would come between `/folder` and
            // `/folder/sub`.
            (
                PathStyle::local(),
                vec![path!("/folder"), path!("/folder-x"), path!("/folder/sub")],
                vec![path!("/folder"), path!("/folder-x")],
                false,
            ),
            (
                PathStyle::local(),
                vec![path!("/folder"), path!("/folder/sub"), path!("/folder/sub")],
                vec![path!("/folder")],
                false,
            ),
            // A remote project's paths follow the style of its host.
            (
                PathStyle::Windows,
                vec!["C:\\folder", "C:\\folder\\a.txt", "C:\\folder2"],
                vec!["C:\\folder", "C:\\folder2"],
                false,
            ),
            (
                PathStyle::Windows,
                vec!["C:\\folder\\sub", "C:\\folder"],
                vec!["C:\\folder\\sub", "C:\\folder"],
                true,
            ),
        ] {
            let plan =
                plan_roots(&resolver, path_style, &paths(&requested), &Known::default()).await;
            assert_eq!(plan.roots(), paths(&roots), "{requested:?}");
            assert_eq!(plan.roots_nest(), roots_nest, "{requested:?}");
        }
    }

    #[gpui::test]
    async fn test_plan_puts_known_roots_first(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/"),
            json!({ "project": { "src": { "main.rs": "" } }, "elsewhere": {} }),
        )
        .await;
        fs.create_symlink(path!("/link").as_ref(), path!("/project").into())
            .await
            .unwrap();
        let resolver = RootResolver::Local(fs.clone());
        let path_style = PathStyle::local();
        let nested = PathList::new(&[path!("/project/src"), path!("/project")]);
        let root_indices = |plan: &RootPlan| {
            plan.paths()
                .iter()
                .map(|path| path.target.as_ref().unwrap().root)
                .collect::<Vec<_>>()
        };

        // A known project is found by where the paths lead, a repeat or a
        // link included, and gives its roots back in their order.
        for (known, requested) in [
            (
                Known {
                    saved: vec![nested.clone()],
                    ..Known::default()
                },
                paths(&[path!("/project"), path!("/project/src")]),
            ),
            (
                Known {
                    open: vec![nested.clone()],
                    ..Known::default()
                },
                paths(&[path!("/link"), path!("/project/src"), path!("/project/src")]),
            ),
        ] {
            let plan = plan_roots(&resolver, path_style, &requested, &known).await;
            assert_eq!(
                plan.roots(),
                paths(&[path!("/project/src"), path!("/project")]),
                "{requested:?}"
            );
            let mut expected_indices = vec![1, 0, 0];
            expected_indices.truncate(requested.len());
            assert_eq!(root_indices(&plan), expected_indices, "{requested:?}");
            assert!(plan.roots_nest());
        }

        // Without one, the inner folder joins the outer one.
        let requested = paths(&[path!("/project"), path!("/project/src")]);
        let plan = plan_roots(&resolver, path_style, &requested, &Known::default()).await;
        assert_eq!(plan.roots(), paths(&[path!("/project")]));
        assert_eq!(root_indices(&plan), vec![0, 0]);
        assert!(!plan.roots_nest());

        // An open project whose roots are the paths as typed keeps a link
        // among them as it is; a saved one is found by where the link leads.
        let linked = PathList::new(&[path!("/elsewhere"), path!("/link")]);
        let requested = paths(&[path!("/elsewhere"), path!("/link")]);
        for (known, roots) in [
            (
                Known {
                    open: vec![linked.clone()],
                    ..Known::default()
                },
                paths(&[path!("/elsewhere"), path!("/link")]),
            ),
            (
                Known {
                    saved: vec![linked.clone()],
                    ..Known::default()
                },
                paths(&[path!("/elsewhere"), path!("/project")]),
            ),
        ] {
            let plan = plan_roots(&resolver, path_style, &requested, &known).await;
            assert_eq!(plan.roots(), roots);
        }
    }

    #[gpui::test]
    async fn test_open_plan_creates_the_planned_roots(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/"),
            json!({ "project": { "src": { "main.rs": "" } }, "elsewhere": {} }),
        )
        .await;
        fs.create_symlink(path!("/link").as_ref(), path!("/project").into())
            .await
            .unwrap();
        let requested = paths(&[
            path!("/project"),
            path!("/link/src/main.rs"),
            path!("/elsewhere"),
            path!("/project/src"),
        ]);
        let plan = plan_roots(
            &RootResolver::Local(fs.clone()),
            PathStyle::local(),
            &requested,
            &Known::default(),
        )
        .await;
        let project = crate::Project::test(fs, [], cx).await;
        let opened = project
            .update(cx, |project, cx| {
                project
                    .worktree_store()
                    .update(cx, |store, cx| store.open_plan(&plan, cx))
            })
            .await;

        project.read_with(cx, |project, cx| {
            let created_roots = project
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                .collect::<Vec<_>>();
            assert_eq!(created_roots, plan.roots());
            let opened = opened
                .iter()
                .map(|path| {
                    let path = path.as_ref().unwrap();
                    project.absolute_path(path, cx).unwrap()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                opened,
                paths(&[
                    path!("/project"),
                    path!("/project/src/main.rs"),
                    path!("/elsewhere"),
                    path!("/project/src"),
                ])
            );
        });
    }
}
