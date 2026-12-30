#!/usr/bin/env bash
# Reads the changed paths of a PR on stdin, one per line, and prints code=false when all of them are
# docs or specs, so CI can skip its slow steps (#551). An empty list prints code=true.
# AGENTS.md and CLAUDE.md steer agents and TRADEMARKS.md ships in the app: they count as code.
set -euo pipefail

awk '
  { n++ }
  /^(AGENTS|CLAUDE|TRADEMARKS)\.md$/ || !/^(docs\/|specs\/|changelog\.d\/[^\/]+\.md$|[^\/]+\.md$)/ { code = 1 }
  END { print "code=" ((code || !n) ? "true" : "false") }
'
