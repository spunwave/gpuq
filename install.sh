#!/bin/sh
# Install gpuq, or upgrade it, and start it as a service.
#
#   curl -fsSL https://raw.githubusercontent.com/spunwave/gpuq/main/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/spunwave/gpuq/main/install.sh | sh -s -- --system
#
# Without options: for you alone, in ~/.local, as a systemd user service. No root needed.
#
# Options:
#   --system         for every user of this machine: in /usr/local, as a system service. Uses
#                    sudo when not root, after saying what it will change. Root always gets this.
#   --uninstall      stop the service and remove what this script installed (with --system for
#                    a system install); the config and the state stay
#   --purge          with --uninstall: delete the config and the state too
#   --version X.Y.Z  a given release instead of the latest
#   --no-setup       install the files, but no config and no service
#   --bindir DIR     put only the binary in DIR, nothing else
#   --yes            do not ask before using sudo
#
# The download is checked against the release's SHA256SUMS. The rest is done by `gpuq setup`,
# which keeps an existing config. Running this again upgrades gpuq.
set -eu

# Everything is in functions and starts on the last line, so that a download cut short runs
# nothing.
main() {
    repo=spunwave/gpuq
    system=
    bindir=
    version=
    setup=1
    uninstall=
    purge=
    yes=
    sudo=

    while [ $# -gt 0 ]; do
        case $1 in
        --system) system=1 ;;
        --uninstall) uninstall=1 ;;
        --purge) purge=--purge ;;
        --no-setup) setup= ;;
        --yes | -y) yes=1 ;;
        --bindir)
            [ $# -ge 2 ] || die "--bindir needs a directory"
            bindir=$2
            shift
            ;;
        --version)
            [ $# -ge 2 ] || die "--version needs a version"
            version=${2#v}
            shift
            ;;
        -h | --help)
            sed -n '2,21s/^# \{0,1\}//p' "$0" 2>/dev/null || echo "see the comment at the top of install.sh"
            exit 0
            ;;
        *) die "unknown option $1 (see --help)" ;;
        esac
        shift
    done
    [ -z "$purge" ] || [ -n "$uninstall" ] || die "--purge goes with --uninstall"

    [ "$(uname -s)" = Linux ] || die "gpuq runs on Linux only"
    if [ -n "$bindir" ]; then
        # Only the binary, as asked.
        setup=
        prefix=
    else
        [ "$(id -u)" -ne 0 ] || system=1
        if [ -n "$system" ]; then
            prefix=/usr/local
        else
            [ -n "${HOME:-}" ] || die "HOME is not set"
            prefix=$HOME/.local
        fi
        bindir=$prefix/bin
    fi

    if [ -n "$uninstall" ]; then
        uninstall_gpuq
    else
        install_gpuq
    fi
}

die() {
    echo "install.sh: $*" >&2
    exit 1
}

# Set $sudo when $bindir cannot be written without it.
need_root() {
    [ "$(id -u)" -ne 0 ] || return 0
    dir=$bindir
    while [ ! -d "$dir" ]; do dir=$(dirname "$dir"); done
    if [ -n "$system" ] || [ ! -w "$dir" ]; then
        # An install for one user stays without root: sudo would set up the whole machine.
        [ -n "$system" ] || [ -z "$prefix" ] ||
            die "you cannot write to $dir. Make it yours, or use --system to install for every user"
        command -v sudo >/dev/null || die "this needs root and sudo is missing; run it as root"
        sudo=sudo
    fi
}

# Ask before sudo, when someone is there to answer.
confirm() {
    if [ -n "$yes" ] || ! (: </dev/tty) 2>/dev/null; then return 0; fi
    printf 'Continue? [Y/n] ' >/dev/tty
    read -r answer </dev/tty || answer=n
    case $answer in
    '' | [Yy]*) ;;
    *) die "stopped, nothing was changed" ;;
    esac
}

# The files besides the binary and the man pages: SOURCE-IN-TARBALL DESTINATION
extra_files() {
    echo "completions/gpuq.bash share/bash-completion/completions/gpuq"
    echo "completions/gpuq.fish share/fish/vendor_completions.d/gpuq.fish"
    # zsh reads no such directory in a home.
    [ -z "$system" ] || echo "completions/_gpuq share/zsh/site-functions/_gpuq"
}

# A gpuq that a package manager installed: two copies would only confuse.
check_no_package() {
    [ -e /usr/bin/gpuq ] || return 0
    if dpkg -S /usr/bin/gpuq >/dev/null 2>&1 || rpm -qf /usr/bin/gpuq >/dev/null 2>&1 ||
        pacman -Qo /usr/bin/gpuq >/dev/null 2>&1; then
        die "gpuq is already installed as a package. Upgrade the package, then run: gpuq setup"
    fi
}

