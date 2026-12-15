#!/usr/bin/env bash
# Start or stop the regtest stack the integration tests use.
set -euo pipefail

COMPOSE="docker compose -f $(dirname "$0")/tests/regtest/compose.yaml"
BCLI="$COMPOSE exec -T -u blits bitcoind bitcoin-cli -regtest"

wait_for() {
    local what="$1"; shift
    for _ in $(seq 100); do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 1
    done
    echo "timed out waiting for $what" >&2
    exit 1
}

case "${1:-}" in
    start)
        if [ -n "$($COMPOSE ps -q)" ]; then
            echo "already running: stop it first" >&2
            exit 1
        fi
        $COMPOSE up -d
        wait_for bitcoind $BCLI getblockchaininfo
        $BCLI createwallet miner >/dev/null
        $BCLI -rpcwallet=miner -generate 111 >/dev/null
        wait_for electrs bash -c "exec 3<>/dev/tcp/127.0.0.1/60001"
        wait_for proxy curl -sf -X POST -H 'Content-Type: application/json' \
            -d '{"jsonrpc":"2.0","id":1,"method":"server.info","params":null}' \
            http://127.0.0.1:3100/json-rpc
        ;;
    stop)
        $COMPOSE down -v
        ;;
    *)
        echo "usage: $0 start|stop" >&2
        exit 1
        ;;
esac
