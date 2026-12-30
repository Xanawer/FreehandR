#!/bin/bash
# A public repository's Actions artifacts are readable by signed-in users. Encrypt before every upload.
set -euo pipefail
umask 077
. "$(dirname "$0")/release-lib.sh"
tools="${RUNNER_TEMP:?}/preview-age"
case "${1:-}" in
    install)
        case "$(uname -s)-$(uname -m)" in
            Darwin-arm64)
                spec=darwin-arm64
                sha=4df1e454ac5385da12332df159e74c1c834cd59aac80dc084d0dcac3a9ce4876 ;;
            Linux-x86_64)
                spec=linux-amd64
                sha=63d2f666efd5456eff86c956449ecb322f2b6eb6c5a5af4714ebb318650867cd ;;
            *) fh_die 'unexpected host for encrypted preview' ;;
        esac
        mkdir "$tools"
        cd "$tools"
        url="https://github.com/FiloSottile/age/releases/download/v1.4.0/age-v1.4.0-$spec.tar.gz"
        curl --proto '=https' -fsSL --retry 3 "$url" -o age.tar.gz
        echo "$sha  age.tar.gz" | shasum -a 256 -c -
        tar -xzf age.tar.gz --strip-components=1 age/age age/age-keygen
        "$tools/age" --version
        exit 0 ;;
    check|linux|macos|signed|open) ;;
    *) fh_die 'expected install, check, linux, macos, signed or open' ;;
esac

version="$(fh_version Cargo.toml)"
file="dist/freehand-rust-$version.dmg"
recipient="${PREVIEW_RECIPIENT:-}"
case "$1" in
    check)
        [[ "$recipient" =~ ^age1[a-z0-9]+$ ]] || fh_die 'supply a public age recipient for private-preview'
        "$tools/age" -r "$recipient" </dev/null >/dev/null
        exit 0 ;;
    linux) file="dist/freehandr-$version-linux-x86_64.tar.gz" ;;
    signed|open)
        # This separate identity can open only the intermediate. The recipient's private key stays off CI.
        [[ -n "${PREVIEW_NOTARY_IDENTITY:-}" ]] || fh_die 'configure FH_PREVIEW_NOTARY_IDENTITY'
        key="$(mktemp "$RUNNER_TEMP/notary-identity.XXXXXX")"
        trap 'rm -f "$key"' EXIT
        printf '%s\n' "$PREVIEW_NOTARY_IDENTITY" > "$key"
        unset PREVIEW_NOTARY_IDENTITY
        if [[ "$1" == open ]]; then
            [[ -s "$file.age" && ! -e "$file" ]] || fh_die 'expected only the encrypted signed image'
            "$tools/age" -d -i "$key" -o "$file" "$file.age"
            rm "$file.age"
            exit 0
        fi
        recipient="$("$tools/age-keygen" -y < "$key")" ;;
esac
[[ "$recipient" =~ ^age1[a-z0-9]+$ ]] || fh_die 'missing or invalid public age recipient'
[[ -f "$file" && -s "$file" && ! -L "$file" && ! -e "$file.age" ]] || fh_die 'unexpected preview package'
"$tools/age" -r "$recipient" -o "$file.age" "$file"
[[ -s "$file.age" ]] || fh_die 'age did not write the preview'
rm "$file"
