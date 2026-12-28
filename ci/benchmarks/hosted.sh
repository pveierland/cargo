#!/usr/bin/env bash
# Only the disposable GitHub-hosted Ubuntu workers need this setup.
set -euo pipefail

bench="$RUNNER_TEMP/env/bin/bench"
restriction=/proc/sys/kernel/apparmor_restrict_unprivileged_userns

# AppArmor attaches by executable path. A distro profile for /usr/bin/bwrap
# cannot cover the pinned Nix binary used inside the benchmark services.
profile() {
    cat <<EOF
abi <abi/4.0>,
include <tunables/global>
profile cargo-benchmark-bwrap $bwrap flags=(unconfined) {
    userns,
}
EOF
}

if [[ ${RUNNER_ENVIRONMENT:-} == github-hosted && -r $restriction && $(<"$restriction") == 1 ]]; then
    bwrap=$("$bench" bash -c 'type -P bwrap')
    if [[ ! $bwrap =~ ^/nix/store/[a-z0-9]{32}-bubblewrap-[0-9.]+/bin/bwrap$ ]]; then
        echo "Unexpected benchmark Bubblewrap path: $bwrap" >&2
        exit 1
    fi
    echo "Allowing user namespaces for $bwrap during this job"
    # Add a transient profile. Never replace an administrator's profile.
    profile | sudo -n apparmor_parser -a -K
    trap 'profile | sudo -n apparmor_parser -R -K' EXIT
fi

if [[ ${1-} == --check-links ]]; then
    shift
    "$bench" python3 ci/benchmarks/check_links.py "$@"
else
    "$bench" python3 ci/benchmarks/run.py "$@" --system
fi
