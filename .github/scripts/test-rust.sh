#!/usr/bin/env bash
# The "Test Rust" job in ci.yml, as two subcommands so the build and the test
# run show up as separate steps with their own timings.
#
#   test-rust.sh build   compile every test target (`--no-run`), with
#                        `--timings` and a memory sampler
#   test-rust.sh run     run the tests in parallel lanes: all of them, or the ones
#                        HFS_TEST_PLAN selects (a pull request; see
#                        select-tests.py)
#
# Both keep `--workspace --all-features`. Target selection doesn't change
# feature resolution, but package selection does (see the MinIO step in
# ci.yml), so `run` selects targets, never packages, and `cargo test` only
# checks freshness against the `build` artifacts.
set -euo pipefail

features=(--workspace --all-features)

# --- memory sampler ----------------------------------------------------------
#
# Samples this container's cgroup v2 counters once a second while the build
# runs, to answer "how much RAM does CARGO_BUILD_JOBS=N need".
#
# `memory.current` is the wrong number: it counts page cache, and a build that
# writes tens of GB of artifacts fills the cache up to the limit whatever the
# real need is. Cache is reclaimable, so the sampler tracks `anon` (process
# memory) from memory.stat and swap use separately. `anon + swap` is the
# working set the build actually needed. Each time anon reaches a new high by
# 512 MiB, it records the largest processes, so the report names the crates
# (rustc `--crate-name`) or links that were running at the peak.
#
# On Proxmox LXC this is the container's cgroup. It is a no-op where there is
# no cgroup v2 memory controller (Windows, macOS).
cg=/sys/fs/cgroup
mem_log=memory-sample.log
mem_top=memory-peak-procs.log

sampler() {
	local max_anon=0 max_swap=0 max_total=0 next_snap=0 anon swap total
	while :; do
		anon=$(awk '$1 == "anon" { print $2 }' "$cg/memory.stat")
		swap=$(cat "$cg/memory.swap.current" 2>/dev/null || echo 0)
		total=$((anon + swap))
		((anon > max_anon)) && max_anon=$anon
		((swap > max_swap)) && max_swap=$swap
		((total > max_total)) && max_total=$total
		if ((anon >= next_snap)); then
			next_snap=$((anon + 512 * 1024 * 1024))
			{
				echo "=== $(date -u +%H:%M:%S) anon=$((anon >> 20)) MiB swap=$((swap >> 20)) MiB"
				ps -eo rss=,args= --sort=-rss | head -8 |
					awk '{ rss = int($1 / 1024); name = $2
					       for (i = 2; i < NF; i++) if ($i == "--crate-name") name = "rustc " $(i + 1)
					       sub(/^.*\//, "", name); printf "  %6d MiB  %s\n", rss, name }'
			} >"$mem_top.new"
			mv "$mem_top.new" "$mem_top"
		fi
		echo "$max_anon $max_swap $max_total" >"$mem_log"
		sleep 1
	done
}

start_sampler() {
	if [ ! -r "$cg/memory.stat" ]; then
		echo "No cgroup v2 memory.stat here; skipping the memory sampler."
		return
	fi
	oom_before=$(awk '$1 == "oom_kill" { print $2 }' "$cg/memory.events" 2>/dev/null || echo "?")
	rm -f "$mem_log" "$mem_top"
	sampler &
	sampler_pid=$!
}

stop_sampler() {
	[ -n "${sampler_pid:-}" ] || return 0
	kill "$sampler_pid" 2>/dev/null || true
	wait "$sampler_pid" 2>/dev/null || true
	local max_anon max_swap max_total limit swap_limit oom_after
	read -r max_anon max_swap max_total <"$mem_log" || return 0
	limit=$(cat "$cg/memory.max" 2>/dev/null || echo "?")
	swap_limit=$(cat "$cg/memory.swap.max" 2>/dev/null || echo "?")
	oom_after=$(awk '$1 == "oom_kill" { print $2 }' "$cg/memory.events" 2>/dev/null || echo "?")
	mib() { case $1 in '' | *[!0-9]*) echo "$1" ;; *) echo "$(($1 >> 20)) MiB" ;; esac; }
	{
		echo "### Build memory (CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-default}, $(nproc) CPUs)"
		echo
		echo "| | |"
		echo "|---|---|"
		echo "| Peak anon (RAM used by processes) | $(mib "$max_anon") |"
		echo "| Peak swap used | $(mib "$max_swap") |"
		echo "| Peak anon + swap | $(mib "$max_total") |"
		echo "| memory.max | $(mib "$limit") |"
		echo "| memory.swap.max | $(mib "$swap_limit") |"
		echo "| OOM kills during build | $oom_before -> $oom_after |"
		echo
		echo "Largest processes when anon last crossed a 512 MiB step:"
		echo '```'
		cat "$mem_top" 2>/dev/null || true
		echo '```'
	} | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
}

