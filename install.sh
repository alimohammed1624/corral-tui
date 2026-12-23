#!/bin/sh
# curl -fsSL https://raw.githubusercontent.com/alimohammed1624/corral-tui/main/install.sh | sh
# Keep the call to main last so a truncated script cannot start installing.

err() {
    printf 'corral-install: %s\n' "$*" >&2
    exit 1
}

download() {
    curl -q -fsSL --proto "$protocol" --proto-redir '=https' --retry 2 \
        --connect-timeout 10 --max-time 120 -o "$tmp/$1" "$base/$1" ||
        err "download failed for $base/$1"
}

main() {
    set -eu
    repo=alimohammed1624/corral-tui
    platform="$(uname -s)/$(uname -m)"
    case "$platform" in
        Linux/x86_64|Linux/amd64) target=x86_64-unknown-linux-musl ;;
        Linux/aarch64|Linux/arm64) target=aarch64-unknown-linux-musl ;;
        *) err "no prebuilt binary for $platform. On Linux with Rust, run
    cargo install --git https://github.com/$repo --locked" ;;
    esac
    for tool in curl tar awk mktemp; do
        command -v "$tool" >/dev/null 2>&1 || err "missing $tool"
    done
    name=corral-$target
    asset=$name.tar.gz
    version=${CORRAL_VERSION:-latest}
    case "$version" in
        latest) base="https://github.com/$repo/releases/latest/download" ;;
        *) version=v${version#v}
           base="https://github.com/$repo/releases/download/$version" ;;
    esac
    protocol='=https'
    if [ -n "${CORRAL_DOWNLOAD_BASE:-}" ]; then
        base=${CORRAL_DOWNLOAD_BASE%/}
        case "$base" in
            file://*) protocol='=file' ;;
            http://127.0.0.1:*|http://localhost:*) protocol='=http' ;;
        esac
    fi
    dir=${CORRAL_INSTALL_DIR:-${HOME:?set HOME or CORRAL_INSTALL_DIR}/.local/bin}
    case "$dir" in /*) ;; *) dir="$(pwd)/$dir" ;; esac
    mkdir -p "$dir" || err "cannot create $dir"
    [ ! -d "$dir/corral" ] || err "$dir/corral is a directory"
    tmp=$(mktemp -d "$dir/.corral.XXXXXXXX") || err "cannot write to $dir"
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM

    echo "Installing corral $version for $target"
    download SHA256SUMS
    download "$asset"
    expected=$(awk -v n="$asset" 'NF == 2 && ($2 == n || $2 == "*" n) {print tolower($1)}' "$tmp/SHA256SUMS")
    [ -n "$expected" ] || err "missing checksum for $asset"
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum <"$tmp/$asset")
    elif command -v shasum >/dev/null 2>&1; then
        actual=$(shasum -a 256 <"$tmp/$asset")
    else
        err "need sha256sum or shasum to verify the download"
    fi
    [ "$expected" = "${actual%% *}" ] || err "checksum mismatch for $asset"
    echo "Checksum verified."
    # Only stream the binary to a fresh file, never unpack archive paths.
    tar -xzOf "$tmp/$asset" "$name/corral" >"$tmp/corral" || err "cannot extract $asset"
    chmod 755 "$tmp/corral"
    installed=$("$tmp/corral" --version </dev/null) || err "cannot run downloaded corral"
    case "$installed" in 'corral '[0-9]*) ;; *) err "unexpected version output" ;; esac
    [ "$version" = latest ] || [ "$installed" = "corral ${version#v}" ] || err "wrong version"
    mv -f "$tmp/corral" "$dir/corral" || err "cannot install into $dir"
    echo "Installed $installed to $dir/corral"
    case ":${PATH:-}:" in
        *":$dir:"*) ;;
        *) printf 'Add this line to your shell profile, then open a new terminal\n    %s\n' "export PATH=\"$dir:\$PATH\"" ;;
    esac
    echo "Run corral to connect, or corral --demo to try it locally."
}

main "$@"
