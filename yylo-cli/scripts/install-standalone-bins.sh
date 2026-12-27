#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="$HOME/.cargo/bin:$PATH"

cd "$ROOT_DIR"
cargo build --release

BIN_DIR="$ROOT_DIR/bin"
mkdir -p "$BIN_DIR"
TARGET="$ROOT_DIR/target/release/yylo"

# Primary shortcuts + side-by-side *3 shortcuts so v2 can remain untouched on PATH
for name in yy yylo ypl ygg ygl ycd yy3 ypl3 ygg3 ygl3 ycd3; do
    ln -sf "$TARGET" "$BIN_DIR/$name"
done

# Auto-link native Rust yylo-ledger (ledger-v1) into the same standalone bin/ if available
LEDGER_RS="${YYLO_LEDGER_RS_BIN:-$ROOT_DIR/../../ledger-v1/yylo-ledger-rs/target/release/yylo-ledger}"
if [ -x "$LEDGER_RS" ]; then
    for lname in yylo-ledger yylo-ledger-v1 yl yl1; do
        ln -sf "$LEDGER_RS" "$BIN_DIR/$lname"
    done
    echo "Linked native Rust yylo-ledger: $LEDGER_RS"
fi

# Auto-link native Rust yylo-flow (flow-v1: yylo-task / yylo-merge / yylo-flow) if available
FLOW_RS="${YYLO_FLOW_RS_BIN:-$ROOT_DIR/../../flow-v1/yylo-flow-rs/target/release/yylo-flow}"
if [ -x "$FLOW_RS" ]; then
    for fname in yylo-flow yylo-task yylo-merge; do
        ln -sf "$FLOW_RS" "$BIN_DIR/$fname"
    done
    echo "Linked native Rust yylo-flow: $FLOW_RS"
fi

echo "Built $TARGET ($(wc -c < "$TARGET" | tr -d ' ') bytes)"
echo "Installed standalone symlinks in: $BIN_DIR"
ls -la "$BIN_DIR"
