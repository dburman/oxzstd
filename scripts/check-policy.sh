#!/usr/bin/env bash
# Policy checks the compiler and cargo-deny don't cover. Run: scripts/check-policy.sh
set -euo pipefail
cd "$(dirname "$0")/.."

fail=0
problem() { echo "policy: $*" >&2; fail=1; }

# The one exception to "no unsafe": a prefetch, in one file, behind a feature that is off by
# default. Without that feature, the crate forbids unsafe code.
exception=src/encode/prefetch.rs
unsafe_use='\bunsafe[[:space:]]*(\{|fn\b|impl\b|trait\b|extern\b)'

grep -q '^unsafe_code = "deny"$' Cargo.toml || problem 'Cargo.toml must set unsafe_code = "deny"'
grep -q '^default = \[\]$' Cargo.toml || problem 'Cargo.toml must have no default features'
grep -qxF '#![cfg_attr(not(feature = "prefetch"), forbid(unsafe_code))]' src/lib.rs ||
    problem 'src/lib.rs must forbid unsafe_code without the prefetch feature'
grep -qxF '#![cfg_attr(feature = "prefetch", deny(unsafe_code))]' src/lib.rs ||
    problem 'src/lib.rs must deny unsafe_code with the prefetch feature'
[ "$(grep -B1 '^mod prefetch;$' src/encode/mod.rs | head -n 1)" = '#[cfg(feature = "prefetch")]' ] ||
    problem "$exception must only be built with the prefetch feature"
[ "$(grep -cE "$unsafe_use" "$exception")" = 2 ] ||
    problem "$exception must have two unsafe blocks: one each for x86-64 and aarch64"

# No unsafe anywhere else in our sources, and no attempt to re-allow it.
if grep -rnE "$unsafe_use|\bunsafe_code\b" \
    src tests benches examples fuzz --include='*.rs' --exclude-dir=target 2>/dev/null |
    grep -vE "^($exception:|src/lib\.rs:[0-9]+:#!\[cfg_attr\()"; then
    problem "unsafe code found"
fi

# No dependencies at all: [dependencies] and [dev-dependencies] stay empty.
for section in dependencies dev-dependencies build-dependencies; do
    if awk -v s="[$section]" '$0==s{f=1; next} /^\[/{f=0} f && NF && $0 !~ /^#/' Cargo.toml | grep -q .; then
        problem "Cargo.toml [$section] must be empty (no dependencies, no C)"
    fi
done

# No C: no build script, and no cc/bindgen anywhere.
[ ! -e build.rs ] || problem "build.rs found: nothing is built besides Rust"
if grep -rnE '\b(cc|bindgen|libc)\b *=' Cargo.toml; then
    problem "C tooling in Cargo.toml"
fi

if [ "$fail" -ne 0 ]; then
    exit 1
fi
echo "policy: ok"