# --- subcommands -------------------------------------------------------------

# Why the build rebuilt what it did. `cargo -v` prints `Dirty <crate>: <reason>`
# for every unit it rebuilds that it had built before, and nothing for one it
# never built. Most Dirty lines are the cascade ("the dependency X was
# rebuilt", "info of dependency X changed"); the rest are the root causes
# worth reading, so the job summary lists those. Crates compiled with no Dirty line had no previous build here at
# all: a wiped or new build directory, or a toolchain change.
rebuild_report() {
	local log=build-verbose.log plain compiled dirty fresh roots
	[ -f "$log" ] || return 0
	# ci.yml sets CARGO_TERM_COLOR=always, so each status word comes wrapped
	# in ANSI color codes. Strip them before matching.
	plain=$(sed 's/\x1b\[[0-9;]*m//g' "$log")
	compiled=$(grep -cE '^ +Compiling ' <<<"$plain" || true)
	dirty=$(grep -cE '^ +Dirty ' <<<"$plain" || true)
	fresh=$(grep -cE '^ +Fresh ' <<<"$plain" || true)
	roots=$(grep -E '^ +Dirty ' <<<"$plain" | grep -vE 'the dependency .* was rebuilt|info of dependency .* changed' |
		sed -E 's/^ +Dirty //; s/ \([^)]*\)//' || true)
	{
		echo "### Why crates were rebuilt"
		echo
		echo "Build directory: \`${CARGO_TARGET_DIR:-target}\`"
		echo
		echo "| | |"
		echo "|---|---|"
		echo "| Reused (fresh) | $fresh |"
		echo "| Compiled | $compiled |"
		echo "| ...rebuilt from an earlier build | $dirty |"
		local fresh_start=$((compiled - dirty))
		[ "$fresh_start" -lt 0 ] && fresh_start=0
		echo "| ...with no earlier build here | $fresh_start |"
		echo
		if [ -n "$roots" ]; then
			echo "Root causes (not \"dependency was rebuilt\"), first 40:"
			echo '```'
			head -40 <<<"$roots"
			echo '```'
		fi
	} | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
}

