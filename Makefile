# XEarthLayer Makefile
# Single interface for all project operations

# Configuration
RUST_BACKTRACE := 1
CARGO := cargo
CARGO_FLAGS :=
COVERAGE_MIN := 80
# Match CI: treat warnings as errors for verification targets
STRICT_RUSTFLAGS := -Dwarnings

# Colors for output (using shell printf for proper escape sequence handling)
RED := $(shell printf '\033[0;31m')
GREEN := $(shell printf '\033[0;32m')
YELLOW := $(shell printf '\033[0;33m')
BLUE := $(shell printf '\033[0;36m')
NC := $(shell printf '\033[0m')

.DEFAULT_GOAL := help

##@ Help

.PHONY: help
help: ## Show this help message
	@echo '$(BLUE)XEarthLayer - Available Make Targets$(NC)'
	@echo ''
	@awk 'BEGIN {FS = ":.*##"; printf "Usage:\n  make $(BLUE)<target>$(NC)\n"} /^[a-zA-Z_0-9-]+:.*?##/ { printf "  $(BLUE)%-20s$(NC) %s\n", $$1, $$2 } /^##@/ { printf "\n$(YELLOW)%s$(NC)\n", substr($$0, 5) } ' $(MAKEFILE_LIST)
	@# Per-binary targets are generated from $(BINARIES), so they are listed
	@# from it too rather than from a comment that could drift.
	@printf "\n$(YELLOW)Per-binary (one of: $(BINARIES))$(NC)\n"
	@printf "  $(BLUE)%-20s$(NC) %s\n" "release-<binary>" "Build one binary in release mode"
	@printf "  $(BLUE)%-20s$(NC) %s\n" "install-<binary>" "Install one binary to $(BINDIR)"
	@printf "  $(BLUE)%-20s$(NC) %s\n" "uninstall-<binary>" "Remove one binary from $(BINDIR)"

##@ Development

.PHONY: init
init: setup-hooks ## Initialize development environment
	@echo "$(BLUE)Initializing development environment...$(NC)"
	@command -v cargo >/dev/null 2>&1 || { echo "$(RED)Error: cargo not found. Install Rust from https://rustup.rs/$(NC)"; exit 1; }
	@command -v rustup >/dev/null 2>&1 || { echo "$(RED)Error: rustup not found. Install Rust via rustup from https://rustup.rs/$(NC)"; exit 1; }
	@command -v rustfmt >/dev/null 2>&1 || rustup component add rustfmt
	@command -v cargo-clippy >/dev/null 2>&1 || rustup component add clippy
	@echo "$(GREEN)Development environment ready!$(NC)"

.PHONY: setup-hooks
setup-hooks: ## Install git pre-commit hook (symlinks scripts/hooks/pre-commit)
	@ln -sf ../../scripts/hooks/pre-commit .git/hooks/pre-commit
	@echo "$(GREEN)Git hooks installed.$(NC)"

.PHONY: dev
dev: ## Run in development mode
	$(CARGO) run $(CARGO_FLAGS)

.PHONY: run
run: build ## Run the application (debug build)
	$(CARGO) run $(CARGO_FLAGS)

.PHONY: watch
watch: ## Watch for changes and run tests automatically
	@command -v cargo-watch >/dev/null 2>&1 || { echo "$(YELLOW)Installing cargo-watch...$(NC)"; cargo install cargo-watch; }
	cargo watch -x test -x check

##@ Building

.PHONY: check
check: ## Fast compilation check (no codegen)
	@echo "$(BLUE)Running fast compilation check...$(NC)"
	$(CARGO) check $(CARGO_FLAGS)

.PHONY: build
build: gui-frontend ## Build debug version (CLI, publisher and GUI)
	@echo "$(BLUE)Building debug version...$(NC)"
	$(CARGO) build $(CARGO_FLAGS)

# `release` and `install` are the from-source path for people who just want a
# working binary, so they deliberately do NOT depend on `verify`. That target
# is the contributor gate (rustfmt + clippy -D warnings + the full suite), and
# gating an install on it means a user is blocked from installing by a
# formatting nit in code they did not write. CI runs `make verify` explicitly
# in ci.yml, release.yml and release-test.yml, and contributors run
# `make pre-commit`, so nothing loses coverage here.
.PHONY: release
release: gui-frontend ## Build optimized release version (CLI, publisher and GUI)
	@echo "$(BLUE)Building release version...$(NC)"
	$(CARGO) build --release $(CARGO_FLAGS)
	@echo "$(GREEN)Release build complete!$(NC)"

##@ GUI (Tauri + React)

# The GUI is the `xearthlayer-gui` workspace crate (xearthlayer-gui/src-tauri)
# with a React/Vite/TypeScript frontend in xearthlayer-gui/src. Cargo embeds
# the built frontend (xearthlayer-gui/dist) into the binary, so the frontend is
# built first. A cargo build without it still compiles: build.rs writes a
# placeholder page, which keeps `cargo test` and clippy free of a Node step.
GUI_DIR := xearthlayer-gui
NPM ?= npm