install_gpuq() {
    case $(uname -m) in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) die "no prebuilt binary for $(uname -m); build it from source: https://github.com/$repo" ;;
    esac
    [ -z "$prefix" ] || check_no_package

    command -v curl >/dev/null || die "needs curl"
    command -v tar >/dev/null || die "needs tar"
    if command -v sha256sum >/dev/null; then
        sha256() { sha256sum "$1" | cut -d' ' -f1; }
    elif command -v shasum >/dev/null; then
        sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
    else
        die "needs sha256sum or shasum"
    fi

    if [ -z "$version" ]; then
        # /releases/latest redirects to /releases/tag/vX.Y.Z; no API token or rate limit involved.
        url=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest") ||
            die "cannot reach github.com"
        version=${url##*/v}
        case $version in
        [0-9]*.[0-9]*.[0-9]*) ;;
        *) die "cannot tell the latest version from $url" ;;
        esac
    fi

    name="gpuq-$version-$arch-unknown-linux-musl"
    base="https://github.com/$repo/releases/download/v$version"
    tmp=$(mktemp -d)
    trap 'rm -rf "${tmp:?}"' EXIT
    trap 'exit 1' HUP INT TERM

    echo "Downloading gpuq $version for $arch"
    curl -fsSL -o "$tmp/$name.tar.gz" "$base/$name.tar.gz" || die "download failed: $base/$name.tar.gz"
    curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" || die "download failed: $base/SHA256SUMS"

    want=$(awk -v f="$name.tar.gz" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
    [ -n "$want" ] || die "$name.tar.gz is not listed in SHA256SUMS"
    got=$(sha256 "$tmp/$name.tar.gz")
    [ "$got" = "$want" ] || die "checksum mismatch for $name.tar.gz: expected $want, got $got"
    echo "Checksum OK"

    tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
    from=$tmp/$name
    [ -f "$from/gpuq" ] || die "the tarball has no gpuq binary"
    # Releases up to 0.5.0 have no `gpuq setup`. Not asked of the binary itself: nothing can run
    # from a /tmp mounted noexec.
    has_setup=
    if [ -f "$from/man/gpuq-setup.1" ]; then has_setup=1; fi

    need_root
    if [ -n "$sudo" ]; then
        echo
        echo "With sudo, this will:"
        echo "  - install $bindir/gpuq"
        [ -z "$prefix" ] || echo "  - install its man pages and shell completions in $prefix/share"
        if [ -n "$setup" ] && [ -n "$has_setup" ]; then
            echo "  - run \`gpuq setup\`: create a gpuq system user, write /etc/gpuq/config.toml if"
            echo "    there is none, install and start gpuq.service, and add you to the gpuq group"
        fi
        confirm
    fi

    $sudo mkdir -p "$bindir"
    # Renamed into place, so that an upgrade that fails halfway leaves the old one.
    $sudo install -m 0755 "$from/gpuq" "$bindir/gpuq.new" || {
        $sudo rm -f "${bindir:?}/gpuq.new"
        die "could not write to $bindir"
    }
    $sudo mv -f "$bindir/gpuq.new" "$bindir/gpuq"
    if [ -n "$prefix" ]; then
        $sudo mkdir -p "$prefix/share/man/man1"
        $sudo install -m 0644 "$from"/man/*.1 "$prefix/share/man/man1/"
        extra_files | while read -r src dest; do
            $sudo mkdir -p "$(dirname "$prefix/$dest")"
            $sudo install -m 0644 "$from/$src" "$prefix/$dest"
        done
    fi
    echo "Installed $bindir/gpuq ($("$bindir/gpuq" --version))"
    echo

    if [ -n "$setup" ] && [ -n "$has_setup" ]; then
        $sudo "$bindir/gpuq" setup ||
            die "gpuq is installed but not set up. Fix the above, then run: ${sudo:+sudo }$bindir/gpuq setup"
    elif [ -n "$setup" ]; then
        cat <<END
gpuq $version has no \`gpuq setup\` yet. By hand:
  mkdir -p ~/.config/gpuq
  printf '[llm]\\nbackend = "none"\\n' > ~/.config/gpuq/config.toml
  $bindir/gpuq daemon
END
    fi
    path_note
}

path_note() {
    case :${PATH:-}: in
    *:"$bindir":*) return 0 ;;
    esac
    echo
    echo "$bindir is not on your PATH yet. Add it, then open a new terminal:"
    case ${SHELL:-} in
    */fish) echo "  fish_add_path $bindir" ;;
    */zsh) echo "  echo 'export PATH=\"$bindir:\$PATH\"' >> ~/.zshrc" ;;
    *) echo "  echo 'export PATH=\"$bindir:\$PATH\"' >> ~/.bashrc" ;;
    esac
}

uninstall_gpuq() {
    [ -n "$prefix" ] || die "--uninstall does not go with --bindir: just delete the binary"
    if [ ! -e "$bindir/gpuq" ]; then
        other="with --system"
        [ -z "$system" ] || other="without --system"
        die "there is no $bindir/gpuq (installed $other, or as a package?)"
    fi
    need_root
    if [ -n "$sudo" ]; then
        echo "With sudo, this will stop gpuq.service and remove it, $bindir/gpuq, its man pages"
        echo "and its completions${purge:+, then /etc/gpuq/config.toml, /var/lib/gpuq and the gpuq user and group}."
        confirm
    fi
    if "$bindir/gpuq" setup --help >/dev/null 2>&1; then
        # shellcheck disable=SC2086 # empty or one word
        $sudo "$bindir/gpuq" setup --remove $purge
    fi
    $sudo rm -f "${bindir:?}/gpuq"
    $sudo rm -f "${prefix:?}/share/man/man1/gpuq.1" "${prefix:?}/share/man/man1/"gpuq-*.1
    extra_files | while read -r _ dest; do
        $sudo rm -f "${prefix:?}/${dest:?}"
    done
    echo "Removed $bindir/gpuq"
}

main "$@"
