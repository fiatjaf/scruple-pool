#!/usr/bin/env bash
# Payout script for sidechains built on `sidechain-core` (toychain, lotterychain, questchain),
# whose accounts are BIP-340 public keys. Copy it to <data-dir>/sidechain-payouts/<slot>, make it
# executable and set these two. Needs jq, openssl and xxd. Other kinds of sidechain need a script
# of their own: "the payout script" in README.md says what it must do.
#
# The chain's CLI takes the secret key as an argument, so other users of this machine can see it
# in the process list while it runs.
set -u
CHAIN=toychain
NODE=127.0.0.1:19001

# Here the seed is the secret key itself, and the account its x-only public key (hex).
account() {
  xxd -r -p <<<"302e0201010420${SIDECHAIN_SEED}a00706052b8104000a" |
    openssl ec -inform DER -pubout -conv_form compressed -outform DER 2>/dev/null |
    tail -c 32 | xxd -p -c 64
}
me=$(account)
[ ${#me} -eq 64 ] || { echo "could not derive the account (openssl and xxd needed)" >&2; exit 10; }

# What the account holds, less what it is already sending.
balance() {
  local info
  info=$("$CHAIN" info --node "$NODE") || return 1
  jq -e --arg a "$me" '
    (.balances[$a] // 0)
    - ([.mempool[] | select(.from == $a) | .fee + (.action.amount // .action.payout // 0)] | add // 0)
    | if . < 0 then 0 else . end
  ' <<<"$info"
}

case "${1:-}" in
  account)
    echo "$me"
    ;;
  balance)
    balance || exit 10
    ;;
  check)
    # Lowercase hex, as the chain writes it, and on the curve: openssl refuses the rest.
    [[ $2 =~ ^[0-9a-f]{64}$ ]] || exit 1
    xxd -r -p <<<"3036301006072a8648ce3d020106052b8104000a03220002$2" |
      openssl ec -pubin -inform DER -noout 2>/dev/null
    ;;
  pay)
    have=$(balance) || exit 10
    # The 1 is the fee.
    if [ "$have" -lt $(($3 + 1)) ]; then
      echo "balance $have doesn't cover $3 plus the fee" >&2
      exit 10
    fi
    # Any failure from here on may have come after the node took the tx: exit 1, "unknown".
    "$CHAIN" send --node "$NODE" --secret "$SIDECHAIN_SEED" --to "$2" --amount "$3" --fee 1 || exit 1
    ;;
  *)
    echo "usage: $0 account | balance | check <account> | pay <account> <amount>" >&2
    exit 10
    ;;
esac