$(GUI_DIR)/node_modules/.package-lock.json: $(GUI_DIR)/package.json $(GUI_DIR)/package-lock.json
	@command -v $(NPM) >/dev/null 2>&1 || { echo "$(RED)Error: npm not found. Install Node.js 20.19+ to build the GUI$(NC)"; exit 1; }
	@echo "$(BLUE)Installing GUI frontend dependencies...$(NC)"
	cd $(GUI_DIR) && $(NPM) ci

.PHONY: gui-deps
gui-deps: $(GUI_DIR)/node_modules/.package-lock.json ## Install the GUI frontend's npm dependencies

.PHONY: gui-frontend
gui-frontend: gui-deps ## Type-check and build the GUI frontend into xearthlayer-gui/dist
	@echo "$(BLUE)Building GUI frontend...$(NC)"
	cd $(GUI_DIR) && $(NPM) run build

.PHONY: gui-dev
gui-dev: gui-deps ## Run the GUI with hot reload (Vite dev server + debug app)
	cd $(GUI_DIR) && $(NPM) run tauri -- dev -- --no-default-features

.PHONY: gui-bundle
gui-bundle: gui-deps ## Bundle the GUI as an installable app (.app/.dmg on macOS, .deb/.AppImage on Linux)
	cd $(GUI_DIR) && $(NPM) run tauri -- build
	@echo "$(GREEN)Bundles in target/release/bundle/$(NC)"

.PHONY: release-profiling
release-profiling: ## Build release version with profiling support
	@echo "$(BLUE)Building release version with profiling...$(NC)"
	$(CARGO) build --release --features profiling $(CARGO_FLAGS)
	@echo "$(GREEN)Release build with profiling complete!$(NC)"

.PHONY: debug-build
debug-build: ## Build release with debug map (http://localhost:8087)
	@echo "$(BLUE)Building release with debug map...$(NC)"
	$(CARGO) build --release --features debug-map $(CARGO_FLAGS)
	@echo "$(GREEN)Debug map build complete!$(NC)"

.PHONY: debug-run
debug-run: debug-build ## Run release with debug map server
	$(CARGO) run --release --features debug-map $(CARGO_FLAGS) -- run

.PHONY: install-profiling
install-profiling: release-profiling ## Install runtime binary with profiling support to $(BINDIR)
	@echo "$(BLUE)Installing xearthlayer (profiling) to $(BINDIR)...$(NC)"
	@mkdir -p "$(BINDIR)"
	@cp target/release/xearthlayer "$(BINDIR)/"
	@chmod 755 "$(BINDIR)/xearthlayer"
	@echo "$(GREEN)Installed: $(BINDIR)/xearthlayer (with profiling)$(NC)"
	@echo "$(BLUE)Usage: xearthlayer run --profile$(NC)"

.PHONY: clean
clean: ## Remove build artifacts
	@echo "$(BLUE)Cleaning build artifacts...$(NC)"
	$(CARGO) clean
	@rm -rf target/ $(GUI_DIR)/dist
	@echo "$(GREEN)Clean complete!$(NC)"

##@ Testing

.PHONY: test
test: ## Run all tests
	@echo "$(BLUE)Running all tests...$(NC)"
	RUST_BACKTRACE=$(RUST_BACKTRACE) $(CARGO) test $(CARGO_FLAGS) -- --nocapture

.PHONY: test-strict
test-strict: ## Run all tests with warnings as errors (matches CI)
	@echo "$(BLUE)Running all tests (strict mode)...$(NC)"
	RUST_BACKTRACE=$(RUST_BACKTRACE) RUSTFLAGS="$(STRICT_RUSTFLAGS)" $(CARGO) test $(CARGO_FLAGS) -- --nocapture

.PHONY: test-unit
test-unit: ## Run unit tests only
	@echo "$(BLUE)Running unit tests...$(NC)"
	RUST_BACKTRACE=$(RUST_BACKTRACE) $(CARGO) test $(CARGO_FLAGS) --lib -- --nocapture

.PHONY: integration-tests
integration-tests: build ## Run integration tests only (requires built binary)
	@echo "$(BLUE)Running integration tests...$(NC)"
	RUST_BACKTRACE=$(RUST_BACKTRACE) $(CARGO) test $(CARGO_FLAGS) --test '*' -- --ignored --nocapture
	@echo "$(GREEN)Integration tests complete!$(NC)"

.PHONY: test-doc
test-doc: ## Run documentation tests
	@echo "$(BLUE)Running documentation tests...$(NC)"
	$(CARGO) test $(CARGO_FLAGS) --doc

.PHONY: test-all
test-all: test test-doc ## Run all tests including doc tests
	@echo "$(GREEN)All tests complete!$(NC)"

# GPU stress test configuration (override with env vars or make args)
GPU_STRESS_DURATION_SECS ?= 120
GPU_STRESS_BURST_SIZE ?= 15
GPU_STRESS_IDLE_MS ?= 3000
GPU_STRESS_IMAGE_SIZE ?= 4096

