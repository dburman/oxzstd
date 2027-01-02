#!/usr/bin/env bash
# Compares the speed of two versions on web responses (benches/web_responses.rs), and checks
# whether their output is the same.
#
#   scripts/compare-builds.sh OLD [NEW] [-- BENCH-ARGS]
#
# OLD and NEW are git revisions; without NEW, it's the working tree. The benchmark is always
# the working tree's, so versions from before it was added can be measured too. Both are built
# with RUSTFLAGS from the environment, then run in turn ROUNDS times (default 5), and the
# fastest of each counts. CPU=N pins the runs to one processor (Linux). For example, for the
# build a server would run, on files from disk:
#
#   RUSTFLAGS="-C target-cpu=x86-64-v3" CPU=2 scripts/compare-builds.sh 0.1.5 -- /usr/share/doc
set -euo pipefail
cd "$(dirname "$0")/.."

revs=()
while [ $# -gt 0 ] && [ "$1" != -- ]; do
    revs+=("$1")
    shift
done
[ $# -eq 0 ] || shift
if [ ${#revs[@]} -lt 1 ] || [ ${#revs[@]} -gt 2 ]; then
    echo "usage: $0 OLD [NEW] [-- BENCH-ARGS]" >&2
    exit 2
fi

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

# build NAME [REVISION]: that version's sources with this benchmark, built as $dir/NAME.
build() {
    local src="$dir/src-$1"
    mkdir "$src"
    if [ $# -gt 1 ]; then
        git archive "$2" | tar xf - -C "$src"
    else
        cp -R Cargo.toml Cargo.lock src examples benches tests "$src"
    fi
    mkdir -p "$src/benches" "$src/tests"
    rm -rf "$src/tests/common"
    # The same compiler for both.
    cp rust-toolchain.toml "$src/"
    cp benches/web_responses.rs "$src/benches/"
    cp -R tests/common "$src/tests/"
    if ! grep -q '"web_responses"' "$src/Cargo.toml"; then
        printf '\n[[bench]]\nname = "web_responses"\nharness = false\n' >>"$src/Cargo.toml"
    fi
    if ! (cd "$src" && cargo bench --offline --no-run --bench web_responses \
        --target-dir "$dir/target-$1") >"$dir/$1.log" 2>&1; then
        cat "$dir/$1.log" >&2
        return 1
    fi
    # Cargo says where it put it: "Executable benches/web_responses.rs (PATH)".
    cp "$(sed -n 's/^ *Executable .*(\(.*\))$/\1/p' "$dir/$1.log")" "$dir/$1"
}

build old "${revs[0]}" &
old=$!
build new ${revs[1]+"${revs[1]}"}
wait "$old"

pin=()
[ -z "${CPU:-}" ] || pin=(taskset -c "$CPU")
for _ in $(seq "${ROUNDS:-5}"); do
    for v in old new; do
        # (Written so that an empty `pin` is fine in old versions of bash.)
        ${pin[@]+"${pin[@]}"} "$dir/$v" --tsv --rounds=3 "$@" | sed "s/^/$v	/" >>"$dir/times"
    done
done

echo "${revs[0]} against ${revs[1]:-the working tree}"
awk -F '\t' '
    !($2 in seen) { seen[$2] = 1; order[++n] = $2 }
    !(($1, $2) in best) || $3 < best[$1, $2] { best[$1, $2] = $3 }
    { size[$1, $2] = $4; hash[$1, $2] = $5 }
    END {
        printf "%-9s %10s %10s %8s  %s\n", "size", "old ms", "new ms", "time", "output"
        for (i = 1; i <= n; i++) {
            k = order[i]; o = best["old", k]; w = best["new", k]
            # One statement each: the awk on macOS takes no line break after "?" or ":".
            same = "the same"
            if (hash["old", k] != hash["new", k])
                same = sprintf("%+.2f%% bytes", (size["new", k] / size["old", k] - 1) * 100)
            printf "%-9s %10.2f %10.2f %+7.1f%%  %s\n", k, o / 1e6, w / 1e6, (w / o - 1) * 100, same
        }
    }' "$dir/times"
