# Shortcuts for the commands in CONTRIBUTING.md. Each target is one or two cargo or mdbook
# commands; run them directly if you prefer. `make` alone lists the targets.

.PHONY: help check fmt lint test build release bench datasets docs serve python server clean

help: ## List the targets
	@grep -E '^[a-z-]+:.*## ' $(MAKEFILE_LIST) | awk -F ':.*## ' '{printf "  %-10s %s\n", $$1, $$2}'

check: ## What CI runs: formatting, lints and tests (run before every commit)
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	cargo test

fmt: ## Format the code
	cargo fmt

lint: ## Clippy, warnings as errors
	cargo clippy --all-targets -- -D warnings

test: ## Every crate's tests
	cargo test

build: ## Debug build of every crate
	cargo build

release: ## Release build: target/release/vajradb-{server,cli,mqtt,opcua}
	cargo build --release

bench: ## Compression benchmark on a synthetic signal
	cargo run --release -p vajradb-cli -- bench

datasets: ## Compression benchmark on the public datasets (downloads them once)
	scripts/public-datasets.sh

docs: ## Build the docs (mdBook) into target/book/
	mdbook build

serve: ## Serve the docs locally, rebuilding on change
	mdbook serve

python: ## The Python client's tests (python/), against the server's debug build
	cargo build -p vajradb-server
	cd python && uv run --python 3.12 pytest

server: ## Run the server on 127.0.0.1:8650, data in ./data
	cargo run --release -p vajradb-server

clean: ## Remove the build cache (debug and release builds); keeps target/datasets
	cargo clean --profile dev
	cargo clean --release
