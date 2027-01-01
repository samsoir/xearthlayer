# CI/CD Pipeline and Merge Strategy

How XEarthLayer builds, tests and releases itself on GitHub Actions.

This document describes the **system**. For the step-by-step procedure to cut a
release, see the [Application Release Runbook](app-release-runbook.md). For publishing
*scenery packages* (a separate pipeline), see
[GitHub Releases Publishing](github-releases-publishing.md).

## Branch Model

Three long-lived branches. Both develop lines are the unstable channel: their tags are
pre-releases, and only `main` is stable.

| Branch | Line | Version format | Purpose |
|--------|------|----------------|---------|
| `main` | Stable | `X.Y.Z` | Production releases, what most users run |
| `develop/X.Y.(Z+1)` (now `develop/0.5.3`) | Maintenance | `X.Y.Z-dev.N` | The next patch: fixes and minor updates |
| `develop/X.(Y+1).0` (now `develop/0.6.0`) | Next minor | `X.Y.Z-dev.N` | The next minor release, including breaking changes |

Work branches are named for the *kind* of change; the base branch selects the
*channel*:

- `feature/<name>` — new functionality
- `bugfix/<issue>-<description>` — bug fixes
- `hotfix/<description>`: urgent fix to stable that cannot wait for the maintenance
  line (branch from `main`)
- `chore/<description>` — tooling, docs, maintenance
- `release/<version>` — version bump and changelog, immediately before a tag