.PHONY: test-gpu-stress
test-gpu-stress: ## Run GPU pipeline stress test (requires GPU hardware)
	@echo "$(BLUE)Running GPU pipeline stress test...$(NC)"
	@echo "$(BLUE)  Duration: $(GPU_STRESS_DURATION_SECS)s | Burst: $(GPU_STRESS_BURST_SIZE) | Idle: $(GPU_STRESS_IDLE_MS)ms | Image: $(GPU_STRESS_IMAGE_SIZE)x$(GPU_STRESS_IMAGE_SIZE)$(NC)"
	GPU_STRESS_DURATION_SECS=$(GPU_STRESS_DURATION_SECS) \
	GPU_STRESS_BURST_SIZE=$(GPU_STRESS_BURST_SIZE) \
	GPU_STRESS_IDLE_MS=$(GPU_STRESS_IDLE_MS) \
	GPU_STRESS_IMAGE_SIZE=$(GPU_STRESS_IMAGE_SIZE) \
	RUST_BACKTRACE=$(RUST_BACKTRACE) \
	$(CARGO) test -p xearthlayer --test gpu_pipeline_stress -- --ignored --nocapture
	@echo "$(GREEN)GPU stress test complete!$(NC)"

.PHONY: coverage
coverage: ## Generate test coverage report
	@echo "$(BLUE)Generating test coverage report...$(NC)"
	@command -v cargo-tarpaulin >/dev/null 2>&1 || { echo "$(YELLOW)Installing cargo-tarpaulin...$(NC)"; cargo install cargo-tarpaulin; }
	$(CARGO) tarpaulin --out Html --out Lcov --output-dir target/coverage --line --branch
	@echo "$(GREEN)Coverage report generated at target/coverage/index.html$(NC)"
	@echo "$(BLUE)Opening coverage report...$(NC)"
	@xdg-open target/coverage/index.html 2>/dev/null || open target/coverage/index.html 2>/dev/null || echo "$(YELLOW)Please open target/coverage/index.html manually$(NC)"

.PHONY: coverage-check
coverage-check: ## Check if coverage meets minimum threshold
	@echo "$(BLUE)Checking coverage threshold (minimum: $(COVERAGE_MIN)%)...$(NC)"
	@command -v cargo-tarpaulin >/dev/null 2>&1 || { echo "$(YELLOW)Installing cargo-tarpaulin...$(NC)"; cargo install cargo-tarpaulin; }
	@$(CARGO) tarpaulin --out Stdout --fail-under $(COVERAGE_MIN) || { echo "$(RED)Coverage below $(COVERAGE_MIN)%!$(NC)"; exit 1; }
	@echo "$(GREEN)Coverage meets minimum threshold!$(NC)"

##@ Code Quality

.PHONY: format
format: ## Format code with rustfmt
	@echo "$(BLUE)Formatting code...$(NC)"
	@command -v rustfmt >/dev/null 2>&1 || { echo "$(RED)Error: rustfmt not found. Run 'make init' or 'rustup component add rustfmt'$(NC)"; exit 1; }
	$(CARGO) fmt
	@echo "$(GREEN)Code formatted!$(NC)"

.PHONY: format-check
format-check: ## Check code formatting without modifying
	@echo "$(BLUE)Checking code formatting...$(NC)"
	@command -v rustfmt >/dev/null 2>&1 || { echo "$(RED)Error: rustfmt not found. Run 'make init' or 'rustup component add rustfmt'$(NC)"; exit 1; }
	$(CARGO) fmt -- --check

.PHONY: lint
lint: ## Run clippy linter
	@echo "$(BLUE)Running clippy linter...$(NC)"
	@command -v cargo-clippy >/dev/null 2>&1 || { echo "$(RED)Error: clippy not found. Run 'make init' or 'rustup component add clippy'$(NC)"; exit 1; }
	$(CARGO) clippy $(CARGO_FLAGS) -- -D warnings

.PHONY: lint-fix
lint-fix: ## Run clippy and automatically fix issues
	@echo "$(BLUE)Running clippy with auto-fix...$(NC)"
	$(CARGO) clippy $(CARGO_FLAGS) --fix --allow-dirty --allow-staged

.PHONY: verify
verify: format-check lint test-strict test-scripts ## Run all verification checks (format, lint, test)
	@echo "$(GREEN)All verification checks passed!$(NC)"

.PHONY: glibc-floor
glibc-floor: ## Build the Linux release in ubuntu:22.04 and check the glibc floor (run before tagging)
	@echo "$(BLUE)Building in ubuntu:22.04 to check the glibc floor...$(NC)"
	@scripts/linux/check-glibc-floor.sh

