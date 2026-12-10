#!/usr/bin/env bash
# Wait until the host ports the kind cluster publishes the ingress on are free.
#
# The e2e harness reaches Kanidm from the host as https://<name>.localhost, so
# the control-plane container must own the well-known host ports 80 and 443
# (.github/kind-cluster.yaml). The kind ports are bound to 127.0.0.1 only, so
# only listeners on 127.0.0.1 or 0.0.0.0 are real conflicts; listeners on other
# loopback addresses (e.g. 127.0.0.2, used by runner outbound-proxy) are
# ignored. On CI runners those ports can still be held when the cluster is
# created: a container of a previous run is still being torn down, or dockerd
# leaked a docker-proxy that keeps binding the port after its container is
# gone. kind then fails with
# "failed to bind host port for 127.0.0.1:443/...: address already in use" and
# the whole shard dies before a single test runs; the retries in the Makefile
# do not help on their own, because the binding outlives the gap between them.
#
# Kill listeners that no container owns anymore, then poll until the ports are
# released. Whatever still holds a port when the wait runs out is reported with
# its process, so a real conflict is debuggable instead of failing on the kind
# error, and the script exits non-zero so the caller retries.
#
# Usage: wait-host-ports-free.sh [PORT ...]   (default: 80 443)
set -euo pipefail

PORTS=("$@")
if [ "${#PORTS[@]}" -eq 0 ]; then
    PORTS=(80 443)
fi
WAIT_SECONDS="${E2E_PORT_WAIT_TIMEOUT_SECONDS:-60}"
POLL_INTERVAL_SECONDS="${E2E_PORT_WAIT_POLL_INTERVAL_SECONDS:-2}"

SUDO=""
if [ "$(id -u)" -ne 0 ] && command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
    SUDO="sudo -n"
fi

# Lists the sockets listening on the given port that would conflict with a bind
# to 127.0.0.1:<port>, one per line, with the owning process when visible.
# Only listeners on 127.0.0.1 or 0.0.0.0 (all interfaces) actually conflict
# with a 127.0.0.1 bind; listeners on other addresses (e.g. 127.0.0.2) do not.
# Empty output means the port is free for our use. Returns 2 when ss itself
# fails, which the caller must not read as "free".
listeners() {
    local port="$1" output
    if [ -n "$SUDO" ]; then
        output=$(sudo -n ss -ltnp "sport = :${port}" 2>/dev/null) || return 2
    else
        output=$(ss -ltnp "sport = :${port}" 2>/dev/null) || return 2
    fi
    # Drop the column header, then keep only lines whose local address (4th
    # field) is 127.0.0.1:<port>, 0.0.0.0:<port>, *:<port>, or [::]:<port>.
    # These are the only addresses that conflict with a 127.0.0.1 bind. The port
    # is split off at the last colon so bracketed IPv6 addresses, which contain
    # colons themselves, keep their address intact.
    printf '%s\n' "$output" | tail -n +2 | awk -v p="$port" '{
        local = $4;
        n = match(local, /:[0-9]+$/);
        if (n == 0) next;
        addr = substr(local, 1, n - 1);
        if (substr(local, n + 1) == p && (addr == "127.0.0.1" || addr == "0.0.0.0" || addr == "*" || addr == "[::]"))
            print $0
    }'
}

report() {
    local port="$1" line
    while IFS= read -r line; do
        [ -n "$line" ] && echo "    ${line}"
    done < <(listeners "$port" || true)
}

# docker-proxy keeps a published port bound when its container disappears
# without the daemon releasing the binding. No running container publishes the
# port anymore, so the listener is a leftover and killing it is the way back.
kill_orphaned_proxy() {
    local port="$1" pid pids
    command -v docker >/dev/null 2>&1 || return 0
    if docker ps --format '{{.Ports}}' 2>/dev/null | grep -q ":${port}->"; then
        return 0
    fi
    pids=$(listeners "$port" | grep -oE '"docker-proxy",pid=[0-9]+' | sed 's/.*pid=//' | sort -u) || return 0
    for pid in $pids; do
        echo "  killing orphaned docker-proxy (pid ${pid}) holding host port ${port}"
        if [ -n "$SUDO" ]; then
            sudo -n kill "$pid" 2>/dev/null || kill "$pid" 2>/dev/null || true
        else
            kill "$pid" 2>/dev/null || true
        fi
    done
    return 0
}

# Polls until the port has no listener. Succeeds when the port is free, or when
# the state cannot be read anymore and kind should simply try to bind it.
wait_for_port() {
    local port="$1" deadline lines
    deadline=$(( $(date +%s) + WAIT_SECONDS ))
    while true; do
        if ! lines=$(listeners "$port"); then
            echo "cannot re-check host port ${port}: letting kind try to bind it"
            return 0
        fi
        if [ -z "$lines" ]; then
            echo "host port ${port} is free"
            return 0
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            echo "host port ${port} is still in use after ${WAIT_SECONDS}s: kind cannot publish the ingress" >&2
            report "$port"
            return 1
        fi
        echo "  waiting ${POLL_INTERVAL_SECONDS}s for host port ${port} to be released"
        sleep "$POLL_INTERVAL_SECONDS"
    done
}

if ! command -v ss >/dev/null 2>&1; then
    echo "ss not found: skipping the host port check"
    exit 0
fi

status=0
for port in "${PORTS[@]}"; do
    if ! lines=$(listeners "$port"); then
        echo "cannot inspect host port ${port}: letting kind try to bind it"
        continue
    fi
    if [ -z "$lines" ]; then
        echo "host port ${port} is free"
        continue
    fi

    echo "host port ${port} is in use:"
    report "$port"
    kill_orphaned_proxy "$port"
    wait_for_port "$port" || status=1
done

exit "$status"