**Changes flow forward.** A fix lands on the maintenance line, reaches `main` through a
`release/*` branch, and is then forward-merged from `main` into the next-minor line. The
next-minor line is never merged into the maintenance line or `main`; it reaches `main`
only when the whole line is promoted. This keeps `main` releasable at any moment. The
procedure is in the [runbook](app-release-runbook.md#branch-model--release-channels).

## Workflows

| Workflow | Triggers | Purpose |
|----------|----------|---------|
| `ci.yml` | push to `main`, `develop/**`, `feature/**`, `bugfix/**`, `hotfix/**`, `chore/**`; PRs to `main` and `develop/**` | Verification on every change |
| `release-test.yml` | push and PRs on `release/*` | Same verification for release-prep branches |
| `release.yml` | push of a `v*` tag; manual dispatch | Build, package, publish a GitHub Release |
| `website-sync.yml` | push to `main` touching `version.json`, when the head commit merges a `release/*` PR | Notify the website repo of a new release |
| `close-issues-on-develop-merge.yml` | a push to `develop/**` | Close the issues the pushed commits say they close |
| `homelab-probe.yml` | manual dispatch | Probe the house runners: identity, runner version, LAN isolation, container jobs, and on the Mac slots the cask check and signing |

`ci.yml` and `release-test.yml` each run two jobs — `Verify` (Linux) and
`Verify (macOS)`. `ci.yml` also runs `Licenses`: `cargo deny check licenses`
against the GPL-3.0-compatible list in `deny.toml` (#376), the check
`make licenses` runs locally. It is a separate job, not part of `make verify`,
so contributors need no `cargo-deny` for `make pre-commit`.

### Issue closing on develop merges

GitHub honours closing keywords only when a commit reaches the repository's
default branch. Every PR here targets a `develop/*` integration branch, so
without help an issue whose work is finished and merged stays open until the
release merge to `main`, weeks or months later. A milestone then reports a
fraction of the work actually done. No setting changes this.

`close-issues-on-develop-merge.yml` supplies what GitHub will not. On a push to
`develop/**` it reads closing keywords from the messages of the commits that
push made reachable, and from the body of the pull request the head commit
merges when there is one, then comments on and closes each issue named.

**Put the keyword in a commit message, not only in the PR body.** The body is
read as well, but only when the head of the push is a `Merge pull request #N`
commit; a squash merge, a rebase merge or a direct push has no body to read.
`Closes #123` in a commit message always works. Anything weaker, such as
`Related to #123`, deliberately does not close.

Consequences worth knowing:

- **The milestone tracks development, not shipping.** An issue closes when its
  work lands on `develop/*`. Whether it has shipped is answered by the release
  tag. This is the intended trade: the alternative leaves the milestone
  useless for the entire development cycle.
- **It is idempotent.** An already-closed issue is skipped, so a re-merge or a
  reverted-then-remerged PR does not comment twice.
- **A PR number is never closed.** The issues API also serves pull requests, so
  the workflow skips anything with a `pull_request` field. `Closes #274` where
  274 is a PR is a no-op.
- **Cross-repository syntax does not work.** `Fixes owner/repo#14` is ignored;
  the workflow only closes issues in this repository.
- **A force push or a branch creation reads the head commit only.** There is no
  usable previous head to diff against in either case, and scanning the whole
  branch would act on every keyword in its history.

#### Why `push` and not `pull_request_target`

The first version used `pull_request_target`, reasoning that a `pull_request`
event from a fork gets a read-only token and so could never close anything. It
never ran once, and the reason is worth recording because it is easy to repeat:

**Workflows for `pull_request_target` are read from the default branch, not from
the pull request's base branch.** A file living only on `develop/*` is never
registered at all. It did not appear in `/actions/workflows`, and no run was
created, not even a skipped one. A workflow written to work around "keywords
only count on the default branch" was defeated by "the workflow must be on the
default branch."

`push` has no such requirement: the workflow is read from the branch that was
pushed, so it works from `develop/*` immediately. It also needs no fork
exception, because a fork's pull request becomes a push to `develop/*` in this
repository once merged, and this repository's own token does the work. That
removes the `pull_request_target` attack surface rather than mitigating it.

The lesson generalises to any workflow added on a `develop/*` branch: check
that it appears in `/actions/workflows` and that a run was created. A trigger
that silently never fires looks exactly like a trigger whose condition was not
met.

## Where Jobs Run

Every workflow but the probe runs on the house runners while the repository
variable `HOMELAB_RUNNERS` is `on` (a pull request from a fork never does), and on GitHub's hosted runners otherwise. The house
runners carry the labels `self-hosted`, `homelab` and `linux` with `x64`, or
`macos` with `arm64`:

- **Linux**: a throwaway container per job, with one account and one container
  engine per slot, so `container:` jobs and Docker actions work. A job's own
  containers get no engine of their own (the Docker socket path is an empty file).
- **macOS**: a throwaway job account, purged after each job.

Each job picks its runner with an expression of this shape (the Mac jobs use
`macos` and `arm64` for the labels and `macos-15` for the fallback):

```yaml
runs-on: ${{ vars.HOMELAB_RUNNERS == 'on' && fromJSON('["self-hosted","homelab","linux","x64"]') || 'ubuntu-latest' }}
```

| Workflow | Expression |
|----------|------------|
| `release.yml` | The shape above, on every job. No fork clause: only a tag push or a manual dispatch starts it |
| `close-issues-on-develop-merge.yml`, `website-sync.yml` | The shape above |
| `homelab-probe.yml` | Always the house runners, dispatch only: the switch does not apply |
| `ci.yml`, `release-test.yml` | The same, with a fork clause: the house runners only for pushes and for pull requests from this repository (`github.event_name == 'push' \|\| github.event.pull_request.head.repo.full_name == github.repository`). A pull request from a fork always runs on GitHub's runners |

The variable is evaluated when a run starts, so turning it off does not move a
run already queued or running. **If the house runners are down, cancel the stuck
run** (`gh run cancel <run-id>`, then `gh run view <run-id>` shows it cancelled:
its jobs stay queued for the house labels and would run `publish` when the
homelab returns), **turn the variable off** (`gh variable set HOMELAB_RUNNERS
--body off`; `--body on` to return), **then start a fresh run**: for a release,
`gh workflow run release.yml --ref <tag> -f tag=<tag>`. Do not rely on a rerun
of the stuck run.

## The Release Job Graph

`release.yml` is a DAG with two independent entry points: `verify` (Linux) and
`verify-macos` (macOS) both start directly off the tag push and run in parallel —
neither gates the other. `publish` fans in from every packaging job, so a failure in
any of them prevents the release from being created.

```
┌──────────┐                                    ┌────────────┐
│  verify  │ (Linux; also emits release_tag/     │verify-macos│ (macOS)
│          │  version/prerelease)                │            │
└────┬─────┘                                    └─────┬──────┘
     │                                                 │
     ├──────────────┬──────────────┐                   │
     │              │              │                   │
┌────▼───────┐┌──────▼─────┐┌──────▼───────┐     ┌──────▼───────┐
│build-binary││ build-rpm  ││ prepare-aur  │     │package-macos │
│  (Linux)   ││stable only ││ stable only  │     │ (macOS)      │
└──┬──────┬──┘└──────┬─────┘└──────┬───────┘     └──────┬───────┘
   │      │          │             │                    │
┌──▼───┐┌─▼─────────┐│             │                    │
│pkg-  ││pkg-deb    ││             │                    │
│linux ││stable only││             │                    │
└──┬───┘└─────┬──────┘│             │                    │
   │          │        │             │                    │
   └──────────┴────────┴─────────────┴────────────────────┘
                              │
                        ┌─────▼─────┐
                        │  publish  │
                        └───────────┘
```

`package-macos` needs **both** `verify` and `verify-macos` (`needs: [verify,
verify-macos]`) — it is the only packaging job with two independent parents, since it
sits at the point where the Linux and macOS verification paths converge. Every other
packaging job needs only `verify`, directly or transitively through `build-binary`.
The diagram omits the direct `verify → package-macos` edge for readability; the `needs:`
list above is the source of truth.

`release.yml` also takes a `dry_run` input on manual dispatch: with it set,
every job but `publish` runs (see the runbook's **Rehearse the Release**).

`publish` uses `!cancelled()` plus explicit per-dependency result checks rather than
relying on `needs:` alone:

```yaml
needs: [verify, package-linux, package-macos, package-deb, build-rpm, prepare-aur]
if: >-
  ${{ !cancelled()
  && needs.verify.result == 'success'
  && needs.package-linux.result == 'success'
  && needs.package-macos.result == 'success'
  && needs.package-deb.result != 'failure'
  && needs.build-rpm.result != 'failure'
  && needs.prepare-aur.result != 'failure'
  && inputs.dry_run != true }}
```

A **skipped** dependency would otherwise skip `publish` too, and the stable-only jobs
are skipped on every pre-release tag. Jobs that always run are checked with
`== 'success'`; jobs that may legitimately be skipped are checked with `!= 'failure'`.

**When adding a packaging job, add it to both `needs:` and this `if:`.** Adding it to
`needs:` alone does not gate the release.

## Platform Support Tiers

Linux and macOS are both **Tier 1**: a failure is meant to block a PR merge, and does
abort release publication.

The two halves are enforced by different mechanisms, and only one is live today:

| Gate | Linux (`Verify`) | macOS (`Verify (macOS)`) |
|------|------------------|--------------------------|
| Aborts release publication | ✅ live — `publish` requires `package-linux` | ✅ live — `publish` requires `package-macos` |
| Blocks a PR merge | ✅ live on `main` (required context) | ⏳ pending branch protection |

Release publication is gated for both: `publish` names each packaging job in its
`needs:` *and* its `if:` expression (see the job graph above). Merge blocking, by
contrast, is **branch protection** — a repository setting, not a workflow. `main`
currently requires only the `Verify` context, and the develop lines are unprotected, so a
red `Verify (macOS)` is visible but not merge-blocking. Requiring it is still to do now
that the macOS port has merged. See
[Status Checks and Branch Protection](#status-checks-and-branch-protection).

| Platform | Arch | CI runner | Notes |
|----------|------|-----------|-------|
| Linux | x86_64 | `ubuntu-latest` (hosted fallback) | Primary development platform |
| macOS | arm64 (Apple Silicon) | `macos-15` (hosted fallback) | Intel is untested and not built |

macOS is Apple Silicon only. GitHub does offer native Intel runners
(`macos-15-intel`), but no maintainer flight-tests XEarthLayer on an Intel Mac, and a
blocking gate on unvalidated hardware is worse than no gate.

The macOS runner is pinned to `macos-15`, not `macos-latest`. That label has moved
across both OS versions and CPU architectures; with a pinned `fuse3` fork and an
ISPC-backed encoder, a silent bump would surface as an unexplained failure on an
unrelated PR.

**macOS jobs install no dependencies.** The pinned `fuse3` fork is pure Rust — no
`build.rs`, no `pkg-config`, no `cc` — and `xearthlayer/build.rs` already emits `-lc++`
on macOS. macFUSE is required only at runtime.

**macOS links warning-free** only because `intel_tex_2` is pinned to a fork
(`samsoir/intel-tex-rs-2`, branch `macos-platform-load-command`) whose prebuilt Darwin
ISPC kernel objects were re-linked with `ld -r -platform_version` to carry
`LC_BUILD_VERSION`. The 0.5.0 crate's kernels come from ISPC 1.20.0, which emitted no
platform load command, and Xcode's linker has warned about that on every link since
15.1. Upstream can regenerate with ISPC 1.26 or later (`--darwin-version-min`); when a
release does, drop the pin.

**macOS binaries are signed and notarized** on every channel. `package-macos` imports
the Developer ID identity into a per-job keychain, runs
`scripts/macos/sign-and-notarize.sh` on both binaries, and deletes the keychain (the
scripts name that keychain through `MACOS_KEYCHAIN`, because the house Macs' job
processes ignore the user keychain search list), all
gated on the signing secrets being present so a fork still gets an unsigned tarball.
With the Developer ID Installer identity also present it then runs
`scripts/macos/build-pkg.sh` once per product to build, sign, notarize and staple an
installer package (`<product>-vX.Y.Z-arm64-macos.pkg`) that installs `/usr/local/bin/<product>`.
The certificate, the notary key, the secrets and their renewal are in
[macos-signing-runbook.md](macos-signing-runbook.md).

## Release Channels

| Channel | Tag | GitHub Release | Assets |
|---------|-----|----------------|--------|
| Stable | `vX.Y.Z` | Latest | Linux tarball, macOS tarball and installer package, `.deb`, `.rpm`, `aur-package.zip` (built with `makepkg`), Homebrew `xearthlayer` cask |
| Pre-release | `vX.Y.Z-dev.N`, `-alpha.N`, `-beta.N`, `-rc.N` | Pre-release, never "Latest" | Linux tarball, macOS tarball and installer package, Homebrew `xearthlayer@prerelease` cask |

`verify` classifies the tag and emits a `prerelease` output; `package-deb`,
`build-rpm` and `prepare-aur` are gated on it. The AUR is not pushed to: the
package is the release asset `aur-package.zip`, which Arch users unpack and build
with `makepkg`.

Every channel carries `xearthlayer-publish` as well, as its own artifact (#284): a
second tarball on Linux and macOS, a second `.deb` from `xearthlayer-publish/Cargo.toml`'s
cargo-deb metadata, an RPM subpackage from the same spec, and a split package from the
one PKGBUILD (`pkgbase=xearthlayer`, two `pkgname`s). `build-binary` produces both
binaries in one build and the glibc floor check runs on each. The publisher is not a
dependency of the runtime package on any channel; the meta-package relationship is #146.

**Why those three are stable-only — do not "fix" this.** It is not policy, it is a
format constraint. RPM uses `-` to delimit `Version` from `Release`, so
`Version: 0.5.0-dev.1` is malformed. Arch's `pkgver` forbids hyphens outright. Neither
can represent a pre-release version at all. Tarballs have no such constraint, which is
why both ship on every channel.

**Portability of the release binaries.** The Linux binaries must run on glibc 2.34
(`GLIBC_FLOOR` in `release.yml`: Ubuntu 22.04, Debian 12, RHEL 9) and on every x86_64
CPU. PR CI builds on a newer glibc, so two rules hold the line before `make glibc-floor`
and release CI do. `clippy.toml` disallows `f64::hypot` and `f32::hypot`, which link
`hypot@GLIBC_2.35` and `hypotf@GLIBC_2.35` (0.5.1-beta.1's first tag failed the floor
on it): write `(dx * dx + dy * dy).sqrt()`, and add any other method that links a newer
symbol there.
Never set `target-cpu` (in `RUSTFLAGS` or `.cargo/config.toml`): flate2's `zlib-rs`
picks AVX2, SSE or NEON at run time, and the packaged binary must run on every CPU.

## Status Checks and Branch Protection

`main` requires the status check context **`Verify`** — an exact string match.

This constrains the pipeline's shape. GitHub Actions names matrix jobs
`Verify (ubuntu-latest)`, `Verify (macos-15)`. Converting the `verify` job to a matrix
would mean the required context `Verify` never reports again, and **merges to `main`
would hang forever** waiting for a check that no longer exists.

That is why macOS is a separate, explicitly-named job rather than a matrix dimension.
Never rename or matrix-ify `verify`.

Required contexts:

| Branch | Required checks |
|--------|-----------------|
| `main` | `Verify` |
| `develop/*` | None today; `Verify` and `Verify (macOS)` planned |

## What CI Cannot Verify

Some behaviour CI does not test. Know the gaps.

**macFUSE mounts.** macFUSE mounts through its FSKit extension, which a user must
turn on in System Settings (File System Extensions, "macFUSE (local)"). GitHub's
hosted runners permit no such approval, and no workflow runs the external tests on
the house Macs either, so CI **compiles** `xearthlayer/tests/macfuse_smoke.rs`, which
catches API and type breakage under `-Dwarnings`, but never **runs** it. It is an
external test for this reason. `make verify-macos` runs it on a maintainer's Mac, one
test at a time.

**Live FUSE mounts on Linux** are equally uncovered: `make verify` runs the unit
tests only, so every test of another tier is skipped on both platforms. Release CI
adds the system tests (`make verify-release`). The tiers and their targets are
specified in `docs/dev/design-principles.md` "Testing Strategy".

The human gates that close these holes:

| Command | Covers | When |
|---------|--------|------|
| `make verify` | format check, clippy, the unit tests (library, `tests/`, doc tests), the release script tests | Every commit; both CI platforms |
| `make verify-release` | `make verify` plus the system tests | Every release tag, pre-release and final; both CI platforms (`release.yml`) |
| `make verify-macos` | `make verify` plus live macFUSE mount tests | Before promoting a release to stable, on real Apple Silicon |
| `make check-casks` | The four Homebrew casks through `brew style` and `brew audit --strict` (CI runs it too) | After changing a cask template, on a Mac with Homebrew |
| `make test-system` | The system tests alone (spawned tasks and threads, daemons, sockets, child processes, real waits) | Before tagging, to catch a failure before release CI does |
| `make test-external` | The external tests alone: GPU hardware, real providers, an X-Plane installation, macFUSE | Manually, on a machine that has them |
| `make test-measurements` | The measurements alone: timing and exhaustive runs, release build | Manually, on a quiet machine |

## Version Propagation

Five files carry the version. `make bump-version VERSION=<semver>` is the single tool
that updates them, and it writes **two different forms**:

| File | Form | Example for `0.5.0-dev.1` |
|------|------|---------------------------|
| `Cargo.toml` | Full semver | `0.5.0-dev.1` |
| `Cargo.lock` | Full semver | `0.5.0-dev.1` |
| `version.json` | Full semver | `0.5.0-dev.1` |
| `pkg/rpm/xearthlayer.spec` | Base version | `0.5.0` |
| `pkg/arch/PKGBUILD` | Base version | `0.5.0` |

The base form exists for the hyphen constraint described under Release Channels.

`version.json`'s RPM asset filename also embeds the Fedora release tag of the
`build-rpm` container (e.g. `fc44`). That image is pinned to the oldest Fedora the RPM
supports, never `fedora:latest`: the binary needs the glibc it was built against, so an
RPM built on a newer Fedora does not install on an older one. `bump-version` does not
read the workflow, so it reads the current tag back out of the existing `version.json`
and carries it forward into the new filename; raise the pin and the filenames together. If it cannot extract a valid `fcNN` tag — a missing or
malformed `.assets.rpm.filename` — it **aborts with an error** rather than silently
writing a corrupted filename. See the runbook's RPM 404 troubleshooting entry for the
scenario (a Fedora base-image upgrade) this guards against.

`version.json` `release_date` is **not** automated. Excluding it preserves a useful
invariant: running `make bump-version VERSION=<current>` on a synchronised tree
produces no diff, so the target doubles as a drift detector.

```bash
make bump-version VERSION=$(grep '^version' Cargo.toml | cut -d'"' -f2)
git diff --stat   # empty == all layers agree
```

Previews are bumped with `make bump-version` too (see the runbook's **Unstable /
Preview Release**), so every layer agrees on every branch and the drift check is
meaningful everywhere. `version.json` on a develop line is not user-facing: the update
checker and the website read the copy on `main`.

**Why drift once went unnoticed.** `release.yml` used to rewrite the RPM `Version:` at
build time and generate the AUR `PKGBUILD` from a heredoc, ignoring
`pkg/arch/PKGBUILD`, so `pkg/rpm/xearthlayer.spec` sat at `0.2.5` and
`pkg/arch/PKGBUILD` at `0.2.0` while CI published correct artifacts, and `make pkg-rpm`
quietly produced an RPM labelled `0.2.5`. Today the AUR job renders the PKGBUILD from
`pkg/arch/PKGBUILD` with `sed` (#222) and the RPM job builds from the spec, rewriting
only `Version:`; `make bump-version` and its idempotence check above keep both current.

## Homebrew Tap

macOS users install with `brew install --cask xearthlayer/tap/xearthlayer`, which
resolves to the repository named by `HOMEBREW_TAP_REPO` at the top of `release.yml`
(`XEarthLayer/homebrew-tap`). It is a cask, not a formula, for one deciding reason: a
formula cannot depend on a cask, and macFUSE is a cask. A cask can also refuse an
Intel Mac (`depends_on arch: :arm64`) with a clear message. Homebrew applies the
download quarantine to every cask artifact, unconditionally since Homebrew 7 removed
`--no-quarantine`, so the tap only works because the binaries are signed and notarized
(see [macos-signing-runbook.md](macos-signing-runbook.md)); an unsigned build installs
and is then killed on first exec. Since Homebrew 6, a non-official tap must be trusted
before its Ruby is loaded; installing by fully qualified name trusts that one cask,
which is why the documented command is the long form.

Four casks: one per channel for each binary the release ships, the runtime and the
publisher. The two casks of one binary declare a conflict with each other; the runtime
and the publisher install side by side. Only the runtime's casks depend on `macfuse`:
the publisher builds packages and never mounts anything.

| Cask | Tracks | Template |
|------|--------|----------|
| `xearthlayer` | stable `vX.Y.Z` tags | `pkg/homebrew/xearthlayer.rb.tmpl` |
| `xearthlayer@prerelease` | `-dev.N`, `-alpha.N`, `-beta.N`, `-rc.N` tags | `pkg/homebrew/xearthlayer@prerelease.rb.tmpl` |
| `xearthlayer-publish` | stable `vX.Y.Z` tags | `pkg/homebrew/xearthlayer-publish.rb.tmpl` |
| `xearthlayer-publish@prerelease` | `-dev.N`, `-alpha.N`, `-beta.N`, `-rc.N` tags | `pkg/homebrew/xearthlayer-publish@prerelease.rb.tmpl` |

**Nothing in the tap is edited by hand.** The `publish` job's last step, *Update
Homebrew tap*, renders both binaries' templates for the tag's channel with
`scripts/homebrew/render-cask.sh <product> <channel> ...`, taking each SHA-256 from the
macOS tarball artifact it has just uploaded, and pushes both files to the tap in one
commit with `HOMEBREW_TAP_TOKEN`. The
render script refuses a stable version into the pre-release cask and vice versa, so a
misclassified tag cannot cross channels. The step runs after the release is public: a
failure marks the run red but un-publishes nothing, and the remedy is to run the
script by hand against the published tarball and push the result. Without the token
the step skips with a notice.

The tap repository carries its own `Audit` workflow on every push: `brew style`,
`brew audit --cask --online --strict`, and an install of each cask on a `macos-15`
runner followed by `--version` of the binary that cask installs. That install goes
through Homebrew's quarantine, so it fails for a release that was not notarized. The
pre-release casks exclude one audit, `github_prerelease_version`, which rejects any
version whose GitHub release is marked pre-release; tracking those is their purpose.

**The casks are checked before the release is published.** The tap's audit runs only
after `publish` has pushed, in another repository, and nothing in the release run
looks at its result: 0.5.1-beta.3 and beta.4 published casks it rejected, because a
newer Homebrew had started applying RuboCop's `Layout/LineLength` (118 characters) to
cask comments, and the stable templates' header comment carried the rendered
SHA-256. So `scripts/homebrew/check-casks.sh` (`make check-casks`) renders all four
templates, the stable ones at the version's base and the pre-release ones at the
version, into a scratch tap of its own name, one per run (`xel-check/casks-<id>`, so
a maintainer's installed `xearthlayer/tap` is never touched and two runs on one Mac
never share a tap), and runs the tap's `brew style` and
`brew audit --cask --strict` on them, without `--online`. It is a step of the
`Verify (macOS)` job in `ci.yml`, `release-test.yml` and `release.yml`, so a template
change or a new Homebrew rule fails a pull request, and on a tag it fails
`verify-macos` and with it `package-macos` and `publish`, before anything is public.
The online audits (the download, the GitHub release) and the install smoke test still
run only in the tap, since they need the published release. `make test-scripts` also
checks every rendered line against the 118-character limit on Linux, as RuboCop
counts it (a line made long only by a URI running to its end is allowed), and
template comments never name the placeholders, which the renderer would substitute.

To test a cask change locally before a tag exists, render into a checkout of the tap,
link the checkout under `$(brew --repository)/Library/Taps/xearthlayer/homebrew-tap`
(the audit workflow does the same), `brew trust xearthlayer/tap`, and run `brew style`,
`brew audit` and `brew install --cask --skip-cask-deps` against it. `brew style --fix` is the authority on stanza order (`depends_on arch`, `cask`,
`macos`), but run it on the cask files only, never on the tap as a whole: pointed at
the tap it also runs rubocop's Markdown plugin over `README.md`, and its autocorrect
has rewritten that file with its own markers. The tap's audit styles `Casks/*.rb`
alone for the same reason.

The stable casks start at `v0.5.0`; the `0.4.x` line had no macOS build.

## Secrets and External Repositories

| Secret | Used by | Notes |
|--------|---------|-------|
| `GITHUB_TOKEN` | `release.yml` | Automatic; creates the release and uploads assets |
| `APPLE_DEVELOPER_ID_P12`, `APPLE_DEVELOPER_ID_P12_PASSWORD` | `release.yml` | Developer ID Application identity (base64 `.p12`) and its password. Absent, `package-macos` ships an unsigned tarball |
| `APPLE_DEVELOPER_INSTALLER_P12`, `APPLE_DEVELOPER_INSTALLER_P12_PASSWORD` | `release.yml` | Developer ID Installer identity (base64 `.p12`) and its password. Absent, no installer packages are built (a `::notice::` says so) |
| `APPLE_NOTARY_KEY_P8`, `APPLE_NOTARY_KEY_ID`, `APPLE_NOTARY_ISSUER_ID` | `release.yml` | App Store Connect API key for `notarytool`. Required once the certificate is set. See [macos-signing-runbook.md](macos-signing-runbook.md) |
| `WEBSITE_DISPATCH_TOKEN` | `website-sync.yml` | 90-day PAT. **Expiry is silent** — the website then lags by up to 24h until the daily fallback cron runs |
| `HOMEBREW_TAP_TOKEN` | `release.yml` | Fine-grained PAT, *Contents: read and write* on the tap repository only. Absent, the tap is not updated (notice). Expired, the push fails and the run goes red after the release is public |

### The `version.json` contract

`version.json` on `main` is the interface to `samsoir/xearthlayer-website`. The website's
`sync-version.yml` fetches it, extracts specific keys with `jq`, and rewrites its own
`data/release.json`.

It reads `deb`, `rpm`, `tarball`, `macos_tarball`, `macos_pkg` and `aur` and ignores
everything else. Adding a key is therefore safe, but a new asset will not appear on the
website until that workflow is taught to read it. The publisher's `publish_*` keys are
carried and not read.

Website updates fire on a push to `main` that changes `version.json`, gated on the
commit message indicating a `release/*` branch merge — so merging a release PR is what
triggers the site, not the release workflow itself.