.PHONY: test-scripts
test-scripts: ## Run the release script tests (bash, against fake macOS tools)
	@echo "$(BLUE)Running release script tests...$(NC)"
	@scripts/macos/tests/run.sh
	@if command -v shellcheck >/dev/null 2>&1; then \
		shellcheck -x scripts/macos/*.sh scripts/macos/tests/*.sh scripts/macos/tests/fakes/fake-tool scripts/homebrew/*.sh; \
	else echo "$(YELLOW)shellcheck not installed; skipped$(NC)"; fi

.PHONY: check-casks
check-casks: ## Render the Homebrew casks and run brew style and brew audit on them (macOS only)
	@scripts/homebrew/check-casks.sh

.PHONY: verify-macos
verify-macos: ## Full macOS verification: verify + live macFUSE smoke tests (macOS only)
	@if [ "$$(uname -s)" != "Darwin" ]; then \
		echo "$(RED)Error: verify-macos must be run on macOS$(NC)"; exit 1; fi
	@if [ ! -d /Library/Filesystems/macfuse.fs ]; then \
		echo "$(RED)Error: macFUSE not installed. See docs/macos.md$(NC)"; exit 1; fi
	@$(MAKE) verify
	@echo "$(BLUE)Running macFUSE smoke tests (FSKit)...$(NC)"
	RUST_BACKTRACE=$(RUST_BACKTRACE) RUSTFLAGS="$(STRICT_RUSTFLAGS)" $(CARGO) test -p xearthlayer --test macfuse_smoke -- --ignored --nocapture --test-threads=1
	@echo "$(GREEN)macOS verification complete!$(NC)"

.PHONY: pre-commit
pre-commit: verify ## Run pre-commit checks (format-check + lint + test)
	@echo "$(GREEN)Pre-commit checks passed! Ready to commit.$(NC)"

##@ Documentation

.PHONY: doc
doc: ## Generate documentation
	@echo "$(BLUE)Generating documentation...$(NC)"
	$(CARGO) doc --no-deps $(CARGO_FLAGS)
	@echo "$(GREEN)Documentation generated!$(NC)"

.PHONY: doc-open
doc-open: doc ## Generate and open documentation in browser
	@echo "$(BLUE)Opening documentation...$(NC)"
	$(CARGO) doc --no-deps --open $(CARGO_FLAGS)

.PHONY: doc-all
doc-all: ## Generate documentation including dependencies
	@echo "$(BLUE)Generating documentation with dependencies...$(NC)"
	$(CARGO) doc $(CARGO_FLAGS)

##@ Dependencies

.PHONY: deps-check
deps-check: ## Check for outdated dependencies
	@echo "$(BLUE)Checking for outdated dependencies...$(NC)"
	@command -v cargo-outdated >/dev/null 2>&1 || { echo "$(YELLOW)Installing cargo-outdated...$(NC)"; cargo install cargo-outdated; }
	$(CARGO) outdated

.PHONY: deps-update
deps-update: ## Update dependencies
	@echo "$(BLUE)Updating dependencies...$(NC)"
	$(CARGO) update
	@echo "$(GREEN)Dependencies updated!$(NC)"

.PHONY: audit
audit: ## Run security audit
	@echo "$(BLUE)Running security audit...$(NC)"
	@command -v cargo-audit >/dev/null 2>&1 || { echo "$(YELLOW)Installing cargo-audit...$(NC)"; cargo install cargo-audit; }
	$(CARGO) audit
	@echo "$(GREEN)Security audit complete!$(NC)"

.PHONY: licenses
licenses: ## Check every dependency's license is GPL-3.0 compatible (deny.toml)
	@echo "$(BLUE)Checking dependency licenses...$(NC)"
	@command -v cargo-deny >/dev/null 2>&1 || { echo "$(YELLOW)Installing cargo-deny...$(NC)"; cargo install cargo-deny --locked; }
	$(CARGO) deny check licenses
	@echo "$(GREEN)Dependency licenses are GPL-3.0 compatible!$(NC)"

##@ Benchmarking

.PHONY: bench
bench: ## Run benchmarks
	@echo "$(BLUE)Running benchmarks...$(NC)"
	$(CARGO) bench $(CARGO_FLAGS)

##@ CI/CD

.PHONY: ci
ci: verify coverage-check ## Run all CI checks (verify + coverage check)
	@echo "$(GREEN)All CI checks passed!$(NC)"

.PHONY: ci-full
ci-full: verify coverage-check audit deps-check ## Run comprehensive CI checks
	@echo "$(GREEN)All comprehensive CI checks passed!$(NC)"

##@ Installation

# Installation directory configuration
# Default: ~/.local/bin (user-local, XDG compliant, no sudo needed)
# Override: make install PREFIX=/usr/local (system-wide, needs sudo)
PREFIX ?= $(HOME)/.local
BINDIR ?= $(PREFIX)/bin

# Every binary the workspace produces, and the crate that builds each one.
# The per-binary release, install and uninstall targets below are generated
# from this list, and `install`/`uninstall` walk it, so a new binary (the
# daemon and TUI are coming in 0.5.0) is one line here and one CRATE_ entry.
BINARIES := xearthlayer xearthlayer-publish xearthlayer-gui
CRATE_xearthlayer := xearthlayer-cli
CRATE_xearthlayer-publish := xearthlayer-publish
CRATE_xearthlayer-gui := xearthlayer-gui
# What a binary needs built before cargo runs: the GUI embeds its frontend.
PREREQ_xearthlayer-gui := gui-frontend

# release-<binary>, install-<binary>, uninstall-<binary>
define BINARY_TARGETS
.PHONY: release-$(1) install-$(1) uninstall-$(1)
release-$(1): $(PREREQ_$(1))
	@echo "$(BLUE)Building $(1) (release)...$(NC)"
	$$(CARGO) build --release -p $$(CRATE_$(1)) $$(CARGO_FLAGS)

install-$(1): release-$(1)
	@echo "$(BLUE)Installing $(1) to $$(BINDIR)...$(NC)"
	@mkdir -p "$$(BINDIR)"
	@cp "target/release/$(1)" "$$(BINDIR)/"
	@chmod 755 "$$(BINDIR)/$(1)"
	@echo "$(GREEN)Installed: $$(BINDIR)/$(1)$(NC)"

uninstall-$(1):
	@if [ -f "$$(BINDIR)/$(1)" ]; then \
		rm "$$(BINDIR)/$(1)"; \
		echo "$(GREEN)Uninstalled: $$(BINDIR)/$(1)$(NC)"; \
	else \
		echo "$(YELLOW)Not found: $$(BINDIR)/$(1)$(NC)"; \
	fi
endef
$(foreach bin,$(BINARIES),$(eval $(call BINARY_TARGETS,$(bin))))

.PHONY: install
install: $(addprefix install-,$(BINARIES)) ## Install every binary to $(BINDIR)
	@echo "$(GREEN)Installed all binaries: $(BINARIES)$(NC)"
	@if ! echo "$$PATH" | tr ':' '\n' | grep -qx "$(BINDIR)"; then \
		echo ""; \
		echo "$(YELLOW)Note: $(BINDIR) may not be in your PATH$(NC)"; \
		echo "Add it to your shell profile if needed:"; \
		echo "  echo 'export PATH=\"$(BINDIR):\$$PATH\"' >> ~/.bashrc"; \
	fi

.PHONY: setup
setup: build ## Run the interactive setup wizard
	@echo "$(BLUE)Starting XEarthLayer setup wizard...$(NC)"
	@./target/debug/xearthlayer setup

.PHONY: uninstall
uninstall: $(addprefix uninstall-,$(BINARIES)) ## Remove every installed binary from $(BINDIR)
	@echo "$(GREEN)Uninstall complete: $(BINARIES)$(NC)"

##@ Packaging

# Package configuration
PKG_NAME := xearthlayer
PKG_VERSION := $(shell grep '^version' Cargo.toml | head -1 | sed 's/.*"\(.*\)".*/\1/')
AUR_DIR := pkg/aur
AUR_REPO := ssh://aur@aur.archlinux.org/$(PKG_NAME).git

