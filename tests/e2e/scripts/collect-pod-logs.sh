#!/usr/bin/env bash
# Snapshot the logs of every e2e pod into OUT_DIR until killed.
#
# Test pods are deleted when their test finishes, so their logs are kept only by
# snapshotting them periodically. The last snapshot of each container wins;
# restarted containers also keep their previous logs.
#
# Usage: collect-pod-logs.sh OUT_DIR [INTERVAL_SECONDS]
# An interval of 0 takes a single snapshot and exits.
set -uo pipefail

OUT_DIR=${1:?usage: collect-pod-logs.sh OUT_DIR [INTERVAL_SECONDS]}
INTERVAL=${2:-15}
NAMESPACES=${COLLECT_NAMESPACES:-default kaniop}

mkdir -p "${OUT_DIR}"

snapshot() {
    local namespace=$1 pod=$2 container=$3 restarts=$4 file
    file="${OUT_DIR}/${namespace}_${pod}_${container}.log"
    if kubectl -n "${namespace}" logs "${pod}" -c "${container}" --timestamps \
        > "${file}.tmp" 2>/dev/null && [ -s "${file}.tmp" ]; then
        mv "${file}.tmp" "${file}"
    else
        rm -f "${file}.tmp"
    fi
    if [ "${restarts}" != "0" ]; then
        if kubectl -n "${namespace}" logs "${pod}" -c "${container}" --timestamps --previous \
            > "${file%.log}.previous.log.tmp" 2>/dev/null && [ -s "${file%.log}.previous.log.tmp" ]; then
            mv "${file%.log}.previous.log.tmp" "${file%.log}.previous.log"
        else
            rm -f "${file%.log}.previous.log.tmp"
        fi
    fi
}

while true; do
    for namespace in ${NAMESPACES}; do
        # pod container restartCount, for init and regular containers.
        # shellcheck disable=SC2016 # go-template variables, not shell expansions
        kubectl -n "${namespace}" get pods -o go-template='{{range .items}}{{$pod := .metadata.name}}{{range .status.initContainerStatuses}}{{$pod}} {{.name}} {{.restartCount}}{{"\n"}}{{end}}{{range .status.containerStatuses}}{{$pod}} {{.name}} {{.restartCount}}{{"\n"}}{{end}}{{end}}' 2>/dev/null |
            while read -r pod container restarts; do
                [ -n "${pod}" ] && snapshot "${namespace}" "${pod}" "${container}" "${restarts}"
            done
    done
    kubectl get events -A --sort-by=.lastTimestamp > "${OUT_DIR}/events.txt.tmp" 2>/dev/null &&
        mv "${OUT_DIR}/events.txt.tmp" "${OUT_DIR}/events.txt"
    [ "${INTERVAL}" = "0" ] && exit 0
    sleep "${INTERVAL}"
done
