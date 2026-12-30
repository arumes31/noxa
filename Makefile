# Makefile for noxa
# Common developer tasks. Targets are phony unless they produce a file.

CARGO       ?= cargo
DOCKER      ?= docker
NOXA_IMAGE ?= noxa:dev
NOXA_BACKUP_IMAGE ?= noxa-backup:dev
export NOXA_IMAGE NOXA_BACKUP_IMAGE
BINARY       = bin/noxa

# One cross-platform calculator supplies an exact tag version or a deterministic
# commit/dirty-tree development version without rewriting tracked files.
VERSION_TOOL = $(CARGO) run --manifest-path rust/Cargo.toml --locked -p noxa-cmd-version --
NOXA_UPDATE_REPO ?= arumes31/noxa
NOXA_UPDATE_PUBLIC_KEYS ?=

.PHONY: all build client-build run version version-check pre-push migrate test fmt clippy docker-build compose-up compose-down compose-logs chaos chaos-webrtc profile-db webrtc-load clean help

all: build

## build: compile the Rust server binary into ./bin
build:
	@set -e; \
	eval "$$($(VERSION_TOOL) -format github | sed 's/^/export /')"; \
	export NOXA_UPDATE_REPO="$(NOXA_UPDATE_REPO)" NOXA_UPDATE_PUBLIC_KEYS="$(NOXA_UPDATE_PUBLIC_KEYS)" CARGO_PROFILE_RELEASE_STRIP=symbols; \
	$(CARGO) build --manifest-path rust/Cargo.toml --release --locked -p noxa-cmd-server --bin noxa-server; \
	mkdir -p bin; \
	cp rust/target/release/noxa-server $(BINARY)

## client-build: build the Rust desktop client with embedded version metadata
client-build:
	@set -e; \
	eval "$$($(VERSION_TOOL) -format github | sed 's/^/export /')"; \
	export NOXA_UPDATE_REPO="$(NOXA_UPDATE_REPO)" NOXA_UPDATE_PUBLIC_KEYS="$(NOXA_UPDATE_PUBLIC_KEYS)" CARGO_PROFILE_RELEASE_STRIP=symbols; \
	$(CARGO) build --manifest-path rust/Cargo.toml --release --locked -p noxa-cmd-client --bin noxa-client; \
	mkdir -p bin; \
	cp rust/target/release/noxa-client bin/noxa-client

## run: run the server locally
run:
	$(CARGO) run --manifest-path rust/Cargo.toml --locked -p noxa-cmd-server --bin noxa-server

## version: print the exact version for the current source state
version:
	$(VERSION_TOOL)

## version-check: verify all tracked package versions match VERSION
version-check:
	$(VERSION_TOOL) -check

## pre-push: run fast local checks before pushing to CI
pre-push: version-check
	@set -e; \
	echo "Checking rustfmt..."; \
	$(CARGO) fmt --manifest-path rust/Cargo.toml --all --check; \
	echo "Running clippy..."; \
	$(CARGO) clippy --manifest-path rust/Cargo.toml --workspace --all-targets --locked -- -D warnings; \
	echo "Running frontend lint..."; \
	(cd client/frontend && node scripts/lint.mjs); \
	echo "Running Rust workspace tests..."; \
	$(CARGO) test --manifest-path rust/Cargo.toml --workspace --locked; \
	echo "Pre-push verification passed successfully!"

## migrate: run database migrations
migrate:
	$(CARGO) run --manifest-path rust/Cargo.toml --locked -p noxa-cmd-migrate --bin noxa-migrate

## test: run the full Rust workspace test suite
test:
	$(CARGO) test --manifest-path rust/Cargo.toml --workspace --locked

## fmt: format all Rust sources
fmt:
	$(CARGO) fmt --manifest-path rust/Cargo.toml --all

## clippy: run clippy across the Rust workspace
clippy:
	$(CARGO) clippy --manifest-path rust/Cargo.toml --workspace --all-targets --locked -- -D warnings

## docker-build: build the $(NOXA_IMAGE) image from the Dockerfile
docker-build:
	@set -e; \
	version_args="$$($(VERSION_TOOL) -format docker)"; \
	$(DOCKER) build $$version_args \
		--build-arg NOXA_UPDATE_REPO=$(NOXA_UPDATE_REPO) \
		-t $(NOXA_IMAGE) .

## compose-up: build and start the full stack (noxa + postgres) detached
compose-up:
	@set -e; \
	version_args="$$($(VERSION_TOOL) -format docker)"; \
	$(DOCKER) compose build $$version_args --build-arg NOXA_UPDATE_REPO=$(NOXA_UPDATE_REPO)
	$(DOCKER) compose up -d --no-build

## compose-down: stop and remove the compose stack (containers, networks)
compose-down:
	$(DOCKER) compose down

## compose-logs: tail logs from all compose services
compose-logs:
	$(DOCKER) compose logs -f --tail=100

## chaos: run the database chaos drill against the running compose stack (467)
chaos:
	./scripts/chaos-db.sh

## chaos-webrtc: run the 100-client Opus profile through a toxic TURN/TCP relay (917)
chaos-webrtc:
	bash ./scripts/chaos-webrtc.sh

## profile-db: EXPLAIN ANALYZE the hot chat and permission queries (701)
profile-db:
	psql "$(DATABASE_URL)" -v ON_ERROR_STOP=1 -f scripts/profile-hot-queries.sql

## webrtc-load: simulate 100 authenticated Opus publishers against the SFU (916)
webrtc-load:
	$(CARGO) run --manifest-path rust/Cargo.toml --locked -p noxa-cmd-loadtest --bin noxa-loadtest -- -clients 100 -webrtc $(LOADTEST_ARGS)

## clean: remove local build artifacts
clean:
	rm -rf bin out dist

## help: print this help
help:
	@awk 'BEGIN {printf "\nUsage:\n  make <target>\n\nTargets:\n"} \
	/^## [a-zA-Z_-]+:/ { line = substr($$0, 4); colon = index(line, ":"); \
	  printf "  %-16s %s\n", substr(line, 1, colon - 1), substr(line, colon + 2) }' $(MAKEFILE_LIST)