.PHONY: pkg-deb
pkg-deb: release ## Build Debian packages (.deb) for the runtime and the publisher
	@echo "$(BLUE)Building Debian packages...$(NC)"
	@command -v cargo-deb >/dev/null 2>&1 || { echo "$(YELLOW)Installing cargo-deb...$(NC)"; cargo install cargo-deb; }
	cd xearthlayer-cli && $(CARGO) deb --no-build
	cd xearthlayer-publish && $(CARGO) deb --no-build
	@echo "$(GREEN)Debian packages built: target/debian/$(PKG_NAME)_$(PKG_VERSION)-1_amd64.deb, target/debian/$(PKG_NAME)-publish_$(PKG_VERSION)-1_amd64.deb$(NC)"

.PHONY: pkg-rpm
pkg-rpm: release ## Build RPM package (.rpm) - requires rpmbuild
	@echo "$(BLUE)Building RPM package...$(NC)"
	@command -v rpmbuild >/dev/null 2>&1 || { echo "$(RED)Error: rpmbuild not found. Install rpm-build package.$(NC)"; exit 1; }
	@mkdir -p ~/rpmbuild/{BUILD,RPMS,SOURCES,SPECS,SRPMS}
	@mkdir -p $(PKG_NAME)-$(PKG_VERSION)
	@cp -r * $(PKG_NAME)-$(PKG_VERSION)/ 2>/dev/null || true
	@tar czvf ~/rpmbuild/SOURCES/$(PKG_NAME)-$(PKG_VERSION).tar.gz $(PKG_NAME)-$(PKG_VERSION)
	@rm -rf $(PKG_NAME)-$(PKG_VERSION)
	@cp pkg/rpm/$(PKG_NAME).spec ~/rpmbuild/SPECS/
	rpmbuild -bb ~/rpmbuild/SPECS/$(PKG_NAME).spec
	@echo "$(GREEN)RPM package built in ~/rpmbuild/RPMS/$(NC)"

.PHONY: pkg-tarball
pkg-tarball: release ## Build release tarballs: the runtime and, separately, the publisher
	@echo "$(BLUE)Building release tarballs...$(NC)"
	@mkdir -p dist
	@cp target/release/xearthlayer README.md LICENSE dist/
	@cd dist && tar czvf $(PKG_NAME)-$(PKG_VERSION)-x86_64-linux.tar.gz xearthlayer README.md LICENSE
	@rm dist/xearthlayer dist/README.md
	@# The publisher ships alone so that a flight simulator user downloads a
	@# streaming service and a publisher downloads publishing tools (#284).
	@cp target/release/xearthlayer-publish docs/content-publishing.md dist/
	@cd dist && tar czvf $(PKG_NAME)-publish-$(PKG_VERSION)-x86_64-linux.tar.gz xearthlayer-publish content-publishing.md LICENSE
	@rm dist/xearthlayer-publish dist/content-publishing.md dist/LICENSE
	@echo "$(GREEN)Tarballs built: dist/$(PKG_NAME)-$(PKG_VERSION)-x86_64-linux.tar.gz, dist/$(PKG_NAME)-publish-$(PKG_VERSION)-x86_64-linux.tar.gz$(NC)"