build() {
	# ci.yml sets this to `<workspace>-target`, outside the checkout, so other
	# workflows' `git clean -ffdx` cannot delete it. A relative value means that
	# expression came out empty and the build is back inside the checkout.
	case "${CARGO_TARGET_DIR:-}" in
	/* | [A-Za-z]:[\\/]*) echo "Build directory: $CARGO_TARGET_DIR" ;;
	*) echo "::warning::CARGO_TARGET_DIR='${CARGO_TARGET_DIR:-}' is not an absolute path; the build directory is inside the checkout, where other workflows' checkouts delete it." ;;
	esac
	start_sampler
	trap 'stop_sampler; rebuild_report' EXIT
	# `--timings` writes cargo-timings/cargo-timing.html under the build
	# directory, uploaded as an artifact by ci.yml: the per-crate and per-link
	# timeline, which shows whether more jobs would help or the build is waiting
	# on the helios-fhir -> persistence -> rest -> hfs chain.
	#
	# `-v` is for rebuild_report above. Its other output, one `Running \`rustc
	# ...\`` command line per unit (~1,400, many KB each), and the `Fresh` lines
	# stay in build-verbose.log only (the pattern allows for the color codes
	# CARGO_TERM_COLOR=always puts before the status word). The
	# `{ ... || true; }` keeps grep's "no lines left" status from failing the
	# step; cargo's own status still does, through pipefail.
	cargo test "${features[@]}" --no-run --timings -v 2>&1 | tee build-verbose.log |
		{ grep -vE $'^(\x1b\\[[0-9;]*m)* +(Running|Fresh)(\x1b\\[[0-9;]*m)* ' || true; }
}

# One value from the test plan select-tests.py wrote; empty without a plan.
plan_value() {
	[ -n "${HFS_TEST_PLAN:-}" ] && [ -f "$HFS_TEST_PLAN" ] || return 0
	sed -n "s/^$1=//p" "$HFS_TEST_PLAN"
}

run() {
	# `cargo test` runs test binaries one at a time, and `mongodb_tests` alone
	# took 13-17 of the ~28-35 test minutes, holding up the other ~390
	# binaries. Lane A runs it on its own while lane B runs everything else (less
	# lane C, below), the same split as the coverage job.
	#
	# Lane B names every other test target rather than excluding one, since
	# cargo has no `--exclude-test`. `--doc` can't be mixed with other target
	# flags, so the doc-tests run after the rest in lane B. A renamed
	# `mongodb_tests` fails lane A ("no test target named") instead of passing
	# vacuously, and a new test file is picked up by lane B automatically.
	#
	# Lane C runs the in-crate MongoDB tests (`backends::mongodb::`, in the
	# helios-persistence lib) beside lane B. On the macOS nightly that binary
	# took 9-14 minutes on 2026-11-25/26 and 58 on 2026-11-28 (7 on Linux), and
	# lane B, serial, ran into the step's 150-minute bound (run 46117623539).
	# Lanes B and C run the same targets with complementary name filters
	# (`-- PATTERN` / `-- --skip PATTERN`), so together they run what lane B
	# alone used to. Lane C fails if its filter matches nothing, so a module
	# rename can't make it pass vacuously.
	#
	# `cargo test` releases the build-dir lock before it runs tests, so the
	# lanes don't block each other.
	local others
	# Plain grep/sed rather than python or jq, which the Windows agents may
	# lack. Cargo prints each target as `"kind":[...],"crate_types":[...],
	# "name":"..."`. If that shape ever changes, the pattern stops matching some
	# test targets and the count check fails rather than silently skipping them.
	local meta pattern kinds names
	meta=$(cargo metadata --no-deps --format-version 1)
	pattern='"kind":\["test"\],"crate_types":\["bin"\],"name":"[^"]*"'
	kinds=$(grep -o '"kind":\["test"\]' <<<"$meta" | wc -l)
	names=$(grep -o "$pattern" <<<"$meta" | sed 's/.*"name":"\([^"]*\)"/\1/')
	if [ "$kinds" -eq 0 ] || [ "$(wc -l <<<"$names")" -ne "$kinds" ]; then
		echo "::error::Matched $(wc -l <<<"$names") of $kinds test targets in cargo metadata; has its format changed?"
		exit 1
	fi
	others=$(sort -u <<<"$names" | grep -vx mongodb_tests | sed 's/^/--test /' | tr '\n' ' ')

	# A pull request runs the integration tests of the crates it can affect
	# (select-tests.py writes the plan); everything else runs them all. Only
	# `--test` targets are narrowed: unit tests and doc-tests always cover the
	# whole workspace. No plan, or one that does not say `selected`, is the
	# full run.
	local mongo=true skips=""
	if [ "$(plan_value mode)" = selected ]; then
		mongo=$(plan_value mongo)
		skips=$(plan_value skips | tr ' ' '\n' | sed '/^$/d; s/^/--skip /' | tr '\n' ' ')
		local planned unknown
		planned=$(plan_value tests | tr ' ' '\n' | sed '/^$/d')
		# A name the plan has and cargo does not would fail cargo with "no test
		# target named"; say why instead.
		unknown=$(grep -vxFf <(sort -u <<<"$names") <<<"$planned" || true)
		if [ -n "$unknown" ]; then
			echo "::error::The test plan names targets cargo does not have: $(tr '\n' ' ' <<<"$unknown")"
			exit 1
		fi
		others=$(sed '/^$/d; s/^/--test /' <<<"$planned" | tr '\n' ' ')
		echo "Test plan: $(wc -w <<<"$(plan_value tests)") integration test targets, mongodb_tests: $mongo"
	fi

	local lane_a=""
	if [ "$mongo" = true ]; then
		cargo test "${features[@]}" --test mongodb_tests >mongodb-tests.log 2>&1 &
		lane_a=$!
	fi

	# Lane C needs containers, so not when the plan skips the modules that
	# start them ($skips); lane B then runs the rest of backends::mongodb too.
	local lane_c="" lane_c_filter='backends::mongodb::'
	if [ -z "$skips" ]; then
		# shellcheck disable=SC2086 # $others is a list of `--test NAME` args
		cargo test "${features[@]}" --lib --bins $others -- "$lane_c_filter" \
			>mongodb-lib-tests.log 2>&1 &
		lane_c=$!
	fi

	local lane_b_status=0
	if [ -n "$skips" ]; then
		# No selected target starts a container, so the library modules that do
		# are skipped. The filter goes to the unit tests only: a `--skip` is a
		# substring match and would also drop integration tests whose names
		# happen to contain it.
		# shellcheck disable=SC2086 # $skips is a list of `--skip PATH` args
		cargo test "${features[@]}" --lib --bins -- $skips || lane_b_status=$?
		if [ -n "$others" ]; then
			# shellcheck disable=SC2086 # $others is a list of `--test NAME` args
			cargo test "${features[@]}" $others || lane_b_status=$?
		fi
	else
		# shellcheck disable=SC2086 # $others is a list of `--test NAME` args
		cargo test "${features[@]}" --lib --bins $others -- --skip "$lane_c_filter" ||
			lane_b_status=$?
	fi
	cargo test "${features[@]}" --doc || lane_b_status=$?

	local lane_a_status=0
	if [ -n "$lane_a" ]; then
		wait "$lane_a" || lane_a_status=$?
		echo "::group::mongodb_tests (lane A)"
		cat mongodb-tests.log
		echo "::endgroup::"
	fi

	local lane_c_status=0
	if [ -n "$lane_c" ]; then
		wait "$lane_c" || lane_c_status=$?
		echo "::group::in-crate MongoDB tests, ${lane_c_filter} (lane C)"
		# Only the binaries the filter matched; the ~400 others print "running 0 tests".
		grep -vE '^(running 0 tests|test result: ok\. 0 passed; 0 failed; 0 ignored; 0 measured; [0-9]+ filtered out.*)?$' \
			mongodb-lib-tests.log || true
		echo "::endgroup::"
		if [ "$lane_c_status" -eq 0 ] &&
			! grep -qE 'test result: ok\. [1-9][0-9]* passed' mongodb-lib-tests.log; then
			echo "::error::Lane C ran no tests: no test name contains '${lane_c_filter}'. Update lane_c_filter in .github/scripts/test-rust.sh."
			lane_c_status=1
		fi
	fi

	if [ "$lane_a_status" -ne 0 ] || [ "$lane_b_status" -ne 0 ] || [ "$lane_c_status" -ne 0 ]; then
		echo "::error::Tests failed (mongodb_tests lane: $lane_a_status, other tests lane: $lane_b_status, in-crate MongoDB lane: $lane_c_status)"
		exit 1
	fi
}

case "${1:-}" in
build) build ;;
run) run ;;
*)
	echo "usage: $0 build|run" >&2
	exit 2
	;;
esac
