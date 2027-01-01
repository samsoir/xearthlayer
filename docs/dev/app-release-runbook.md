# Application Release Runbook

This runbook documents the complete workflow for releasing new versions of XEarthLayer, including the golden path and troubleshooting for common issues.

## Overview

Releases are automated via GitHub Actions when a version tag (`v*`) is pushed. The workflow:
1. Runs `make verify-release` (format, lint, the unit tests, the script tests and the system tests) on Linux and macOS
2. Builds the release binaries once (`xearthlayer` and `xearthlayer-publish`, which
   ships as its own artifact on every channel; see #284)
3. Packages for multiple platforms (Linux tarball, macOS tarball and installer package,
   Debian, RPM, AUR) — the Debian/RPM/AUR packages are **stable releases only**;
   pre-release tags ship the tarballs and the macOS installer packages
4. Creates a GitHub Release with all assets — a **pre-release** (not marked "Latest")
   for unstable tags (`-dev.N` / `-alpha.N` / `-beta.N` / `-rc.N`), a normal release
   for stable `X.Y.Z` tags
5. For **stable** releases only: when the `release/*` PR is merged to `main`,
   `website-sync.yml` reads `version.json` and notifies the website

XEarthLayer runs a stable line on `main` and two unstable lines: a maintenance line
(`develop/0.5.3`) and a next-minor line (`develop/0.6.0`). The **Stable Release** golden
path below is the common case; **Unstable / Preview Release**, **Hotfix Release**, and
**Promoting a Develop Line to Stable** follow it.

> For how the pipeline itself is structured — the job graph, platform tiers, status
> checks and version propagation — see [CI/CD Pipeline](cicd.md). This runbook is the
> procedure; that document is the system.

## Branch Model & Release Channels

XEarthLayer has three long-lived branches on two channels:

| Channel | Branch | Version | Example | GitHub Release | Assets | version.json / website |
|---------|--------|---------|---------|----------------|--------|------------------------|
| **Stable** | `main` | `X.Y.Z` | `0.5.2` | Latest | Linux + macOS tarballs, macOS `.pkg`, `.deb`, `.rpm`, AUR; each for `xearthlayer` and `xearthlayer-publish`; Homebrew casks updated | ✅ updated |
| **Unstable**, maintenance | `develop/0.5.3` | `X.Y.Z-dev.N` | `0.5.3-dev.0` | Pre-release (`--latest=false`) | Linux + macOS tarballs and macOS `.pkg`, for both binaries; the `@prerelease` casks updated | ❌ skipped |
| **Unstable**, next minor | `develop/0.6.0` | `X.Y.Z-dev.N` | `0.6.0-dev.0` | Pre-release (`--latest=false`) | Linux + macOS tarballs and macOS `.pkg`, for both binaries; the `@prerelease` casks updated | ❌ skipped |

The maintenance line takes fixes and minor updates to the current release. The next-minor
line takes new features and breaking changes. The milestone on an issue names its line.

As a develop line matures toward release, the pre-release identifier progresses
`-dev.N` → `-alpha.N` → `-beta.N` → `-rc.N`, and finally drops the suffix when the branch
is promoted to a stable `X.Y.Z` on `main`. All four pre-release forms are treated
identically by the release workflow (published as GitHub pre-releases, with the
tarballs and the macOS installer packages only).

```
main (stable, v0.5.x)
  │
  ├── develop/0.5.1 (maintenance)
  │     ├── bugfix/* ──PR──▶ develop/0.5.1
  │     ├── ──tag──▶ v0.5.1-dev.N · -alpha.N · -beta.N · -rc.N     # optional preview
  │     └── release/0.5.1 ──PR──▶ main ──tag──▶ v0.5.1             # patch
  │                                 │
  │                                 └─ then: merge main forward into develop/0.6.0,
  │                                          branch develop/0.5.2 from main
  │
  └── develop/0.6.0 (next minor)
        ├── feature/* ──PR──▶ develop/0.6.0
        ├── ──tag──▶ v0.6.0-dev.N · -alpha.N · -beta.N · -rc.N     # preview
        └── release/0.6.0 ──PR──▶ main ──tag──▶ v0.6.0             # promote
```

**Changes flow forward.** A fix lands on the maintenance line, reaches `main` through a
`release/*` branch, and is then forward-merged from `main` into the next-minor line:

- `develop/0.6.0` is **never** merged into the maintenance line (`develop/0.5.3`) or
  `main`. It reaches `main` only by promotion through a `release/*` branch (see
  **Promoting a Develop Line to Stable**). This keeps `main` releasable at any moment
  and keeps unfinished features out of a patch release.
- A develop line is never merged directly into `main`, because `website-sync.yml` needs a
  `release/*` merge.
- A fix that the next-minor line needs before the next patch ships may be merged from
  the maintenance line (`develop/0.5.3`) into `develop/0.6.0` early, keeping
  `develop/0.6.0`'s side of every version-carrying file. Never cherry-pick it, so the
  later forward-merge stays clean.

**After every stable release:**

1. Forward-merge `main` into every remaining develop line (see **Forward-merge into
   develop**).
2. Branch the next maintenance line from the release merge commit, for example
   `develop/0.5.2` after `v0.5.1`, bump it to `0.5.2-dev.0`, and create its milestone.
3. Delete the develop line that was just released once its replacement is green. A minor
   release also needs a new next-minor line: `v0.6.0` opens `develop/0.6.1` and
   `develop/0.7.0`.
4. Close the release's milestone, and update the branch names in `CONTRIBUTING.md`,
   `docs/dev/cicd.md` and this runbook.

> **Version collision with the maintenance line.** The maintenance line reserves the
> immediate next patch number, so an urgent **Hotfix Release** cut from `main` cannot
> claim that number too. Either fold the fix into the maintenance line and release it
> (preferred, unless the line holds something not ready to ship), or give the hotfix the
> number and re-target the line: the hotfix ships `0.5.1`, and `develop/0.5.1` is renamed
> `develop/0.5.2` and bumped.

## Prerequisites

- Write access to the repository
- `gh` CLI authenticated (`gh auth status`)
- `jq` installed — `make bump-version` hard-fails without it
- Clean working tree on the branch you're releasing from: `main` for a hotfix, the develop
  line for a stable promotion or an unstable preview

## Stable Release (Golden Path)

> These are the steps every stable `X.Y.Z` release shares. Step 1 and Step 2 as written
> cut from `main`, which is a hotfix; a normal release starts at **Promoting a Develop
> Line to Stable**, which cuts from the develop line and joins here at Step 4. For an
> unstable preview, see **Unstable / Preview Release**.

### Step 1: Prepare the Release

```bash
# Ensure you're on main and up to date
git checkout main
git pull origin main

# Verify everything passes: verify plus the system tests, as release CI runs them
make verify-release

# Build the Linux release the way release.yml does (ubuntu:22.04 container)
# and check its glibc floor. PR CI builds on a newer glibc and never runs this.
make glibc-floor
```

### Step 2: Update Version, Changelog, and version.json

```bash
# Update every version-carrying file in one step
make bump-version VERSION=X.Y.Z
#   Full semver  -> Cargo.toml, Cargo.lock, version.json
#   Base version -> pkg/rpm/xearthlayer.spec, pkg/arch/PKGBUILD
#   (RPM and Arch version fields cannot contain a hyphen — see docs/dev/cicd.md)

# Then by hand — bump-version deliberately leaves these alone:
# - version.json: release_date
#   Leaving it manual keeps `make bump-version VERSION=<current>` a no-op, so
#   re-running it doubles as a drift check.
# - CHANGELOG.md:
#   - Add new version header: ## [X.Y.Z] - YYYY-MM-DD
#   - Document all changes under Added/Changed/Fixed/Removed
#   - Update comparison links at bottom
```

> **⚠ RPM filename drift:** The RPM asset name embeds the Fedora release the
> `build-rpm` job's container runs (e.g. `fc44`). That image is pinned to the
> oldest Fedora the RPM supports (`fedora:44`), because the binary needs the
> glibc it was built against: an RPM built on `fedora:latest` when that was
> Fedora 45 needed glibc 2.44 and would not install on Fedora 44 (found
> rehearsing 0.5.1). When you raise the pin, change `version.json`'s two RPM
> filenames in the same commit, or the published RPM won't match what
> `version.json` declares and the website resolves a 404 for the RPM
> download URL.
>
> Catch this **after** the release workflow publishes (Step 5) but
> **before** merging the release PR (Step 6). Compare:
>
> ```bash
> gh release view vX.Y.Z --json assets --jq '.assets[].name'
> ```
>
> against the filenames in your `version.json`. If the RPM filename differs,
> update `version.json` on the release branch and push the fix before
> merging — that way the corrected `version.json` lands on main in the same
> merge that the website-sync workflow consumes.

### Step 3: Create Release Branch and PR

> The branch **must** be named `release/X.Y.Z`. `website-sync.yml` only fires when the
> merge commit message contains `release/`, so any other prefix silently skips the
> website update.

```bash
# Create release branch
git checkout -b release/X.Y.Z

# Commit changes
git add Cargo.toml Cargo.lock CHANGELOG.md version.json \
        pkg/rpm/xearthlayer.spec pkg/arch/PKGBUILD
git commit -m "Release vX.Y.Z"

# Push and create PR
git push -u origin release/X.Y.Z
gh pr create --base main --title "Release vX.Y.Z" --body "Release vX.Y.Z"
```

### Rehearse the Release

Before tagging (Step 4), rehearse the pipeline from the release branch, against an existing stable tag (e.g. v0.5.1; with a pre-release tag the stable-only jobs are skipped, so the rehearsal is partial):

```bash
gh workflow run release.yml --ref <branch> -f tag=v0.5.1 -f dry_run=true
```

Every job runs except Publish Release. The jobs check out the dispatched ref, so a
rehearsal builds that ref's code under the named tag's label: it rehearses the
pipeline, not the tag's code: the deb and the other artifacts carry the dispatched branch's Cargo version, not the tag's. Check:

- every job but Publish Release is green;
- the runner names in the logs are the house runners (or GitHub's, if
  `HOMELAB_RUNNERS` is off);
- on the macOS artifacts, `codesign -dv` shows the Developer ID identity;
- on the `.pkg`, `spctl -a -t install` accepts it and `xcrun stapler validate`
  passes.

### Step 4: Wait for CI, Then Create Tag

**IMPORTANT**: Create the tag BEFORE merging the PR to avoid version.json push conflicts.

```bash
# After CI passes on the PR, create and push the tag
git tag vX.Y.Z
git push origin vX.Y.Z
```

### If the Homelab Is Down

Cancel the stuck run first (`gh run cancel <run-id>`, then `gh run view <run-id>`
shows it cancelled): its jobs stay queued for the house labels and would run
`publish` when the homelab returns. Then turn the variable off
(`gh variable set HOMELAB_RUNNERS --body off`; `--body on` to return) and start a
fresh run on GitHub's runners: `gh workflow run release.yml --ref vX.Y.Z -f tag=vX.Y.Z`. Do not
rely on rerunning a run that was queued for the house runners: `runs-on` is
evaluated when a run starts, so only a new run picks the hosted runners.

### Step 5: Monitor Release Workflow

```bash
# Watch the release workflow
gh run watch --repo samsoir/xearthlayer

# Expected jobs (all should succeed):
# ✓ Verify (~4-5 min)
# ✓ Verify (macOS) (~5 min)
# ✓ Build Release Binary (~6 min)
# ✓ Prepare AUR Package (~10-15 min, see note below)
# ✓ Build RPM Package (~7-8 min)
# ✓ Package Linux Binary (~15 sec)
# ✓ Package macOS Binary (~8-10 min, includes signing and notarization)
# ✓ Package Debian Package (~1 min)
# ✓ Publish Release (~30 sec; its last step pushes the Homebrew cask for the tag's channel)
```

> **Prepare AUR Package is a real build, and the AUR is not pushed to.** It runs in an `archlinux:base-devel`
> container and compiles the package with a stock `makepkg.conf`, which has LTO
> enabled. That is deliberate: it is the only check that proves the shipped
> PKGBUILD actually links, after `options=(!lto)` went missing and broke every
> Arch-family build (issue #222). The step also derives `.SRCINFO` from the
> PKGBUILD via `makepkg --printsrcinfo`, so the two cannot drift.
>
> Nothing pushes to the AUR: the package is the release asset `aur-package.zip`,
> built locally with `makepkg`.
>
> The job is release-blocking — `publish` requires `prepare-aur != failure` — so a
> transient pacman-mirror failure stops the release. Recover with
> `gh run rerun <run-id> --failed`; the tag is immutable and safe to re-run.

The macOS timings were measured on the first macOS release, `v0.5.0-dev.2`
(2026-10-21): a preview took about 11.5 minutes end to end.

> **Releases are immutable.** The repository has GitHub's immutable releases on:
> once a release is published its assets cannot be replaced, and its tag can never
> be reused, even after the release is deleted. A broken published release is fixed
> by the next identifier, never by re-uploading.

### Step 6: Reconcile Asset Filenames, Then Merge PR

**CRITICAL**: Only merge the PR AFTER the release workflow completes successfully.

```bash
# Verify release was published, capture asset names
gh release view vX.Y.Z --json assets --jq '.assets[].name'
```

**Compare the published asset names against `version.json` filenames.** The
RPM in particular can drift when CI's Fedora base image upgrades (e.g.
`fc43` → `fc44`). If anything is mismatched:

```bash
# On the release branch, fix version.json to match the actual filenames
git checkout release/X.Y.Z
# edit version.json
git add version.json
git commit -m "Release vX.Y.Z: align version.json asset filenames with built artifacts"
git push
# wait for CI green on the new commit
```

This must happen **before merge** so the corrected `version.json` lands on
main with the merge SHA the website-sync workflow consumes. If you discover
the drift after merge, you'll need a follow-up PR.

```bash
# Merge the PR
gh pr merge --merge --delete-branch
```

### Step 7: Verify Website Updated

```bash
# version.json is now on main (merged with the release PR)
# Verify it shows the correct version:
gh api repos/samsoir/xearthlayer/contents/version.json --jq '.content' | base64 -d | jq .version

# Verify website shows new version (may take 1-2 minutes for CDN)
curl -s https://xearthlayer.app | grep -o 'v[0-9]\+\.[0-9]\+\.[0-9]\+'
```

## CHANGELOG Convention

`CHANGELOG.md` keeps a single `## [Unreleased]` section at the top ([Keep a
Changelog](https://keepachangelog.com/) format), under the usual
Added / Changed / Fixed / Removed groups.

**Substantial work writes its own entry, in its own PR.** Since 2026-09-07 a
PR that changes something a user will notice, or builds a framework or
subsystem worth reconstructing later, adds its entry under `## [Unreleased]`
as part of the change. A typo fix or a lint change still needs none.

The changelog still describes *the product's* history rather than the
repository's. One user-visible fix that took two PRs to land is **one** entry:
the follow-up PR edits the first entry rather than adding a second. At release
cut, read the whole `[Unreleased]` section once against the PRs merged since
the last release tag, and merge or correct entries where the history only made
sense in hindsight:

```bash
git log v<last>..HEAD --merges --oneline    # the PRs the section should cover
```

- Entries accumulate under `## [Unreleased]` across the development cycle,
  including across multiple previews.
- Cutting a **preview** (`-alpha.N`, etc.) does **not** move entries out of
  Unreleased — previews are snapshots of in-progress work.
- Only a **stable release** (a normal `X.Y.Z`, a hotfix, or a `develop`
  promotion) moves the accumulated entries under a dated
  `## [X.Y.Z] - YYYY-MM-DD` heading and starts a fresh, empty `## [Unreleased]`.

Write entries from the reader's side — what changed for someone running the
software, and why it matters — not a restatement of the diff.

## Unstable / Preview Release

Preview releases are cut from either develop line and published as GitHub **pre-releases**.
They deliberately skip the stable end-user surfaces: no change to `version.json` on `main`, no website
notification, no package library, and no `.deb`/`.rpm`/AUR artifacts. Only the tarballs
and the macOS installer packages are published, for both binaries, so testers grab the
binary directly from the release (or the `@prerelease` Homebrew cask). The
stable line on `main` stays authoritative for everything user-facing.

### What differs from a stable release

| | Stable | Preview |
|---|--------|---------|
| Branch | `main` | `develop/0.5.3` or `develop/0.6.0` |
| Version | `X.Y.Z` | `X.Y.Z-dev.N` (`-alpha`/`-beta`/`-rc`) |
| Assets | Linux + macOS tarballs, macOS `.pkg`, `.deb`, `.rpm`, AUR; each for `xearthlayer` and `xearthlayer-publish`; Homebrew casks updated | Linux + macOS tarballs and macOS `.pkg`, for both binaries; the `@prerelease` casks updated |
| GitHub Release | Latest | Pre-release, `--latest=false` |
| `version.json` / website | updated | untouched |
| Release PR / merge | yes (`release/*` → `main`) | none — lives on `develop` |

The release workflow auto-detects the pre-release suffix (`-dev`/`-alpha`/`-beta`/`-rc`)
in the tag and: (a) marks the GitHub Release `--prerelease --latest=false`, and (b) skips
the `.deb`/`.rpm`/AUR jobs. `website-sync.yml` never fires because it only triggers on a
`release/*` merge to `main`, which a preview never performs.

### When the identifier is bumped

A develop line always carries the **next** unreleased identifier, not the last
released one. The bump happens immediately *after* a preview ships, not as part
of cutting the next one, so a binary built from `develop` never falsely claims
to be a tag that testers already hold.

Practical consequence: at cut time the version in `Cargo.toml` is normally
already correct. Verify it rather than bumping it, or the identifier advances
twice and an increment is silently skipped.

### Identifier progression

Increment the trailing number within a stage, then advance the stage as the
line matures. Never reuse an identifier — a tag is immutable once testers have
it.

```
0.6.0-alpha.1 → alpha.2 → … → beta.1 → beta.2 → … → rc.1 → … → 0.6.0
```

`-dev.N` is for throwaway internal snapshots; use `-alpha.N` onwards for
anything handed to testers.

### Release notes

The workflow prefers a hand-written notes file for the exact tag:

```
.github/release-notes/v0.6.0-alpha.1.md
```

If that file exists it becomes the release body verbatim. Otherwise the
workflow falls back to extracting the matching `## [VERSION]` section from
`CHANGELOG.md`, and failing that to the bare string `Release <tag>`.

**Previews should always ship a notes file.** A preview's audience needs
tester-facing guidance — what to look at, what noise to ignore, how to report,
which log line carries the evidence — and none of that belongs in the product
changelog. `## [Unreleased]` will never match a preview version anyway, so
without a notes file a preview publishes as a one-line body.

A stable release may ship a notes file or fall through to the CHANGELOG extraction.
`v0.5.0` shipped one because it is a large release with an upgrade path to explain.

### Steps

```bash
# 1. On the develop line, ensure it's current (`main` forward-merged in, see Hotfix).
#    The examples use develop/0.6.0.
git checkout develop/0.6.0
git pull origin develop/0.6.0

# 2. Verify Cargo.toml already carries the identifier being cut (the line is bumped
#    after each preview ships, see When the identifier is bumped); if not, bump every
#    version-carrying file to it (increment N per stage: alpha.1, alpha.2, ...;
#    advance to -beta/-rc as the line matures)
grep '^version' Cargo.toml
make bump-version VERSION=0.6.0-alpha.N   # only if it does not
```

`make bump-version` is safe for a preview. It writes the full version to
`Cargo.toml`, `Cargo.lock` and `version.json`, and only the base version
(`0.6.0`) to `pkg/rpm/xearthlayer.spec` and `pkg/arch/PKGBUILD`, whose version
fields cannot contain a hyphen. `version.json` on a develop line is not a
user-facing surface: the update checker and the website both read the copy on
`main`, which a preview never touches.

> **Semver orders pre-release labels alphabetically.** `0.6.0-alpha.1` sorts
> *below* `0.6.0-dev.2`, and Cargo reports the bump as a downgrade. That is
> harmless, because nothing compares two previews of the same line, but it is
> why `-dev.N` must never be handed to testers once `-alpha.N` exists.

```bash
# 3. Read CHANGELOG "Unreleased" against the PRs merged since the last release
#    tag (see CHANGELOG Convention above). Do NOT date a section for a preview.

# 4. Write the tester-facing notes for this exact tag
#    .github/release-notes/v0.6.0-alpha.N.md

# 5. Verify, commit, and push on develop. make glibc-floor builds the Linux
#    release in release.yml's ubuntu:22.04 container and applies its glibc floor
#    check, which no PR check runs; 0.5.1-beta.1 failed there (hypot@GLIBC_2.35).
make pre-commit
make glibc-floor
git add Cargo.toml Cargo.lock version.json CHANGELOG.md .github/release-notes/
git commit -m "chore(release): 0.6.0-alpha.N"
git push origin develop/0.6.0

# 6. Tag from develop and push — this triggers the release workflow
git tag v0.6.0-alpha.N
git push origin v0.6.0-alpha.N

# 7. Once the release is published, move the line to the next identifier
make bump-version VERSION=0.6.0-alpha.M   # M = N + 1
git add Cargo.toml Cargo.lock version.json
git commit -m "chore: bump version to 0.6.0-alpha.M"
git push origin develop/0.6.0
```

There is no release PR and no merge step: the preview lives entirely on its develop line.

> **Rehearse first when a release job has changed.** `release.yml` runs only on a
> tag push, so no PR check exercises it, and a tag handed to testers can never be
> reused. When a release job has changed since the last tag, or a platform is
> shipping for the first time, tag a throwaway `-dev.N` from the same commit
> first, verify its assets (on the target platform, downloaded the way testers
> will download them), then delete it with
> `gh release delete v<version>-dev.N --cleanup-tag --yes`. `v0.5.0-dev.2` did
> this for the first macOS tarball.

Confirm the binary agrees with the tag before announcing it — nothing in CI
cross-checks them, and the version testers paste into bug reports comes from
`Cargo.toml`, not from the tag:

```bash
xearthlayer --version   # must match the tag, e.g. 0.6.0-alpha.1
```

### Verify

```bash
# Confirm it is a pre-release (gh has no isLatest field; the list shows it)
gh release view v0.6.0-dev.N --json isPrerelease
# Expect: {"isPrerelease": true}

# Confirm the stable release is still "Latest"
gh release list --limit 5

# Confirm six assets were attached (no .deb/.rpm/AUR): a tarball for x86_64-linux
# and arm64-macos and an arm64-macos .pkg, for xearthlayer and xearthlayer-publish
gh release view v0.6.0-dev.N --json assets --jq '.assets[].name'

# Confirm the notes file was used, not the one-line fallback
gh release view v0.6.0-dev.N --json body --jq '.body' | head -5
```

## Hotfix Release

A hotfix ships an urgent patch to the **stable** line when it cannot wait for the
maintenance line, usually because that line holds something not ready to ship. See the
version collision note under **Branch Model & Release Channels** for which number it
takes. Mechanically it is a normal stable patch release, plus a mandatory forward-merge
into both develop lines so the fix is not lost when the next release ships.

### Release the patch on `main`

Cut the release branch from `main` and run the **Stable Release** golden path with a
`vX.Y.(Z+1)` version:

```bash
git checkout main && git pull origin main
git checkout -b release/X.Y.(Z+1)
# fix + tests (TDD), then:
#   make bump-version VERSION=X.Y.(Z+1)
#   by hand: version.json release_date, and the CHANGELOG entry
make pre-commit
```

Then follow the golden path from Step 3: PR `release/X.Y.(Z+1)` → `main`, wait for CI, tag
`vX.Y.(Z+1)` before merge, let the workflow publish, reconcile asset filenames, merge,
verify website.

> The release must flow through a `release/*` branch — `website-sync.yml` only fires when
> the merge commit message contains `release/`. Develop the fix on a `hotfix/*` topic
> branch first if you like, but land it via a `release/*` PR.

### Forward-merge into develop (required)

Once a release is merged to `main`, whether a hotfix or a promotion, carry it into every
remaining develop line. The example uses `develop/0.6.0`:

```bash
git checkout develop/0.6.0 && git pull origin develop/0.6.0
git merge --no-ff main          # bring the stable fix forward
# Cargo.toml will conflict on `version`: keep develop's 0.6.0-dev.N string, take the
# fix itself. Re-run cargo update -w if the lockfile needs it.
# version.json, pkg/rpm/xearthlayer.spec and pkg/arch/PKGBUILD will also conflict:
# main carries older stable version numbers than develop's -dev.N line. Resolution
# rule: keep develop's side for every version-carrying file; the incoming stable
# versions are older and would regress develop's packaging files. This self-heals at
# promotion, when `make bump-version` rewrites all five version-carrying files.
make pre-commit
git push origin develop/0.6.0
```

> **Why forward-merge, never back-merge.** `main` must stay releasable at any moment.
> Merging `develop/0.6.0` into `main` would drag unfinished work into a stable release;
> merging `main` into `develop/0.6.0` only adds already-shipped, already-tested fixes.

## Promoting a Develop Line to Stable

This is how a normal release reaches `main`, for the maintenance line and the next-minor
line alike. Promotion goes through a `release/*` branch (not a direct develop to `main`
merge) so `website-sync.yml`, which keys on `release/` in the merge commit message, fires
correctly. The next-minor line should progress through `-rc.N` first; a patch from the
maintenance line needs previews only when the change warrants them. The example promotes
`develop/0.5.1`:

```bash
# 1. Ensure main is merged into the line (a strict `main` requires it) and it is green
git checkout develop/0.5.1 && git pull origin develop/0.5.1
git merge --no-ff origin/main
make pre-commit

# 2. Cut the release branch from develop
git checkout -b release/0.5.1

# 3. Drop the pre-release suffix and finalize the stable surfaces:
make bump-version VERSION=0.5.1
#    Then by hand:
#    - version.json: release_date
#    - CHANGELOG.md: move "Unreleased" entries under ## [0.5.1] - YYYY-MM-DD
make pre-commit
git add Cargo.toml Cargo.lock CHANGELOG.md version.json \
        pkg/rpm/xearthlayer.spec pkg/arch/PKGBUILD
git commit -m "Release v0.5.1"

# 4. Push and open the promotion PR (base main, head release/0.5.1)
git push -u origin release/0.5.1
gh pr create --base main --title "Release v0.5.1" --body "Release v0.5.1"
```

From here follow the **Stable Release** golden path from Step 4 (tag `v0.5.1` before
merging, run the release workflow, reconcile assets, merge, verify website). Then run the
**After every stable release** list under **Branch Model & Release Channels**.

> **Merge the website after the sync.** Merging the release fires a sync that commits
> `data/release.json` to the website's `main`. A website PR open at that moment that also
> changes that file or `hugo.toml` will conflict; keep the PR's side, then run its syncs
> by hand. `v0.5.0` hit this.

> **The Homebrew tap audits after publish.** Check the tap's Audit run as well as the
> release run. It runs its install smoke test against the published casks, and a failure
> there does not fail the release. `v0.5.0` needed `brew trust xearthlayer/tap` added to
> the audit workflow.

## Release Workflow Architecture

See [CI/CD Pipeline — The Release Job Graph](cicd.md#the-release-job-graph) for the
job dependency graph and the `publish` gate, kept in step with the workflow itself.

## Troubleshooting

### Issue: "GH013: Cannot create ref due to creations being restricted"

**Symptoms:**
```
! [remote rejected] vX.Y.Z -> vX.Y.Z (refusing to create ref due to creations being restricted)
error: failed to push some refs
```

**Possible Causes:**
1. Repository rulesets blocking tag creation
2. GitHub internal state from a failed workflow with a draft release
3. Tag already exists (unlikely if you're getting this specific error)

**Diagnosis:**
```bash
# Check if tag exists
git ls-remote --tags origin | grep vX.Y.Z

# Check for existing releases
gh release view vX.Y.Z 2>&1

# Check repository rulesets
gh api repos/samsoir/xearthlayer/rulesets
```

**Solutions:**

1. **If a draft release exists for this tag:**
   ```bash
   gh release delete vX.Y.Z --yes
   git push origin vX.Y.Z
   ```

2. **If rulesets are blocking:**
   - Go to Settings → Rules → Rulesets
   - Add yourself as a bypass actor, or temporarily disable

3. **If the specific version is mysteriously blocked (GitHub internal state):**
   - Skip to the next version number
   - Update `Cargo.toml` and `CHANGELOG.md` to new version
   - Add a note in CHANGELOG: `> **Note**: vX.Y.Z was skipped due to a release infrastructure issue.`
   - Create tag with new version

**Prevention:**
- Always use draft releases when manually creating releases
- Delete draft releases before retrying with the same tag

---

### Issue: version.json Not Updated

**Symptoms:**
After merging the release PR, `version.json` on main still shows the old version.

**Cause:**
`version.json` was not updated on the release branch before the PR was created.

**Note:** As of v0.4.0, `version.json` is updated on the release branch alongside
`Cargo.toml` and `CHANGELOG.md`. It merges to main with the release PR — no
post-release automation needed.

**Solution:**
Update `version.json` on main via a PR:

```bash
git checkout main && git pull
git checkout -b chore/version-json-X.Y.Z
# Edit version.json with correct version, release_date, and asset filenames
git add version.json
git commit -m "chore: update version.json to X.Y.Z"
git push -u origin chore/version-json-X.Y.Z
gh pr create --title "chore: update version.json to X.Y.Z"
```

**Prevention:**
- Include `version.json` in Step 2 of the release process (alongside Cargo.toml and CHANGELOG.md)
- Asset filenames follow a predictable pattern: `xearthlayer-vX.Y.Z-...` (one build: GPU encoding is in every binary since 0.4.2)

---

### Issue: Website Not Updating

**Symptoms:**
- xearthlayer.app still shows old version after release
- Website workflow ran but pulled old version

**Possible Causes:**
1. `version.json` not updated (see above)
2. Website sync triggered before `version.json` was pushed
3. CDN cache delay

**Diagnosis:**
```bash
# Check version.json in repo (via API, bypasses CDN cache)
gh api repos/samsoir/xearthlayer/contents/version.json --jq '.content' | base64 -d | jq .version

# Check website workflow runs
gh run list --repo samsoir/xearthlayer-website --limit 5

# Check what version the website repo has
gh api repos/samsoir/xearthlayer-website/contents/data/release.json --jq '.content' | base64 -d | jq .version
```

**Solutions:**

1. **If version.json is correct but website has old version:**
   ```bash
   # Re-trigger website sync
   gh api repos/samsoir/xearthlayer-website/dispatches \
     -X POST \
     -f event_type=app-version-updated \
     -f 'client_payload[version]=X.Y.Z'

   # Watch the workflow
   gh run list --repo samsoir/xearthlayer-website --limit 1
   gh run watch --repo samsoir/xearthlayer-website
   ```

2. **If CDN is serving stale content:**
   - Wait 2-5 minutes for GitHub Pages CDN to propagate
   - Try accessing with cache-busting: `https://xearthlayer.app/?v=random`

---

### Issue: Release Workflow Failed

**Diagnosis:**
```bash
# View failed workflow
gh run list --workflow=release.yml --limit 5
gh run view <run-id> --log-failed
```

**Common Failures:**

1. **Verify step failed (tests/lint):**
   - Fix the issue locally
   - Delete the tag: `git push origin :refs/tags/vX.Y.Z`
   - Delete any draft release: `gh release delete vX.Y.Z --yes`
   - Push fixed code and new tag

2. **Package build failed:**
   - Check logs for specific error
   - Usually dependency issues in CI environment
   - The workflow is idempotent, so you can retry

3. **Upload failed:**
   - Network issues or GitHub API limits
   - Re-run the workflow: `gh run rerun <run-id>`

---

### Issue: RPM Download Returns 404 from Website

**Symptoms:**
- Website's RPM download link 404s while DEB / tarball / AUR work fine
- `version.json` declares `xearthlayer-X.Y.Z-1.fcNN.x86_64.rpm` but the
  published asset is named with a different `fcNN`

**Cause:**
The release workflow's RPM job runs in a Fedora container, and the asset
filename embeds the `fcNN` of that container. The image is pinned
(`fedora:44`) since 0.5.1; before, it was `fedora:latest`, which advanced
with each Fedora release (typically twice a year). If the pin is raised
without `version.json`, or `version.json` was authored against another
Fedora version, the declared filename diverges from the published artifact.

**Fix (post-release):**

```bash
# Find the actual RPM filename
gh release view vX.Y.Z --json assets --jq '.assets[] | select(.name | endswith(".rpm")) | .name'

# Update version.json on main via a fix-up PR
git checkout main && git pull
git checkout -b fix/version-json-rpm-fcNN
# edit version.json -> assets.rpm.filename
git add version.json
git commit -m "fix(version.json): align RPM filename with built fcNN"
git push -u origin fix/version-json-rpm-fcNN
gh pr create --title "fix(version.json): align RPM filename with built fcNN"
```

**Prevention:**
Reconcile asset filenames against `version.json` *after the release workflow
publishes* but *before merging the release PR* (Step 6). Catching it on the
release branch means the corrected `version.json` lands with the same merge
SHA the website-sync workflow consumes.

---

### Issue: Skipped Version Number

If you had to skip a version (e.g., v0.2.11 was blocked), document it properly:

```markdown
## [0.2.12] - 2026-01-10

> **Note**: v0.2.11 was skipped due to a release infrastructure issue.

### Added
- ...
```

Update the comparison links at the bottom of CHANGELOG.md:
```markdown
[0.2.12]: https://github.com/samsoir/xearthlayer/compare/v0.2.10...v0.2.12
```

## Quick Reference

### Release Checklist

- [ ] Working tree clean and up to date on the branch being released: the develop line for a promotion, `main` for a hotfix
- [ ] `make verify-release` passes (the unit and system tests; release CI runs it again on the tag)
- [ ] `make glibc-floor` passes (Linux release build in ubuntu:22.04, glibc floor 2.34)
- [ ] `#[allow(dead_code)]` reviewed (`git grep -n 'allow(dead_code)' -- '*.rs'`): each one still has a reason, or is removed
- [ ] First release of a year: copyright years bumped in all five places (see [CONTRIBUTING.md](../../CONTRIBUTING.md#license))
- [ ] `make bump-version VERSION=X.Y.Z` run — updates `Cargo.toml`, `Cargo.lock`, `version.json`, `pkg/rpm/xearthlayer.spec`, `pkg/arch/PKGBUILD`
- [ ] `version.json` `release_date` set by hand (`bump-version` deliberately leaves it)
- [ ] CHANGELOG.md updated with all changes
- [ ] Release branch created and PR opened
- [ ] CI passes on PR
- [ ] **macOS verification (required for stable promotion).** CI compiles the macFUSE
      smoke tests but never runs them: GitHub's hosted runners cannot approve macFUSE's
      FSKit extension, and no workflow runs the external tests on the house Macs. A
      maintainer with Apple Silicon hardware must run `make verify-macos` and post the
      output on the release PR. See
      [CI/CD Pipeline](cicd.md#what-ci-cannot-verify) for why this gap exists.
- [ ] Tag created and pushed (BEFORE merging PR)
- [ ] Release workflow completes successfully
- [ ] **Asset filenames reconciled against `version.json`** (RPM `fcNN` drift) — fix on release branch before merge if mismatched
- [ ] PR merged (AFTER workflow completes) — `version.json` lands on main with merge
- [ ] Website shows new version

### Key Commands

```bash
# Create and push tag
git tag vX.Y.Z && git push origin vX.Y.Z

# Watch release workflow
gh run watch

# Check release
gh release view vX.Y.Z

# Verify version.json
gh api repos/samsoir/xearthlayer/contents/version.json --jq '.content' | base64 -d

# Trigger website sync
gh api repos/samsoir/xearthlayer-website/dispatches \
  -X POST -f event_type=app-version-updated

# Delete tag (if needed to retry)
git push origin :refs/tags/vX.Y.Z
git tag -d vX.Y.Z

# Delete release (if needed to retry)
gh release delete vX.Y.Z --yes
```

## Workflow Files

The workflows and their triggers are listed in [CI/CD Pipeline](cicd.md#workflows).
The files a release depends on:

| File | Purpose |
|------|---------|
| `.github/workflows/release.yml` | Runs on the tag. Detects pre-release tags (`-dev`/`-alpha`/`-beta`/`-rc`) → GitHub pre-release, tarballs and macOS packages; stable tags → every package |
| `.github/workflows/release-test.yml` | The checks on pushes to a `release/*` branch |
| `.github/workflows/website-sync.yml` | Website notification (triggers on `release/*` merge to `main` — stable only) |
| `version.json` | Current version metadata for website |
| `CHANGELOG.md` | Release notes history |

## See Also

- [GitHub Releases Publishing](github-releases-publishing.md) - Package publishing workflow
- [CHANGELOG.md](../../CHANGELOG.md) - Version history
