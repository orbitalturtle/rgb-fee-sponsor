#!/usr/bin/env bash
# Start or stop the regtest stack the integration tests use, or fund an address and mine on it.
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
        # download the images first, and try again if a registry doesn't answer
        for try in 1 2 3 4 5; do
            $COMPOSE pull -q --policy missing && break
            [ "$try" -lt 5 ] || exit 1
            sleep 3
        done
        # electrs last: it panics if it starts on a chain without blocks
        $COMPOSE up -d bitcoind proxy
        wait_for bitcoind $BCLI getblockchaininfo
        $BCLI createwallet miner >/dev/null
        $BCLI -rpcwallet=miner -generate 111 >/dev/null
        $COMPOSE up -d electrs
        # a connection alone isn't enough: Docker takes it before electrs listens. Wait until it
        # has indexed the blocks just mined. Ask for the last one by its height: electrs panics if
        # it's asked for the tip (blockchain.headers.subscribe) before it has read any block
        wait_for electrs bash -c 'exec 3<>/dev/tcp/127.0.0.1/60001 &&
            echo "{\"id\":0,\"method\":\"blockchain.block.header\",\"params\":[111]}" >&3 &&
            timeout 2 head -n1 <&3 | grep -q "\"result\":\""'
        wait_for proxy curl -sf -X POST -H 'Content-Type: application/json' \
            -d '{"jsonrpc":"2.0","id":1,"method":"server.info","params":null}' \
            http://127.0.0.1:3100/json-rpc
        ;;
    stop)
        $COMPOSE down -v
        ;;
    fund)
        # send BTC from the miner wallet, then mine it into a block
        [ $# -eq 3 ] || { echo "usage: $0 fund <address> <btc>" >&2; exit 1; }
        $BCLI -rpcwallet=miner sendtoaddress "$2" "$3"
        $BCLI -rpcwallet=miner -generate 1 >/dev/null
        ;;
    mine)
        $BCLI -rpcwallet=miner -generate "${2:-1}" >/dev/null
        ;;
    *)
        echo "usage: $0 start|stop|fund <address> <btc>|mine [blocks]" >&2
        exit 1
        ;;
esac
