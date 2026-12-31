#!/usr/bin/env bash
# Kyomi Connect installer tests (KYO-1076).
#
# Runs a temporary copy of scripts/connect-install.sh whose install directory
# is rewritten into the case directory, so no test can touch /usr/local/bin.
# curl, uname and sudo are stubbed; the checksum cases cover a missing file,
# an empty file, a wrong hash and no checksum tool at all.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALLER="$SCRIPT_DIR/connect-install.sh"
tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT
PASS=0
FAIL=0

pass() { printf '  PASS %s\n' "$1"; PASS=$((PASS + 1)); }
fail() { printf '  FAIL %s\n' "$1"; FAIL=$((FAIL + 1)); }

hash_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        echo "no sha256sum or shasum available to the test harness" >&2
        exit 1
    fi
}

REAL_SH="$(command -v sh)"

# A fake binary that records the arguments it was invoked with.
fake_binary="$tmpdir/fake-kyomi-connect"
cat > "$fake_binary" <<'EOF'
#!/bin/sh
printf '%s\n' "$@" > "$TEST_SETUP_ARGS"
EOF
fake_hash="$(hash_file "$fake_binary")"

# Run the installer under a controlling terminal, since it reads /dev/tty when
# it starts setup. macOS and util-linux script(1) take different arguments.
run_under_tty() {
    if script -q -c : /dev/null >/dev/null 2>&1; then
        script -qec "$*" /dev/null >/dev/null
    else
        script -q /dev/null "$@" >/dev/null
    fi
}

# run_case NAME EXPECTED_STATUS TOKEN CHECKSUM_MODE CHECKSUM_TOOL [BINARY_MODE]
run_case() {
    local name="$1" expected_status="$2" token="$3" checksum_mode="$4" checksum_tool="$5"
    local binary_mode="${6:-ok}"
    local case_dir="$tmpdir/$name"
    local case_bin="$case_dir/bin"
    local case_stubs="$case_dir/stubs"
    local installer_copy="$case_dir/connect-install.sh"
    local setup_args="$case_dir/setup-args"
    local sudo_marker="$case_dir/sudo-called"
    local checksum_file="$case_dir/checksum.sha256"
    local restricted_bin="$case_dir/restricted-bin"
    local case_tmp="$case_dir/tmp"
    mkdir -p "$case_bin" "$case_stubs" "$restricted_bin" "$case_tmp"

    # Rewrite every /usr/local/bin reference into the case directory and
    # verify none remains. This is the only edit to the installer under test.
    sed "s|/usr/local/bin|$case_bin|g" "$INSTALLER" > "$installer_copy"
    if grep -Fq "/usr/local/bin" "$installer_copy"; then
        fail "$name: test copy still references /usr/local/bin"
        return
    fi

    cat > "$case_stubs/uname" <<'EOF'
#!/bin/sh
case "$1" in
    -s) printf '%s\n' "Linux" ;;
    -m) printf '%s\n' "x86_64" ;;
esac
EOF
    local REAL_MKTEMP
    REAL_MKTEMP="$(command -v mktemp)"
    cat > "$case_stubs/mktemp" <<EOF
#!/bin/sh
exec '$REAL_MKTEMP' -d '$case_tmp/tmp.XXXXXX'
EOF
    cat > "$case_stubs/curl" <<'EOF'
#!/bin/sh
url=""
for arg in "$@"; do url="$arg"; done
case "$url" in
    *.sha256)
        case "$TEST_CHECKSUM_MODE" in
            ok) cat "$TEST_CHECKSUM_FILE" ;;
            missing) exit 22 ;;
            empty) exit 0 ;;
            blank) printf '   \n' ;;
            wrong) printf '0000000000000000000000000000000000000000000000000000000000000000  kyomi-connect-linux-amd64\n' ;;
            *) echo "unknown TEST_CHECKSUM_MODE" >&2; exit 2 ;;
        esac
        ;;
    *)
        if [ "$TEST_BINARY_MODE" = missing ]; then exit 22; fi
        cat "$TEST_BINARY_FILE"
        ;;
esac
EOF
    cat > "$case_stubs/sudo" <<'EOF'
#!/bin/sh
: > "$TEST_SUDO_MARKER"
exit 1
EOF
    chmod +x "$case_stubs/uname" "$case_stubs/curl" "$case_stubs/sudo" "$case_stubs/mktemp"
    printf '%s  kyomi-connect-linux-amd64\n' "$fake_hash" > "$checksum_file"

    local case_path="$case_stubs:/usr/bin:/bin"
    if [[ "$checksum_tool" = none ]]; then
        # Keep the commands the installer uses, without sha256sum or shasum.
        for tool in sh tr uname mktemp chmod mv rm awk cat; do
            tool_path="$(command -v "$tool")"
            ln -s "$tool_path" "$restricted_bin/$tool"
        done
        case_path="$case_stubs:$restricted_bin"
    fi

    local args=()
    if [[ "$token" != none ]]; then
        args=(--token "$token")
    fi
    local status=0
    if [[ "$token" != none || "$checksum_mode" = ok ]]; then
        # The success path reaches `exec ... setup < /dev/tty`, which needs a tty.
        cat > "$case_dir/run.sh" <<EOF
