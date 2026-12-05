# Coterie Build System
# Run `make help` for available targets.

TAILWIND_VERSION := 3.4.17
TAILWIND_BIN     := ./tailwindcss
# SHA-256 of each v$(TAILWIND_VERSION) binary, from the sha256sums.txt
# published with that release. The binary is checked against its pin
# before every run, so change these together with TAILWIND_VERSION (and
# the copies in the Dockerfile).
TAILWIND_SHA256_linux-x64   := 7d24f7fa191d2193b78cd5f5a42a6093e14409521908529f42d80b11fde1f1d4
TAILWIND_SHA256_linux-arm64 := 69b1378b8133192d7d2feb12a116fa12d035594f58db3eff215879e4ad8cf39b
TAILWIND_SHA256_macos-arm64 := a1d0c7985759accca0bf12e51ac1dcbf0f6cf2fffb62e6e0f62d091c477a10a3
TAILWIND_SHA256_macos-x64   := 6cbdad74be776c087ffa5e9a057512c54898f9fe8828d3362212dfe32fc933a3
UNAME_S          := $(shell uname -s)
UNAME_M          := $(shell uname -m)

# Detect platform for Tailwind CLI download
ifeq ($(UNAME_S),Darwin)
  SHA256_CHECK := shasum -a 256 -c -
  ifeq ($(UNAME_M),arm64)
    TAILWIND_PLATFORM := macos-arm64
  else
    TAILWIND_PLATFORM := macos-x64
  endif
else
  SHA256_CHECK := sha256sum -c -
  ifeq ($(UNAME_M),aarch64)
    TAILWIND_PLATFORM := linux-arm64
  else
    TAILWIND_PLATFORM := linux-x64
  endif
endif

TAILWIND_URL := https://github.com/tailwindlabs/tailwindcss/releases/download/v$(TAILWIND_VERSION)/tailwindcss-$(TAILWIND_PLATFORM)
TAILWIND_SHA256 := $(TAILWIND_SHA256_$(TAILWIND_PLATFORM))

.PHONY: help dev build release css watch-css setup seed clean check test tailwind-verified

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-14s\033[0m %s\n", $$1, $$2}'

# ---------------------------------------------------------------------------
# Development
# ---------------------------------------------------------------------------

dev: css ## Build CSS then run the dev server
	cargo run --bin coterie

watch-css: tailwind-verified ## Rebuild CSS on file changes (run in a second terminal)
	$(TAILWIND_BIN) -i static/input.css -o static/style.css --watch

# ---------------------------------------------------------------------------
# Build
# ---------------------------------------------------------------------------

css: tailwind-verified ## Build Tailwind CSS (minified)
	$(TAILWIND_BIN) -i static/input.css -o static/style.css --minify

check: css ## Compile-check everything (CSS + Rust)
	cargo check

build: css ## Debug build (CSS + Rust)
	cargo build

release: css ## Release build (CSS + Rust)
	cargo build --release

test: css ## Run tests
	cargo test

# ---------------------------------------------------------------------------
# Setup & utilities
# ---------------------------------------------------------------------------

$(TAILWIND_BIN): ## Download Tailwind CLI if missing
	@echo "Downloading tailwindcss v$(TAILWIND_VERSION) for $(TAILWIND_PLATFORM)..."
	@curl -fsSL $(TAILWIND_URL) -o $(TAILWIND_BIN).download
	@echo "$(TAILWIND_SHA256)  $(TAILWIND_BIN).download" | $(SHA256_CHECK) >/dev/null \
		|| { rm -f $(TAILWIND_BIN).download; \
		     echo "tailwindcss download does not match the pinned SHA-256; not installed." >&2; exit 1; }
	@chmod +x $(TAILWIND_BIN).download
	@mv $(TAILWIND_BIN).download $(TAILWIND_BIN)
	@echo "Done."

# The download rule only runs when the binary is missing, so a binary
# that is already there is checked here, before anything executes it.
tailwind-verified: $(TAILWIND_BIN)
	@echo "$(TAILWIND_SHA256)  $(TAILWIND_BIN)" | $(SHA256_CHECK) >/dev/null \
		|| { echo "$(TAILWIND_BIN) does not match the pinned SHA-256 for tailwindcss v$(TAILWIND_VERSION) ($(TAILWIND_PLATFORM)); not running it. Delete it and re-run to download the pinned binary." >&2; exit 1; }

setup: tailwind-verified ## First-time setup (download tools, build CSS)
	$(MAKE) css
	@echo ""
	@echo "Setup complete. Copy .env.example to .env and fill in your values, then:"
	@echo "  make dev     - start the development server"
	@echo "  make seed    - populate test data"

seed: ## Seed the database with test data
	cargo run --bin seed

clean: ## Remove build artifacts
	cargo clean
	rm -f static/style.css
	rm -f $(TAILWIND_BIN)
