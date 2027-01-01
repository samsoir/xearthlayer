# Contributing to XEarthLayer

Thanks for your interest in contributing to XEarthLayer! This guide covers everything you need to get started.

## Getting Started

### Prerequisites

- **Rust** via [rustup](https://rustup.rs/). The toolchain is pinned in `rust-toolchain.toml` (1.97.1 today); rustup installs it, with rustfmt and clippy, the first time you build in the checkout.
- **Linux** with FUSE3 support (`libfuse3-dev` on Debian/Ubuntu, `fuse3` on Arch), and a C++ toolchain (`build-essential` on Debian/Ubuntu, `gcc-c++` on Fedora)
- **or macOS** on Apple Silicon with the Xcode Command Line Tools; [macFUSE](https://macfuse.io) is needed only to run a mount, see [macOS](docs/macos.md)
- **X-Plane 12** (for integration testing)

### Setup

```bash
git clone https://github.com/samsoir/xearthlayer.git
cd xearthlayer
make init    # Installs rustfmt + clippy + git hooks
make build   # Debug build
make test    # Run the unit tests
```

The other test tiers (system, external, measurements) and their targets are described in [docs/dev/design-principles.md](docs/dev/design-principles.md) "Testing Strategy".

`make init` automatically installs the pre-commit hook (via `make setup-hooks`) which runs `make pre-commit` before every commit. You can re-run `make setup-hooks` at any time to reinstall the hook.

## Development Workflow

### Branching

XEarthLayer maintains three long-lived branches:

| Branch | Line | Version format | Purpose |
|--------|------|----------------|---------|
| `main` | Stable | `X.Y.Z` (e.g. `0.5.2`) | Production releases, what most users run. |
| `develop/0.5.3` | Maintenance | `X.Y.Z-dev.N` (e.g. `0.5.3-dev.0`) | The next patch release: fixes and minor updates to the current stable line. |
| `develop/0.6.0` | Next minor | `X.Y.Z-dev.N` (e.g. `0.6.0-dev.0`) | The next minor release: new features, including breaking changes. |

Work branches off, and its PR targets, whichever develop line owns the change:

- **Fixes and minor updates to the current release** target `develop/0.5.3`.
- **New features and breaking changes** target `develop/0.6.0`.

If you are unsure, ask on the issue or target `develop/0.5.3` for a bug and
`develop/0.6.0` for anything else. The issue's milestone names the line it belongs to.

Branch naming (the prefix names the *change*; the base branch selects the *channel*):

- `feature/<name>` — new functionality
- `bugfix/<issue>-<description>` — bug fixes
- `hotfix/<description>`: urgent fix to stable that cannot wait for the maintenance line
  (branch from `main`)
- `chore/<description>` — tooling, docs, maintenance

**Golden rule: changes flow forward.** A fix lands on `develop/0.5.3`, reaches `main`
through a `release/0.5.x` branch, and is then forward-merged from `main` into
`develop/0.6.0`. `develop/0.6.0` is **never** merged into `develop/0.5.3` or `main`; it
reaches `main` only when the whole line is promoted as a stable release. This keeps
`main` releasable at any moment and keeps unfinished features out of a patch release.

See the [Application Release Runbook](docs/dev/app-release-runbook.md) for the full
branch model and per-channel release procedures.

### Before Submitting a PR

**Pre-commit checks run automatically** via the git hook installed by `make init`. They also run manually:

```bash
make pre-commit   # format check, clippy, unit tests, script tests (required)
```

Run it before every push. It runs `make verify`:
1. `make format-check`: `cargo fmt -- --check` (`make format` fixes what it reports)
2. `make lint`: `cargo clippy -- -D warnings`
3. `make test`: the unit tests, warnings as errors (the other tiers: [Testing Strategy](docs/dev/design-principles.md#testing-strategy))
4. `make test-scripts`: the release script tests, and shellcheck when it is installed

The hook runs only when a commit stages a `.rs` or `.toml` file, `Cargo.lock` or the `Makefile`, and skips every other commit, so a change to documentation alone needs no `make pre-commit`. Run it yourself after changing a script under `scripts/` or a `.wgsl` shader. To bypass the hook in exceptional cases: `git commit --no-verify`.

CI will reject PRs that haven't passed these checks.

**Every PR runs two status checks:** `Verify` (Linux) and `Verify (macOS)`. Treat both
as required: macOS is a Tier 1 platform and every release is gated on both passing
before publish, although branch protection on `main` enforces only `Verify` today. You
do not need a Mac to contribute; CI builds and verifies macOS for you.

**Documentation is part of the change.** A PR that changes behaviour, a setting, a
command or a component updates what describes it in the same PR: the user guides in
`docs/`, `docs/configuration.md` for a setting, `docs/dev/architecture.md` and the
component's design document under `docs/dev/`, and the rustdoc of the items it changes.
Documents describe the code as it is now; history belongs in `CHANGELOG.md` and the
issues.

See [CI/CD Pipeline](docs/dev/cicd.md) for the full pipeline description, including how
merge-blocking and release-blocking currently differ per platform.

### Writing Code

XEarthLayer follows **SOLID principles** and **Test-Driven Development (TDD)**; [Design Principles](docs/dev/design-principles.md) states both:

- **Test unit conditions, not durations** — see the rule in `docs/dev/design-principles.md` (Testing Strategy); tests that spawn, wait or use sockets are system tests (`make test-system`)
- **Write tests first** — new features and bug fixes should have tests before implementation
- **Use traits for abstraction** — dependency injection over concrete types
- **Keep it testable** — every component should work in isolation with mocks
- **Target 80%+ test coverage** (90%+ preferred)
- **Paths come from `xearthlayer::paths`.** Get every file location from its role accessors (`paths::config_file()`, `paths::packages_dir()`, `paths::log_file()`, ...); never build one from `home_dir()` or a literal such as `~/.config/xearthlayer`. The platforms differ in shape, not only in values (macOS keeps config and data in one directory): see [Directory Layout](docs/directory-layout.md). Users find the config file with `xearthlayer config path`.
- **Dead code is removed, not hidden.** `#[allow(dead_code)]` is a temporary exception: each one carries a comment saying what will use the item and when. The attributes are reviewed at every release cut, and where the reason has gone the item is deleted, or the code is refactored so the attribute is not needed.
- **Retiring or renaming a setting** follows [Configuration Design](docs/dev/configuration-design.md): the key goes into `DEPRECATED_KEYS` (with a `FoldedValue` or `MovedKey` when its value still changes behaviour) so `xearthlayer config upgrade` cleans users' files.

Refer to the [developer documentation](docs/dev/) for architecture details and design decisions.

### Commit Messages

Follow the conventional commit format:

```
type(scope): description (#issue)
```

**Types:** `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci` (workflows), `build` (build system, dependencies), `chore`

**Examples:**
```
feat(prefetch): add cruise strategy with track-based bands (#32)
fix(cache): restructure disk cache into region subdirectories (#46)
chore(logs): demote per-request log messages from INFO to DEBUG
```

### Pull Requests

- Keep PRs focused — one logical change per PR
- Include a clear description of what changed and why
- Put the closing keyword (`Closes #N`, `Fixes #N`) in a commit message, not only in the PR body: PRs target a develop line, and the workflow that closes issues there reads commit messages (see [CI/CD Pipeline](docs/dev/cicd.md#issue-closing-on-develop-merges)). Use `Related: #N` for an issue the PR does not finish.
- A change a user will notice, or a framework or subsystem worth reconstructing later, adds its entry under `## [Unreleased]` in `CHANGELOG.md` in the same PR; a follow-up PR edits that entry rather than adding a second one ([CHANGELOG Convention](docs/dev/app-release-runbook.md#changelog-convention)). Typo and lint fixes need none.
- Add a test plan section describing how to verify the change
- Respond to review feedback constructively

## What to Work On

- Check [open issues](https://github.com/samsoir/xearthlayer/issues) for bugs and feature requests
- Issues labeled `good first issue` are suitable for newcomers
- If you want to work on something, comment on the issue first to avoid duplicate effort

## Reporting Bugs

Use the [bug report template](https://github.com/samsoir/xearthlayer/issues/new?template=bug_report.yml). Include:

- Output of `xearthlayer diagnostics`
- Steps to reproduce
- Expected vs actual behavior
- Relevant log output

## Code of Conduct

All contributors are expected to follow our [Code of Conduct](CODE_OF_CONDUCT.md). Be respectful, constructive, and welcoming.

## License

By contributing, you agree that your contributions will be licensed under the [GNU General Public License, version 3 or later](LICENSE) (GPL-3.0-or-later).

New dependencies must be under a license compatible with GPLv3. `make licenses` checks them against the list in `deny.toml`, and CI runs the same check. To allow a license not yet in `deny.toml`, first check it against the FSF's [list of GPL-compatible licenses](https://www.gnu.org/licenses/license-list.html), and say so in the PR.

The copyright years appear in five places: `LONG_VERSION` in `xearthlayer-cli/src/main.rs` and `xearthlayer-publish/src/main.rs` (printed by `--version` with the GPL notice), the README's License section, and the `copyright` field of `[package.metadata.deb]` in `xearthlayer-cli/Cargo.toml` and `xearthlayer-publish/Cargo.toml`. Change all five together.
