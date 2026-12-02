.PHONY: help preflight publish test check build clean examples doc lint ci-test msrv minimal-versions-check minimal-versions audit

help:
	@echo "Available targets:"
	@echo "  make check                   - Run cargo check on all crates"
	@echo "  make test                    - Run all tests (same as ci-test)"
	@echo "  make build                   - Build all crates"
	@echo "  make doc                     - Generate documentation"
	@echo "  make examples                - Run all examples"
	@echo "  make lint                    - Check formatting and clippy (does not modify files)"
	@echo "  make ci-test                 - Run tests with all features and with default features"
	@echo "  make msrv                    - Build with the rust-version in Cargo.toml"
	@echo "  make minimal-versions-check  - Resolve and build with the declared lower bounds (no tests)"
	@echo "  make minimal-versions        - Resolve, build and test with the declared lower bounds"
	@echo "  make audit                   - Check dependencies for advisories (cargo-deny, see deny.toml)"
	@echo "  make preflight               - Format, clippy --fix, then lint and ci-test"
	@echo "  make publish                 - Publish to crates.io manually"
	@echo "  make clean                   - Clean build artifacts"
	@echo ""
	@echo "Release steps (versions are changed by hand):"
	@echo "  1. Edit the versions in the manifests (workspace.package.version and the"
	@echo "     version-migrate-macro requirement in the root Cargo.toml; version and the"
	@echo "     local-store requirement for local-store). Change the CHANGELOG heading"
	@echo "     '[Unreleased]' to '[<version>] - <date>'."
	@echo "  2. make preflight"
	@echo "  3. git commit"
	@echo "  4. git tag, one per crate: <crate>-v<version of that crate>"
	@echo "     (version-migrate-v0.22.0, version-migrate-macro-v0.22.0, local-store-v0.3.0)"
	@echo "  5. make publish"

check:
	@echo "🔍 Checking all crates..."
	cargo check --all-targets --all-features

test: ci-test

build:
	@echo "🔨 Building all crates..."
	cargo build --all-features

doc:
	@echo "📚 Generating documentation..."
	cargo doc --all-features --no-deps --open

clean:
	@echo "🧹 Cleaning build artifacts..."
	cargo clean

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets --all-features -- -D warnings

ci-test:
	cargo test --workspace --all-features
	cargo test --workspace

msrv:
	python3 -I scripts/dep_check.py msrv

minimal-versions-check:
	python3 -I scripts/dep_check.py minimal-versions check

minimal-versions:
	python3 -I scripts/dep_check.py minimal-versions test

audit:
	cargo deny check advisories

EXAMPLES :=

examples:
	@if [ -z "$(EXAMPLES)" ]; then \
		echo "ℹ️  No examples defined yet"; \
	else \
		for name in $(EXAMPLES); do \
			echo "Running $$name example..."; \
			cargo run --example $$name --package version-migrate; \
		done; \
	fi

preflight: examples
	@echo "🚦 Running preflight checks for the entire workspace..."
	@echo ""
	@echo "1️⃣  Formatting code..."
	cargo fmt --all
	@echo ""
	@echo "2️⃣  Running clippy (auto-fix)..."
	cargo clippy --all-targets --all-features --fix --allow-dirty -- -D warnings
	@echo ""
	@echo "3️⃣  Running lint and tests..."
	$(MAKE) lint
	$(MAKE) ci-test
	@echo ""
	@echo "✅ All preflight checks passed!"

# 手動公開
publish: preflight
	@echo ""
	@echo "🚀 Starting sequential publish process..."
	@echo ""

	@echo "--- Step 1: Publishing version-migrate-macro ---"
	@echo "  Running dry-run for version-migrate-macro..."
	cargo publish -p version-migrate-macro --dry-run --allow-dirty

	@echo "  ✓ Dry-run successful for version-migrate-macro"
	@echo "  Publishing version-migrate-macro to crates.io..."
	cargo publish -p version-migrate-macro --allow-dirty

	@echo ""
	@echo "✅ version-migrate-macro published successfully!"
	@echo ""
	@echo "⏳ Waiting 30 seconds for crates.io index to update..."
	sleep 30

	@echo ""
	@echo "--- Step 2: Publishing local-store ---"
	@# local-store has its own version; a release that does not change it must
	@# not try to publish the same version again (crates.io refuses it).
	@ls_version=$$(sed -n 's/^version = "\(.*\)"/\1/p' local-store/Cargo.toml | head -n 1); \
	if curl -sSf https://index.crates.io/lo/ca/local-store | grep -q "\"vers\":\"$$ls_version\""; then \
		echo "  local-store $$ls_version is already on crates.io; skipped"; \
	else \
		echo "  Running dry-run for local-store..." && \
		cargo publish -p local-store --dry-run --allow-dirty && \
		echo "  ✓ Dry-run successful for local-store" && \
		echo "  Publishing local-store $$ls_version to crates.io..." && \
		cargo publish -p local-store --allow-dirty && \
		echo "" && \
		echo "✅ local-store published successfully!" && \
		echo "" && \
		echo "⏳ Waiting 30 seconds for crates.io index to update..." && \
		sleep 30; \
	fi

	@echo ""
	@echo "--- Step 3: Publishing version-migrate ---"
	@echo "  Running dry-run for version-migrate..."
	cargo publish -p version-migrate --dry-run --allow-dirty

	@echo "  ✓ Dry-run successful for version-migrate"
	@echo "  Publishing version-migrate to crates.io..."
	cargo publish -p version-migrate --allow-dirty

	@echo ""
	@echo "✅ version-migrate published successfully!"
	@echo ""
	@echo "🎉 All crates have been successfully published to crates.io!"
