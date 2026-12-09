#!/usr/bin/env bash
set -euo pipefail

# npm links each command into a separate bin directory.
script="$(node -e 'process.stdout.write(require("node:fs").realpathSync(process.argv[1]))' "$0")"
exec "$(dirname "$script")/yylo.sh" antigravity --pi-ui "$@"
