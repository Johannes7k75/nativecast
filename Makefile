# `make` alone lists everything there is.
.DEFAULT_GOAL := help
# Without -f, so that web/compose.override.yml counts as well.
COMPOSE := docker compose --project-directory web
WEB_CRATE := --manifest-path web/client/Cargo.toml --target wasm32-unknown-unknown
export CC_wasm32_unknown_unknown := clang

.PHONY: help build run web setup-web up down logs check test e2e test-all fmt

help: ## Diese Übersicht
	@awk -F ':.*## ' '/^##@/ { printf "\n%s\n", substr($$0, 5) } /^[a-z0-9-]+:.*## / { printf "  make %-10s %s\n", $$1, $$2 }' $(MAKEFILE_LIST)

##@ App
build: ## App bauen (target/release/nativecast)
	cargo build --release

run: ## App bauen und starten, z. B. make run ARGS="--help"
	cargo run --release -- $(ARGS)

##@ Webseite zum Zuschauen
up: ## Webseite und Relay bauen und starten (http://localhost:8080)
	$(COMPOSE) up --build

down: ## Webseite und Relay beenden
	$(COMPOSE) down

logs: ## Ausgaben der laufenden Container
	$(COMPOSE) logs --follow --tail 100

web: ## Webseite ohne Docker bauen (web/dist)
	web/build.sh

setup-web: ## Werkzeuge für "make web" und "make check" installieren
	@test -d "$$(rustc --print target-libdir --target wasm32-unknown-unknown)" || rustup target add wasm32-unknown-unknown || \
		{ echo "Ohne rustup, zum Beispiel unter Arch: sudo pacman -S rust-wasm" >&2; exit 1; }
	cargo install wasm-bindgen-cli --locked --version "$$(sed -n 's/^wasm-bindgen = "=\(.*\)"/\1/p' web/client/Cargo.toml)"

##@ Prüfen
check: web ## Rust und TypeScript prüfen
	cargo fmt --check
	cargo fmt --check --manifest-path web/client/Cargo.toml
	cargo clippy --release --locked -- -D warnings
	cargo clippy --release --locked $(WEB_CRATE) -- -D warnings

test: ## Tests der App
	cargo test --release

e2e: build ## Stream zwischen zwei Instanzen auf diesem Rechner (Linux)
	bash ci/e2e-linux.sh

test-all: ## Alles prüfen, was unter Linux geht, z. B. make test-all ARGS="--only relay"
	bash ci/all-linux.sh $(ARGS)

fmt: ## Rust formatieren
	cargo fmt
	cargo fmt --manifest-path web/client/Cargo.toml