.PHONY: sign-macos
sign-macos: ## Sign and notarize the release binaries with the Developer ID in the keychain (macOS only)
	@if [ "$$(uname)" != "Darwin" ]; then echo "$(RED)Error: sign-macos must be run on macOS$(NC)"; exit 1; fi
	@# Notary credentials come from MACOS_NOTARY_PROFILE (xcrun notarytool
	@# store-credentials) or MACOS_NOTARY_KEY/_KEY_ID/_ISSUER_ID; see docs/dev/macos-signing-runbook.md.
	@scripts/macos/sign-and-notarize.sh target/release/xearthlayer target/release/xearthlayer-publish

.PHONY: pkg-macos
pkg-macos: ## Build signed, notarized installer packages from the signed release binaries (macOS only)
	@if [ "$$(uname)" != "Darwin" ]; then echo "$(RED)Error: pkg-macos must be run on macOS$(NC)"; exit 1; fi
	@# Run `make sign-macos` first: the packages carry the binaries as they are.
	@mkdir -p dist
	@for p in xearthlayer xearthlayer-publish; do \
		scripts/macos/build-pkg.sh $$p target/release/$$p $(PKG_VERSION) dist/$$p-v$(PKG_VERSION)-arm64-macos.pkg || exit 1; \
	done
	@echo "$(GREEN)Packages built: dist/xearthlayer-v$(PKG_VERSION)-arm64-macos.pkg, dist/xearthlayer-publish-v$(PKG_VERSION)-arm64-macos.pkg$(NC)"

.PHONY: aur-prepare
aur-prepare: ## Prepare AUR package for a tagged release (TAG=v0.2.0)
	@if [ -z "$(TAG)" ]; then echo "$(RED)Error: TAG is required. Usage: make aur-prepare TAG=v0.2.0$(NC)"; exit 1; fi
	@# One shell block on purpose: $(eval $(shell ...)) expands while make
	@# prepares the recipe, i.e. BEFORE any line runs, so a checksum taken that
	@# way reads a tarball curl has not downloaded yet. Keep download, checksum
	@# and substitution in the same shell.
	@set -eu; \
	VERSION="$$(echo '$(TAG)' | sed 's/^v//')"; \
	echo "$(BLUE)Preparing AUR package for $(TAG)...$(NC)"; \
	case "$$VERSION" in *-*) \
	    echo "$(RED)Error: pkgver may not contain a hyphen: $$VERSION$(NC)"; \
	    echo "AUR packages are cut from stable tags only, not previews."; \
	    exit 1 ;; \
	esac; \
	rm -rf $(AUR_DIR); \
	mkdir -p $(AUR_DIR); \
	TARBALL="$(AUR_DIR)/$(PKG_NAME)-$$VERSION.tar.gz"; \
	echo "$(BLUE)Downloading source tarball...$(NC)"; \
	curl -fsSL "https://github.com/samsoir/xearthlayer/archive/$(TAG).tar.gz" -o "$$TARBALL"; \
	SHA256="$$(sha256sum "$$TARBALL" | cut -d' ' -f1)"; \
	echo "$(BLUE)SHA256: $$SHA256$(NC)"; \
	sed -e "s/^pkgver=.*/pkgver=$$VERSION/" \
	    -e "s/^sha256sums=.*/sha256sums=('$$SHA256')/" \
	    pkg/arch/PKGBUILD > $(AUR_DIR)/PKGBUILD; \
	grep -q '^options=(!lto)' $(AUR_DIR)/PKGBUILD \
	    || { echo "$(RED)Error: generated PKGBUILD lost options=(!lto)$(NC)"; exit 1; }; \
	( cd $(AUR_DIR) && makepkg --printsrcinfo > .SRCINFO ); \
	rm "$$TARBALL"
	@echo ""
	@echo "$(GREEN)AUR package prepared in $(AUR_DIR)/$(NC)"
	@echo "$(BLUE)Contents:$(NC)"
	@ls -la $(AUR_DIR)/
	@echo ""
	@echo "$(YELLOW)Next steps:$(NC)"
	@echo "  1. Review the PKGBUILD: cat $(AUR_DIR)/PKGBUILD"
	@echo "  2. Test locally: cd $(AUR_DIR) && makepkg -si"
	@echo "  3. Submit to AUR: make aur-publish TAG=$(TAG)"

