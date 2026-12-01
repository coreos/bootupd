---
name: release checklist
about: release checklist template
title: New release for Bootupd
labels: jira,kind/release
---

# Release process

The release process follows the usual PR-and-review flow, allowing an external reviewer to have a final check before publishing.

In order to ease downstream packaging of Rust binaries, an archive of vendored dependencies is also provided (only relevant for offline builds).

crates.io publishing uses [trusted publishing](https://crates.io/docs/trusted-publishing) (OIDC, no API tokens) and triggers automatically on tag push (`.github/workflows/crates-release.yml`).

## Requirements

This guide requires:

 * A web browser (and network connectivity)
 * `git`
 * [GPG setup][GPG setup] and personal key for signing
 * [git-evtag](https://github.com/cgwalters/git-evtag/)
 * `cargo` (suggested: latest stable toolchain from [rustup][rustup])
 * `cargo-release` (suggested: `cargo install -f cargo-release`)
 * `cargo vendor-filterer` (suggested: `cargo install -f cargo-vendor-filterer`)
 * Fedora packaging tools (suggested: `sudo dnf group install fedora-packager`)
 * Member of the [packager](https://accounts.fedoraproject.org/group/packager/) and [coreos-sig](https://accounts.fedoraproject.org/group/coreos-sig/) FAS groups
 * Write access to this GitHub project

## Release checklist

- Prepare local branch+commit
  - [ ] Clone this repository locally (not a fork)
  - [ ] `git checkout -b release`
  - [ ] Bump the version number in `Cargo.toml` and `bootupd.spec`. Usually you just want to bump the patch.
  - [ ] Run `cargo build` to ensure `Cargo.lock` gets updated
  - [ ] Commit changes `git commit -a -m 'Release x.y.z'`; include some useful brief changelog.

- Prepare the release
  - [ ] Run `./ci/prepare-release.sh`

- Validate that `origin` points to the canonical upstream repository and not your fork:
  `git remote show origin` should not be `github.com/$yourusername/$project` but should
  be under the organization ownership. The remote `yourname` should be for your fork.

- Open and merge a PR for this release:
  - [ ] `git push --set-upstream origin release`
  - [ ] Open a web browser and create a PR for the branch above
  - [ ] Make sure the resulting PR contains the commit
  - [ ] In the PR body, write a short changelog with relevant changes since last release
  - [ ] Get the PR reviewed, approved and merged

- Publish the artifacts (tag and crate):
  - [ ] `git fetch origin && git checkout ${RELEASE_COMMIT}`
  - [ ] Verify `Cargo.toml` has the expected version
  - [ ] If any changes were made since the original release commit (i.e. during review),
        run `./ci/prepare-release.sh` again to re-generate the crate and vendor archive
  - [ ] `git-evtag sign v${RELEASE_VER}` - you'll need the previously mentioned GPG setup for this step
  - [ ] `git push --tags origin v${RELEASE_VER}`
  - [ ] **Automated:** `crates-release.yml` publishes to [crates.io](https://crates.io/crates/bootupd) via trusted publishing

- Publish this release on GitHub:
  - [ ] Find the new tag in the [GitHub tag list](https://github.com/coreos/bootupd/tags), click the triple dots menu, and create a release for it
  - [ ] For the release title, follow the convention of previous releases
  - [ ] For the release body, just use GitHub's auto release note generation ("Generate release notes").
        Optionally, remove entries that aren't user-facing e.g. CI changes.
  - [ ] Upload `target/bootupd-${RELEASE_VER}-vendor.tar.zstd` and `target/package/tmp-crate/bootupd-${RELEASE_VER}.crate`
  - [ ] Record digests of local artifacts and compare against the uploaded versions:
    - `sha256sum target/package/tmp-crate/bootupd-${RELEASE_VER}.crate`
    - `sha256sum target/bootupd-${RELEASE_VER}-vendor.tar.zstd`
  - [ ] Publish the release

- Clean up:
  - [ ] `git push origin :release`
  - [ ] `cargo clean`
  - [ ] `git checkout main`

- Fedora packaging ([Fedora dist-git package](https://src.fedoraproject.org/rpms/rust-bootupd), [upstream packaging guide](https://docs.fedoraproject.org/en-US/package-maintainers/Package_Maintenance_Guide)):
  - [ ] Clone the upstream dist-git repo using `fedpkg clone rust-bootupd fedora-rust-bootupd`,
        or update an existing dir using `fedpkg pull`.
  - [ ] Add your fork as a remote (or create one if it doesn't exist): `fedpkg fork`
    - You may need to [setup a token](https://src.fedoraproject.org/settings#nav-api-tab) and run `fedpkg set-distgit-token`
  - [ ] `git checkout origin/rawhide && git checkout -b rawhide-${RELEASE_VER}`
  - [ ] Update the `rust-bootupd` spec file
    - Bump the `Version`
    - Remove any patches obsoleted by the new release
  - [ ] Set `FAS=your_fas_account`, which should match the remote setup by `fedpkg fork`
  - [ ] Run `spectool -g -S rust-bootupd.spec`
  - [ ] Run `kinit ${FAS}@FEDORAPROJECT.ORG`
  - [ ] Run `fedpkg new-sources bootupd-${RELEASE_VER}.crate bootupd-${RELEASE_VER}-vendor.tar.zstd`
  - [ ] `git commit -a -m "Release ${RELEASE_VER}"`
  - [ ] Do some local verifications:
    - [ ] Double-check the diff for the latest commit looks correct: `git diff HEAD^!`
    - [ ] Lint: `fedpkg lint`
    - [ ] Local build: `fedpkg local`
    - [ ] Local source RPM: `fedpkg srpm`
  - [ ] Push to a new branch on your fork: `git push --set-upstream "${FAS}" "rawhide-${RELEASE_VER}"`
  - [ ] Open a PR with the changes against the `rawhide` branch [upstream](https://src.fedoraproject.org/rpms/rust-bootupd) (not to your fork)
  - [ ] once the PR merges, merge `rawhide` into the other relevant branches (e.g. `f45`) then push those, for example:

    ```bash
    git checkout rawhide
    git pull --ff-only
    git branch f45 origin/f45 # if the branch doesn't exist
    git checkout f45
    git merge --ff-only rawhide
    git push origin f45
    ```

  - [ ] on each of those branches (and rawhide) run `fedpkg build`
  - [ ] once the builds have finished, submit them to [bodhi](https://bodhi.fedoraproject.org/updates/new) (except for rawhide, which gets submitted automatically), filling in:
    - selecting the build(s) that just completed
    - writing brief release notes like "New upstream release; see release notes at `link to GitHub release`"
    - leave `Update name` blank
    - `Type`, `Severity` and `Suggestion` can be left as `unspecified` unless it is a security release. In that case select `security` with the appropriate severity.
    - `Stable karma` and `Unstable` karma can be set to `2` and `-1`, respectively.
  - [ ] [submit a fast-track](https://github.com/coreos/fedora-coreos-config/actions/workflows/add-override.yml) for FCOS testing-devel
  - [ ] [submit a fast-track](https://github.com/coreos/fedora-coreos-config/actions/workflows/add-override.yml) for FCOS next-devel if it is [open](https://github.com/coreos/fedora-coreos-pipeline/blob/main/next-devel/README.md)

- RHCOS packaging:
  - [ ] update the `rust-bootupd` spec file
    - bump the `Version`
    - switch the `Release` back to `1%{?dist}`
    - remove any patches obsoleted by the new release
    - update changelog
  - [ ] run `spectool -g -S rust-bootupd.spec`
  - [ ] run `kinit your_account@REDHAT.COM`
  - [ ] run `rhpkg new-sources <crate-name> <vendor-tarball-name>`
  - [ ] PR the changes
  - [ ] get the PR reviewed and merge it
  - [ ] update your local repo and run `rhpkg build`

CentOS Stream 9 packaging:
  - [ ] to be written

[rustup]: https://rustup.rs/
[crates-io]: https://crates.io/
[GPG setup]: https://docs.github.com/en/github/authenticating-to-github/managing-commit-signature-verification
