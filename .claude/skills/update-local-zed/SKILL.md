---
name: update-local-zed
description: Use to move the locally installed Zed to the newest upstream stable release with the local fixes on top — checks upstream for a newer release, creates local-fixes-v<version> from its tag, cherry-picks the fixes, builds the release bundle, and replaces the installed Zed. Triggers on "is there a new release", "update my zed", "rebase my local fixes on the new release".
argument-hint: [version]
---

# update-local-zed

The local fixes are the commits on the newest `local-fixes-v<version>` branch
since the upstream tag `v<version>`. The target is the version the user names;
with none, the newest upstream stable tag.

This grants creating and committing to the new `local-fixes-v<target>` branch,
and replacing `~/.local/zed.app`. It grants no push, no change to an older
branch, no added remote, and no installing of tools.

## Check

```sh
upstream=https://github.com/zed-industries/zed.git
git ls-remote --tags --refs "$upstream" 'v*' | sed 's|.*refs/tags/||' \
  | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | sort -V | tail -1
git branch --list 'local-fixes-v*' --format='%(refname:short)' | sort -V | tail -1
~/.local/zed.app/bin/zed --version
```

Take releases from tags, not from `v*.x` branches: a branch appears while its
release is still a `-pre` preview, and its tip can be ahead of the last
release. The tag can precede the GitHub release page by some hours; that is
fine, since the build is local.

- **Target newer than the newest local branch:** go through every step below.
- **Same version, but the installed build is behind that branch:** an earlier
  run did not finish, or a fix was added since. Switch to the branch and go on
  from Verify, or from Branch if a cherry-pick is still in progress.
- **Same version and the installed build matches the branch:** say it is up to
  date and stop.

The build matches when nothing outside `.claude` differs, since this skill is
itself a commit on the branch:

```sh
git diff --quiet <installed commit> "local-fixes-$new" -- . ':!.claude'
```

Uncommitted changes other than an unfinished cherry-pick: report them and stop.

## Branch

```sh
git fetch --no-tags "$upstream" "refs/tags/$old:refs/tags/$old" "refs/tags/$new:refs/tags/$new"
git merge-base --is-ancestor "$old" "local-fixes-$old"
git switch --no-track -c "local-fixes-$new" "$new"
git cherry-pick --empty=drop "$old..local-fixes-$old"
```

If the ancestor check fails, stop: the range would hold more than the local
fixes.

On a conflict, read what upstream changed in that file
(`git diff "$old" "$new" -- <file>`) and what the fix intended, and keep both.
Code the fix moved or rewrote still needs upstream's edit to the old copy: look
for that edit in the new place. If upstream now solves the same problem its own
way, drop the fix and report it. If the two contradict and neither clearly
wins, stop and ask.

Editing sources falls under the `README.md` marker rule in `AGENTS.md`. Leave
the marker uncommitted.

Compare the result with `git range-diff "$old..local-fixes-$old" "$new..HEAD"`:
each difference must be explained by a conflict or an upstream change.

## Verify

A clean merge can still fail to compile. Type-check `zed` and every package the
fixes touch, tests included:

```sh
git diff --name-only "$new..HEAD" -- crates | cut -d/ -f2 | sort -u
cargo check --locked --tests -p zed -p <package>...
```

Run the tests of each package where a conflict was resolved by hand. Fold a fix
into the commit that needs it, so the series stays one commit per local fix. Do
not build while a check or a test fails.

## Build and install

The scripts install what they miss, so check first:

- `cargo about --version` matches `CARGO_ABOUT_VERSION` in
  `script/generate-licenses`.
- `rustup toolchain list` has the channel in `rust-toolchain.toml`, before the
  first `cargo` command of the run, since rustup fetches a missing one by
  itself. `rustup target list --installed` has the targets it lists.

If one is missing, give the user the command and stop.

Copy `target/release/zed-linux-x86_64.tar.gz` to
`target/release/zed-local-fixes-<installed version>.tar.gz` if it is the bundle
of the installed Zed: the build overwrites it, and it is the way back.

Run `script/install-linux` in the background with its output in a log file. It
replaces `~/.local/zed.app` only after the whole bundle is built. Do not switch
branches or edit sources while it runs.

Never close a running Zed. It keeps the old version until the user restarts it.

## Finish

`~/.local/zed.app/bin/zed --version` must print the target version and the
commit at `HEAD`; the update is done only then. Then delete the
`zed-local-fixes-*.tar.gz` backups older than the one this run made.

Report the old and new version, each conflict and how it was resolved, each fix
dropped, what was tested, the backup's path, and that a running Zed needs a
restart.
