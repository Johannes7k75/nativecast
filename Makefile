# `make` alone lists everything there is.
.DEFAULT_GOAL := help
COMPOSE := docker compose -f web/compose.yml
WEB_CRATE := --manifest-path web/client/Cargo.toml --target wasm32-unknown-unknown
export CC_wasm32_unknown_unknown := clang

.PHONY: help build run web setup-web up up-local down logs check test e2e fmt

help: ## Diese Übersicht
	@awk -F ':.*## ' '/^##@/ { printf "\n%s\n", substr($$0, 5) } /^[a-z0-9-]+:.*## / { printf "  make %-10s %s\n", $$1, $$2 }' $(MAKEFILE_LIST)

##@ App
build: ## App bauen (target/release/nativecast)
	cargo build --release

run: ## App bauen und starten, z. B. make run ARGS="--help"
	cargo run --release -- $(ARGS)

##@ Webseite zum Zuschauen
up: ## Webseite, Relay und Tunnel bauen und starten
	$(COMPOSE) up --build

up-local: ## Dasselbe ohne Tunnel (http://localhost:8080)
	$(COMPOSE) up --build web relay

down: ## Webseite, Relay und Tunnel beenden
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

fmt: ## Rust formatieren
	cargo fmt
	cargo fmt --manifest-path web/client/Cargo.toml
