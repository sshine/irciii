# Default recipe: list available commands
default:
    @just --list

# Format all code (Rust + Nix + Markdown)
fmt:
    treefmt

# Check formatting (Rust + Nix + Markdown)
fmt-check:
    treefmt --fail-on-change --no-cache

# Run clippy lints
lint:
    cargo clippy --all-targets --all-features -- -D warnings

# Run all tests
test:
    cargo test --all-features

# Run tests with verbose output
test-verbose:
    cargo test --all-features -- --nocapture

# Run network tests (connects to irc.libera.chat)
test-net:
    cargo test -p irciii-daemon -- --ignored

# Build release
build:
    cargo build --release --all-features

# Generate documentation
doc *args='':
    cargo doc --no-deps --all-features {{args}}

readme_args := "--project-root crates/irciii --no-title --no-license --no-badges"

# Regenerate README.md from the irciii crate docs
readme:
    cargo readme {{readme_args}} > README.md

# Check README.md is in sync with the crate docs
readme-check:
    cargo readme {{readme_args}} | diff - README.md

release_targets := "x86_64-unknown-linux-musl aarch64-unknown-linux-musl"
macos_target := "aarch64-apple-darwin"

# Assert the release tag names the version cargo would build
check-version version:
    @pkgid="$(cargo pkgid -p irciii)"; crate="v${pkgid##*#}"; \
    if [ "$crate" != "{{version}}" ]; then \
        echo "tag {{version}} does not match crate version $crate" >&2; exit 1; \
    fi

# Build the static release artifacts and their checksums into dist/
dist version: (check-version version)
    rm -rf dist && mkdir -p dist
    for target in {{release_targets}}; do \
        cargo build --release --locked --target "$target" -p irciii; \
        name="irciii-{{version}}-$target"; \
        tar -czf "dist/$name.tar.gz" -C "target/$target/release" irciii; \
        ( cd dist && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256" ); \
    done
    @ls -1 dist

# The GitHub Release workflow runs on Linux and cannot build a macOS binary,
# so this artifact is built by hand on a Mac with `just release-macos`.
#
# Build the macOS release tarball and its checksum into dist/
dist-macos version: (check-version version)
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p dist
    cargo build --release --locked --target {{macos_target}} -p irciii
    name="irciii-{{version}}-{{macos_target}}"
    tar -czf "dist/$name.tar.gz" -C "target/{{macos_target}}/release" irciii
    ( cd dist && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256" )
    ls -1 dist

# Run this on a Mac when there is no macOS CI runner; `gh` must be
# authenticated. Uploading with --clobber makes reruns replace the assets.
#
# Build the macOS tarball, smoke-test it, and upload it to a GitHub release
release-macos version: (check-version version) (dist-macos version)
    #!/usr/bin/env bash
    set -euo pipefail
    name="irciii-{{version}}-{{macos_target}}"
    smoke="$(mktemp -d)"
    trap 'rm -rf "$smoke"' EXIT
    tar -xzf "dist/$name.tar.gz" -C "$smoke"
    "$smoke/irciii" --version
    gh release upload "{{version}}" \
        "dist/$name.tar.gz" \
        "dist/$name.tar.gz.sha256" \
        --clobber

# Local builds are not bit-identical to the ones CI publishes, so hashing dist/
# would give values that never match what fetchurl downloads.
#
# Print the SRI hashes nix/binary.nix pins, read from the published release
release-hashes version:
    @for target in {{release_targets}} {{macos_target}}; do \
        case "$target" in \
            *-apple-darwin) system="${target%%-*}-darwin" ;; \
            *) system="${target%%-*}-linux" ;; \
        esac; \
        url="https://github.com/sshine/irciii/releases/download/{{version}}/irciii-{{version}}-$target.tar.gz"; \
        hash="$(nix store prefetch-file --json --hash-type sha256 "$url" | jq -r .hash)"; \
        printf '"%s" = "%s";\n' "$system" "$hash"; \
    done

# Run CI checks locally
ci: fmt-check lint test doc readme-check build
    @echo "All CI checks passed!"

# Run the client with hot-reloading of the irciii-ui dylib
dev:
    #!/usr/bin/env bash
    set -m
    cargo build -p irciii-ui
    cargo watch -w crates/irciii-ui -x 'build -p irciii-ui' &
    watcher=$!
    trap 'kill $watcher 2>/dev/null' EXIT
    cargo run -p irciii --features irciii-client/hot-reload

# Watch for changes and run tests
watch:
    cargo watch -x test

# Clean build artifacts
clean:
    cargo clean

# Review snapshot test changes
snap:
    cargo insta test --review