#!/bin/sh
export PATH='$case_path'
export TMPDIR='$case_tmp'
export TEST_BINARY_FILE='$fake_binary'
export TEST_BINARY_MODE='$binary_mode'
export TEST_CHECKSUM_FILE='$checksum_file'
export TEST_CHECKSUM_MODE='$checksum_mode'
export TEST_SETUP_ARGS='$setup_args'
export TEST_SUDO_MARKER='$sudo_marker'
exec '$REAL_SH' '$installer_copy' "\$@"
EOF
        chmod +x "$case_dir/run.sh"
        run_under_tty "$case_dir/run.sh" "${args[@]}" || status=$?
    else
        TMPDIR="$case_tmp" \
            PATH="$case_path" \
            TEST_BINARY_FILE="$fake_binary" \
            TEST_BINARY_MODE="$binary_mode" \
            TEST_CHECKSUM_FILE="$checksum_file" \
            TEST_CHECKSUM_MODE="$checksum_mode" \
            TEST_SETUP_ARGS="$setup_args" \
            TEST_SUDO_MARKER="$sudo_marker" \
            "$REAL_SH" "$installer_copy" "${args[@]}" >/dev/null 2>&1 || status=$?
    fi

    if [[ -e "$sudo_marker" ]]; then
        fail "$name: installer attempted sudo"
        return
    fi

    if [[ "$status" -ne "$expected_status" ]]; then
        fail "$name: exit $status, expected $expected_status"
        return
    fi

    if [[ -n "$(ls -A "$case_tmp")" ]]; then
        fail "$name: temporary download files left behind: $(ls -A "$case_tmp")"
        return
    fi

    if [[ "$expected_status" -ne 0 ]]; then
        if [[ -e "$case_bin/kyomi-connect" ]]; then
            fail "$name: binary installed despite failed checksum check"
        elif [[ -e "$setup_args" ]]; then
            fail "$name: setup ran despite failed checksum check"
        else
            pass "$name: installer failed without installing or running setup"
        fi
        return
    fi

    if [[ ! -x "$case_bin/kyomi-connect" ]]; then
        fail "$name: binary not installed and executable in temporary directory"
        return
    fi
    if [[ ! -f "$setup_args" ]]; then
        fail "$name: setup was not run"
        return
    fi
    if [[ "$token" != none ]]; then
        if [[ "$(sed -n '1p' "$setup_args")" = setup &&
              "$(sed -n '2p' "$setup_args")" = --token &&
              "$(sed -n '3p' "$setup_args")" = "$token" ]]; then
            pass "$name: installed binary and ran setup --token"
        else
            fail "$name: setup arguments did not match setup --token <token>"
        fi
    else
        if [[ "$(cat "$setup_args")" = setup ]]; then
            pass "$name: installed binary and ran setup"
        else
            fail "$name: setup arguments did not match setup"
        fi
    fi
}

# An error before the installer creates its own temp directory must not treat
# an inherited TMPDIR as its own and delete it.
run_early_error_case() {
    local name="early-error-preserves-inherited-tmpdir"
    local case_dir="$tmpdir/$name"
    local case_bin="$case_dir/bin"
    local case_stubs="$case_dir/stubs"
    local env_tmp="$case_dir/env-tmp"
    local installer_copy="$case_dir/connect-install.sh"
    mkdir -p "$case_bin" "$case_stubs" "$env_tmp"
    sed "s|/usr/local/bin|$case_bin|g" "$INSTALLER" > "$installer_copy"
    cat > "$case_stubs/uname" <<'EOF'
#!/bin/sh
case "$1" in
    -s) printf '%s\n' "Plan9" ;;
    -m) printf '%s\n' "x86_64" ;;
esac
EOF
    chmod +x "$case_stubs/uname"
    : > "$env_tmp/keep"
    local status=0
    TMPDIR="$env_tmp" \
        PATH="$case_stubs:/usr/bin:/bin" \
        "$REAL_SH" "$installer_copy" >/dev/null 2>&1 || status=$?
    if [[ "$status" -eq 1 && -f "$env_tmp/keep" ]]; then
        pass "$name: early error left inherited TMPDIR intact"
    else
        fail "$name: early error altered inherited TMPDIR (status $status)"
    fi
}

echo 'Running Kyomi Connect installer tests...'
run_case "success-with-token" 0 "test-token-value" ok present
run_case "success-without-token" 0 none ok present
run_case "missing-checksum" 1 "test-token-value" missing present
run_case "empty-checksum" 1 "test-token-value" empty present
run_case "blank-checksum" 1 "test-token-value" blank present
run_case "wrong-checksum" 1 "test-token-value" wrong present
run_case "no-checksum-tool" 1 "test-token-value" ok none
run_case "missing-binary" 22 "test-token-value" ok present missing
run_early_error_case
printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[[ "$FAIL" -eq 0 ]]
