# Ticket workflow: phase 0 validation snapshot

Archived 2026-12-11 baseline from [docs/ticket-workflow.md](../ticket-workflow.md) (phase 0, #266). Labels here are historical and do not reflect live GitHub state.

## Validation: the open issues (as labeled in phase 0)
Every open ticket fits the scheme without a new label. `size:L` tickets are `status:needs-info` until they're split into sub-issues:

| # | type | sev | area | lane | status | note |
|---|---|---|---|---|---|---|
| 244 | bug | P0 | planner | agent-pr | ready | repro in ticket |
| 245 | bug | P0 | executor | agent-pr | ready | repro in ticket |
| 246 | bug | P1 | planner, executor | agent-pr | ready | Downgraded from P0: it may not happen on real Drive. |
| 247 | bug | P1 | planner | agent-pr | ready | |
| 248 | bug | P1 | planner | agent-pr | ready | |
| 256 | bug | P1 | selective | agent-pr | ready | |
| 249 | bug | P2 | selective | agent-pr | ready | |
| 250 | bug | P2 | executor | agent-pr | ready | |
| 251 | bug | P2 | executor | agent-pr | ready | |
| 252 | bug | P2 | safety | agent-pr | ready | |
| 254 | bug | P2 | drive-api | agent-pr | ready | |
| 255 | bug | P2 | drive-api | agent-pr | ready | |
| 257 | bug | P2 | executor, conflicts | agent-pr | ready | |
| 258 | bug | P2 | executor, conflicts | agent-pr | ready | |
| 259 | bug | P2 | drive-api, cli | agent-pr | ready | |
| 260 | bug | P2 | cli, mac-app | agent-pr | ready | |
| 221 | bug | P1 | selective | agent-pr | needs-info | Not rechecked since #226; triage should repro it first. |
| 253 | bug | P3 | conflicts | agent-pr | ready | |
| 261 | chore | P3 | docs, db, mac-app, drive-api | agent-pr | ready | Mixed areas: split the docs and help-text part off as `lane:auto`. |
| 222 | docs | | docs | auto | ready | |
| 236 | test | | safety, selective, conflicts | auto | ready | Tests only. |
| 237 | test | | planner | auto | ready | |
| 238 | test | | executor | auto | ready | |
| 239 | test | | db | auto | ready | |
| 224 | test | | tooling | agent-pr | needs-info | size:L; split into three tickets (invariant simulator, kill -9 tests, wire tests). |
| 232 | chore | | db, tooling | agent-pr | needs-info | size:L, touches every timestamp: split first. |
| 235 | feature | | mac-app, agent | agent-pr | ready | Adds an IPC field, so a person merges it. |
| 223 | feature | | mac-app | human | needs-decision | Sandbox and signing choices. |
| 225 | manual-check | | drive-api | human | ready | Needs a real Drive account. |
| 77 | release | | release | human | needs-decision | Versioning and signing choices; prerequisite for phase 5. |
| 78 | feature | | release | human | needs-decision | Installing updates is security work; after #77. |
| 264 | feature | | mac-app, agent | agent-pr | needs-info | Localization; size:L, split first. |
| 265 | feature | | planner, executor, db, drive-api, agent, cli, mac-app | agent-pr | needs-info | Other providers; size:L, split first (design note is the first child). |
| 226 | audit | | | human | closed | Every finding filed (#244–#261). |

Resulting work queue: 2 P0, 4 P1 (+1 needing info), 10 P2, 2 P3. Five tickets could run fully alone once CI is on. Four wait on the owner.

**Against the closed tickets:** all 112 closed issues fit the same `type`/`area` groups. The only new kinds compared with the old `bug`/`enhancement` labels are `type:test` (the #228 mutation work), `type:audit` (#117, #226) and `type:manual-check` (#225). With today's merged PRs, the lanes would have split as 48% `agent-pr` (data-safety), 28% other production code (also `agent-pr`, because of Drive API, IPC and agent) and 24% `auto`.
