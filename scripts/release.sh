#!/usr/bin/env bash
# Local fallback on Linux, with both Rust musl targets
# and (to publish) gh. Usage: scripts/release.sh v0.1.0 [--dry-run]
# Actions also uses --check and --package DIR to share validation and packaging.
set -euo pipefail

die() { echo "release: $*" >&2; exit 1; }
cd "$(dirname "$0")/.."
tag=${1:-}
mode=${2:-publish}
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || die "expected vX.Y.Z"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[[ "$tag" == "v$version" ]] || die "expected v$version"
notes=$(awk -v v="$version" '
    /^## \[/ { if (on) exit; on = index($0, "## [" v "]") == 1; next }
    on && !/^\[[^]]+\]: / { print }
' CHANGELOG.md)
[[ -n "${notes//[[:space:]]/}" ]] || die "missing release notes for $version"
case "$mode" in
    --check) exit 0 ;;
    --package) [[ $# == 3 ]] || die "expected binary directory" ;;
    --dry-run) [[ $# == 2 ]] || die "unexpected arguments" ;;
    publish)
        [[ $# == 1 ]] || die "unexpected arguments"
        command -v gh >/dev/null || die "gh is required"
        gh auth status
        [[ $(git branch --show-current) == main && -z $(git status --porcelain) ]] || die "need a clean main"
        sha=$(git rev-parse HEAD)
        remote=$(git ls-remote origin refs/heads/main)
        [[ ${remote%%[[:space:]]*} == "$sha" ]] || die "push main first"
        git rev-parse -q --verify "refs/tags/$tag" >/dev/null && die "tag already exists"
        remote=$(git ls-remote origin "refs/tags/$tag")
        [[ -z "$remote" ]] || die "tag already exists on origin"
        cargo fmt --all --check
        cargo clippy --locked --workspace --all-targets -- -D warnings
        cargo test --locked --workspace
        ;;
    *) die "expected vX.Y.Z [--dry-run]" ;;
esac

targets=(x86_64-unknown-linux-musl aarch64-unknown-linux-musl)
out=${CARGO_TARGET_DIR:-target}
mkdir -p "$out/dist"
dist=$(cd "$out/dist" && pwd)
work=$(mktemp -d "$out/corral-release.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
# Both musl targets ship the CRT and libc needed by rust-lld.
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
archives=()
for target in "${targets[@]}"; do
    if [[ "$mode" == --package ]]; then
        bin=$3/$target/corral
    else
        CORRAL_RELEASE=1 CARGO_PROFILE_RELEASE_STRIP=true cargo build --release --locked --target "$target" --bin corral
        bin=$out/$target/release/corral
    fi
    info=$(file "$bin")
    echo "$info"
    grep -Eq 'static(-pie)? linked|statically linked' <<< "$info" || die "expected static $target"
    name=corral-$target
    mkdir "$work/$name"
    install -m 755 "$bin" "$work/$name/corral"
    cp README.md LICENSE CHANGELOG.md "$work/$name/"
    tar -C "$work" --owner=0 --group=0 --numeric-owner -czf "$dist/$name.tar.gz" "$name"
    archives+=("$name.tar.gz")
done
(cd "$dist" && sha256sum "${archives[@]}" > SHA256SUMS)
printf '%s\n' "$notes" > "$dist/RELEASE_NOTES.md"
echo "Packaged in $dist"
[[ "$mode" != --package ]] || exit 0
CORRAL_VERSION="$tag" CORRAL_DOWNLOAD_BASE="file://$dist" CORRAL_INSTALL_DIR="$work/bin" sh install.sh
[[ "$mode" != --dry-run ]] || exit 0

[[ $(git rev-parse HEAD) == "$sha" && -z $(git status --porcelain) ]] || die "tree changed during build"
git tag -a "$tag" -m "corral $tag" "$sha"
git push origin "refs/tags/$tag"
pre=()
[[ "$tag" == *-* ]] && pre=(--prerelease)
gh release create "$tag" --verify-tag --title "corral $tag" --notes-file "$dist/RELEASE_NOTES.md" \
    "${pre[@]}" "${archives[@]/#/$dist/}" "$dist/SHA256SUMS"