.PHONY: aur-publish
aur-publish: ## Publish prepared AUR package (TAG=v0.2.0)
	@if [ -z "$(TAG)" ]; then echo "$(RED)Error: TAG is required. Usage: make aur-publish TAG=v0.2.0$(NC)"; exit 1; fi
	@if [ ! -f "$(AUR_DIR)/PKGBUILD" ]; then echo "$(RED)Error: Run 'make aur-prepare TAG=$(TAG)' first$(NC)"; exit 1; fi
	@echo "$(BLUE)Publishing AUR package for $(TAG)...$(NC)"
	$(eval VERSION := $(shell echo $(TAG) | sed 's/^v//'))
	@# Clone or update AUR repo
	@if [ -d "$(AUR_DIR)/aur-repo" ]; then \
		echo "$(BLUE)Updating existing AUR repo...$(NC)"; \
		cd $(AUR_DIR)/aur-repo && git pull; \
	else \
		echo "$(BLUE)Cloning AUR repo...$(NC)"; \
		git clone $(AUR_REPO) $(AUR_DIR)/aur-repo || { \
			echo "$(YELLOW)AUR repo doesn't exist yet. Creating new package...$(NC)"; \
			mkdir -p $(AUR_DIR)/aur-repo && cd $(AUR_DIR)/aur-repo && git init; \
		}; \
	fi
	@# Copy PKGBUILD and .SRCINFO to AUR repo
	@cp $(AUR_DIR)/PKGBUILD $(AUR_DIR)/.SRCINFO $(AUR_DIR)/aur-repo/
	@# Commit and push
	@cd $(AUR_DIR)/aur-repo && \
		git add PKGBUILD .SRCINFO && \
		git commit -m "Update to $(VERSION)" && \
		echo "$(BLUE)Pushing to AUR...$(NC)" && \
		git push origin master
	@echo ""
	@echo "$(GREEN)Successfully published $(PKG_NAME) $(VERSION) to AUR!$(NC)"
	@echo "$(BLUE)View at: https://aur.archlinux.org/packages/$(PKG_NAME)$(NC)"

