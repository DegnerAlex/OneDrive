# Copyright 2026 Alex Degner <alex@ergofox.me>
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# OneDrive client — build, package, release and dev tasks.
#
# Heavy builds run inside the `application` Docker container (the host
# needs no Rust toolchain); release publishing uses the `gh` CLI on the
# host. Bundle artifacts land in
#   application/src-tauri/target/release/bundle/{appimage,deb,rpm,pacman}

APP_NAME     := onedrive
VERSION      := $(shell grep -o '"version": *"[^"]*"' application/src-tauri/tauri.conf.json | head -1 | cut -d'"' -f4)
GITHUB_OWNER := DegnerAlex
GITHUB_REPO  := OneDrive

BUNDLE_DIR   := application/src-tauri/target/release/bundle
TARGETS      := appimage deb rpm pacman

# Container runner: `run` (one-off) keeps the dev service untouched.
IN_CONTAINER := docker compose run --rm application

.DEFAULT_GOAL := help

# ---------------------------------------------------------------------------
# Dev environment
# ---------------------------------------------------------------------------

.PHONY: dev-build
dev-build: ## Build the dev container images
	docker compose build

.PHONY: dev-up
dev-up: ## Start the dev environment (Vite + tauri dev, attaches)
	docker compose up

.PHONY: dev-up-detach
dev-up-detach: ## Start the dev environment in the background
	docker compose up -d

.PHONY: dev-stop
dev-stop: ## Stop the dev environment
	docker compose down

.PHONY: dev-logs
dev-logs: ## Tail the dev environment logs
	docker compose logs -f application

# ---------------------------------------------------------------------------
# Packaging (inside the container)
# ---------------------------------------------------------------------------

define run-bundle
	$(IN_CONTAINER) cargo tauri build --ci --bundles $(1)
endef

.PHONY: bundle-appimage
bundle-appimage: ## Build the AppImage bundle
	$(call run-bundle,appimage)

.PHONY: bundle-deb
bundle-deb: ## Build the .deb bundle
	$(call run-bundle,deb)

.PHONY: bundle-rpm
bundle-rpm: ## Build the .rpm bundle
	$(call run-bundle,rpm)

.PHONY: bundle-pacman
bundle-pacman: ## Build the Arch pacman bundle
	$(call run-bundle,pacman)

.PHONY: bundle-all
bundle-all: ## Build every Linux bundle in one pass
	$(call run-bundle,appimage deb rpm pacman)

# ---------------------------------------------------------------------------
# GitHub releases
# ---------------------------------------------------------------------------

.PHONY: release-collect
release-collect: ## Collect all bundle artifacts into dist/
	rm -rf dist && mkdir -p dist
	@find $(BUNDLE_DIR)/appimage -name '*.AppImage' ! -name 'linuxdeploy*' -exec cp {} dist/ \; 2>/dev/null || true
	@find $(BUNDLE_DIR)/deb      -name '*.deb'        -exec cp {} dist/ \; 2>/dev/null || true
	@find $(BUNDLE_DIR)/rpm      -name '*.rpm'        -exec cp {} dist/ \; 2>/dev/null || true
	@find $(BUNDLE_DIR)/pacman \( -name '*.pkg.tar.zst' -o -name '*.tar.gz' \) -exec cp {} dist/ \; 2>/dev/null || true
	@ls -lh dist/

.PHONY: release-create
release-create: ## Create a GitHub release from collected artifacts (tag = app version)
	gh release create v$(VERSION) dist/* \
		--repo $(GITHUB_OWNER)/$(GITHUB_REPO) \
		--title "OneDrive v$(VERSION)" \
		--generate-notes

.PHONY: release-draft
release-draft: ## Create a DRAFT GitHub release from collected artifacts
	gh release create v$(VERSION) dist/* \
		--repo $(GITHUB_OWNER)/$(GITHUB_REPO) \
		--draft \
		--title "OneDrive v$(VERSION)" \
		--generate-notes

.PHONY: release-upload
release-upload: ## Upload (re-)collected artifacts to an EXISTING release
	gh release upload v$(VERSION) dist/* --clobber \
		--repo $(GITHUB_OWNER)/$(GITHUB_REPO)

# Full pipeline: build every bundle, collect, publish.
.PHONY: ship
ship: bundle-all release-collect release-create ## bundle-all → release-collect → release-create

# ---------------------------------------------------------------------------
# Cleanup
# ---------------------------------------------------------------------------

.PHONY: clean
clean: ## Remove bundle artifacts and the cargo target dir
	rm -rf $(BUNDLE_DIR) dist
	rm -rf application/src-tauri/target
	rm -f application/src-tauri/gen/schemas/*-schema.json 2>/dev/null || true

.PHONY: distclean
distclean: ## `clean` + node_modules + cargo registry cache dir references
	$(MAKE) clean
	rm -rf application/node_modules application/dist

.PHONY: clear
clear: ## Full wipe: compose containers/images/volumes + ALL generated files
	# Stop and remove every project container (incl. orphans like the
	# `docker compose run` sessions), its images and the named volumes
	# (cargo-registry). Run first: the ./application bind mount is still
	# referenced by running containers.
	docker compose down --remove-orphans --rmi all --volumes
	# Everything the builds ever generated: bundles, dist/, cargo
	# target, schemas, node_modules, frontend dist.
	$(MAKE) distclean

# ---------------------------------------------------------------------------
.PHONY: help
help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "\033[36m%-16s\033[0m %s\n", $$1, $$2}'