.PHONY: aur-test
aur-test: ## Test AUR package build locally (TAG=v0.2.0)
	@if [ -z "$(TAG)" ]; then echo "$(RED)Error: TAG is required. Usage: make aur-test TAG=v0.2.0$(NC)"; exit 1; fi
	@if [ ! -f "$(AUR_DIR)/PKGBUILD" ]; then \
		echo "$(YELLOW)AUR package not prepared. Running aur-prepare first...$(NC)"; \
		$(MAKE) aur-prepare TAG=$(TAG); \
	fi
	@echo "$(BLUE)Testing AUR package build...$(NC)"
	@cd $(AUR_DIR) && makepkg -sf
	@echo "$(GREEN)AUR package built successfully!$(NC)"
	@echo "$(BLUE)Package:$(NC)"
	@ls -la $(AUR_DIR)/*.pkg.tar.zst 2>/dev/null || ls -la $(AUR_DIR)/*.pkg.tar.xz 2>/dev/null

.PHONY: pkg-all
pkg-all: pkg-deb pkg-tarball ## Build all packages (deb + tarball)
	@echo "$(GREEN)All packages built!$(NC)"

##@ Release Management

.PHONY: version
version: ## Show current version
	@echo "$(BLUE)Current version:$(NC) $(PKG_VERSION)"

# Pre-release suffix (e.g. `-dev.0`) stripped for RPM and PKGBUILD, whose version
# fields cannot represent it: RPM uses `-` to delimit Version from Release, and
# Arch `pkgver` forbids hyphens. This is the same constraint that makes
# release.yml gate .deb/.rpm/AUR to stable tags. For a stable VERSION the two
# forms are identical, so this is a no-op on the stable path.
BASE_VERSION = $(firstword $(subst -, ,$(VERSION)))

.PHONY: bump-version
bump-version: ## Bump version across all files (VERSION=x.y.z or x.y.z-dev.N)
	@if [ -z "$(VERSION)" ]; then echo "$(RED)Error: VERSION is required. Usage: make bump-version VERSION=0.5.0-dev.1$(NC)"; exit 1; fi
	@command -v jq >/dev/null 2>&1 || { echo "$(RED)Error: jq not found. Install jq to update version.json$(NC)"; exit 1; }
	@# Validate the Fedora tag BEFORE writing anything — a mid-recipe abort would
	@# leave a half-bumped tree, which is the drift this target exists to prevent.
	@FC=$$(jq -r '.assets.rpm.filename' version.json | sed -E 's/.*\.(fc[0-9]+)\..*/\1/'); \
		case "$$FC" in fc[0-9]*) ;; *) echo "$(RED)Error: could not read Fedora tag (fcNN) from version.json .assets.rpm.filename$(NC)"; exit 1;; esac
	@echo "$(BLUE)Bumping version to $(VERSION) (packaging base: $(BASE_VERSION))...$(NC)"
	@# Workspace Cargo.toml — full semver.
	@# `cat tmp > file` rather than in-place sed: portable across GNU and BSD sed,
	@# and preserves the original file's inode and permissions.
	@sed 's/^version = ".*"/version = "$(VERSION)"/' Cargo.toml > Cargo.toml.tmp \
		&& cat Cargo.toml.tmp > Cargo.toml && rm -f Cargo.toml.tmp
	@# RPM spec — base version only.
	@sed 's/^Version:.*/Version:        $(BASE_VERSION)/' pkg/rpm/xearthlayer.spec > pkg/rpm/xearthlayer.spec.tmp \
		&& cat pkg/rpm/xearthlayer.spec.tmp > pkg/rpm/xearthlayer.spec && rm -f pkg/rpm/xearthlayer.spec.tmp
	@# Arch PKGBUILD — base version only.
	@sed 's/^pkgver=.*/pkgver=$(BASE_VERSION)/' pkg/arch/PKGBUILD > pkg/arch/PKGBUILD.tmp \
		&& cat pkg/arch/PKGBUILD.tmp > pkg/arch/PKGBUILD && rm -f pkg/arch/PKGBUILD.tmp
	@# version.json — full semver. The Fedora tag (fcNN) in the RPM filename is
	@# read back from the current value rather than hardcoded: it drifts when CI's
	@# Fedora base image upgrades, and the runbook has a reconciliation step for it.
	@# Already validated above, before any file was written; re-extract here since
	@# each recipe line runs in its own shell.
	@FC=$$(jq -r '.assets.rpm.filename' version.json | sed -E 's/.*\.(fc[0-9]+)\..*/\1/'); \
		jq --arg v "$(VERSION)" --arg fc "$$FC" \
			'.version = $$v | .tag = "v" + $$v | .download_base_url = "https://github.com/samsoir/xearthlayer/releases/download/v" + $$v | .assets.deb.filename = "xearthlayer_" + $$v + "-1_amd64.deb" | .assets.rpm.filename = "xearthlayer-" + $$v + "-1." + $$fc + ".x86_64.rpm" | .assets.tarball.filename = "xearthlayer-v" + $$v + "-x86_64-linux.tar.gz" | .assets.macos_tarball = {filename: ("xearthlayer-v" + $$v + "-arm64-macos.tar.gz"), description: "macOS (Apple Silicon) binary tarball"} | .assets.macos_pkg = {filename: ("xearthlayer-v" + $$v + "-arm64-macos.pkg"), description: "macOS (Apple Silicon) installer package"} | .assets.publish_deb = {filename: ("xearthlayer-publish_" + $$v + "-1_amd64.deb"), description: "Publishing tools, Debian/Ubuntu package"} | .assets.publish_rpm = {filename: ("xearthlayer-publish-" + $$v + "-1." + $$fc + ".x86_64.rpm"), description: "Publishing tools, Fedora/RHEL package"} | .assets.publish_tarball = {filename: ("xearthlayer-publish-v" + $$v + "-x86_64-linux.tar.gz"), description: "Publishing tools, Linux binary tarball"} | .assets.publish_macos_tarball = {filename: ("xearthlayer-publish-v" + $$v + "-arm64-macos.tar.gz"), description: "Publishing tools, macOS (Apple Silicon) binary tarball"} | .assets.publish_macos_pkg = {filename: ("xearthlayer-publish-v" + $$v + "-arm64-macos.pkg"), description: "Publishing tools, macOS (Apple Silicon) installer package"}' \
			version.json > version.json.tmp \
		&& cat version.json.tmp > version.json && rm -f version.json.tmp
	@# Cargo.lock — refresh the two workspace member entries.
	@$(CARGO) update --workspace --offline >/dev/null
	@echo "$(GREEN)Version bumped to $(VERSION)$(NC)"
	@echo ""
	@echo "$(YELLOW)Next steps:$(NC)"
	@echo "  1. Update version.json release_date (not automated — see below)"
	@echo "  2. Update CHANGELOG.md with release notes"
	@echo "  3. Commit: git add -A && git commit -m 'Bump version to $(VERSION)'"
	@echo "  4. Tag: git tag v$(VERSION)"
	@echo "  5. Push: git push origin HEAD && git push origin v$(VERSION)"

.PHONY: release-checklist
release-checklist: ## Show release checklist
	@echo "$(BLUE)Release Checklist$(NC)"
	@echo ""
	@echo "  1. [ ] Ensure all tests pass: make verify"
	@echo "  2. [ ] Update version: make bump-version VERSION=x.y.z"
	@echo "         (PRE-RELEASE: edit Cargo.toml by hand instead — see below)"
	@echo "  3. [ ] Compile CHANGELOG.md Unreleased from PRs since the last tag"
	@echo "  4. [ ] Commit version bump"
	@echo "  5. [ ] Push to release branch and verify CI passes"
	@echo "  6. [ ] Create and push tag: git tag vx.y.z && git push origin vx.y.z"
	@echo "  7. [ ] Review and publish draft release on GitHub"
	@echo "  8. [ ] (Optional) Publish to AUR: make aur-publish TAG=vx.y.z"
	@echo ""

##@ Maintenance

.PHONY: clean-all
clean-all: clean ## Deep clean (including cargo cache)
	@echo "$(BLUE)Performing deep clean...$(NC)"
	$(CARGO) clean
	@rm -rf target/ $(GUI_DIR)/dist
	@rm -rf Cargo.lock
	@rm -rf dist/
	@rm -rf $(AUR_DIR)/
	@echo "$(GREEN)Deep clean complete!$(NC)"

.PHONY: reset
reset: clean-all init ## Reset environment and reinitialize
	@echo "$(GREEN)Environment reset complete!$(NC)"
