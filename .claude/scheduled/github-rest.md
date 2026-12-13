# GitHub from a cloud run: REST only

Claude Code cloud sessions refuse GitHub's GraphQL API (HTTP 403), and `gh issue`, `gh pr`, `gh repo view` and `gh label` all use it. `git push` and `gh api` (REST) work. So in a scheduled run, never use those commands: whenever a skill or file says one, run the `gh api` form below instead. Found in the #301 trial run on 2026-12-13.

`{owner}/{repo}` is filled in by `gh api` from the checkout's remote. Lists of issues also return PRs; drop those with `select(.pull_request | not)`. Use `--paginate` on lists, since a page holds at most 100.

## Read

| Instead of | Run |
|---|---|
| `gh repo view --json owner` | `gh api repos/{owner}/{repo} --jq .owner.login` |
| `gh issue list --state open --label L --json …` | `gh api --paginate 'repos/{owner}/{repo}/issues?state=open&labels=L&per_page=100' --jq '.[] \| select(.pull_request \| not) \| {number, title, author: .user.login, labels: [.labels[].name], assignees: [.assignees[].login], created_at, updated_at, body}'` (leave out `labels=` for all; `state=all` for closed ones too) |
| `gh issue view N` (author, labels, body) | `gh api repos/{owner}/{repo}/issues/N --jq '{author: .user.login, labels: [.labels[].name], state, body}'` |
| an issue's comments | `gh api --paginate repos/{owner}/{repo}/issues/N/comments --jq '.[] \| {author: .user.login, created_at, body}'` |
| `gh issue list --search "<words>"` or `gh pr list --search "<words>"` | `gh api -X GET search/issues -f q='repo:egiraudy/Gdrox is:issue <words>' --jq '.items[] \| {number, title, state}'` (`is:pr` for PRs) |
| `gh pr list --state open --json …` | `gh api --paginate 'repos/{owner}/{repo}/pulls?state=open&per_page=100' --jq '.[] \| {number, title, isDraft: .draft, author: .user.login, isCrossRepository: ((.head.repo.full_name // "") != .base.repo.full_name), headRefOid: .head.sha, headRefName: .head.ref, created_at}'` |
| `gh pr view N` (title, body, branches) | `gh api repos/{owner}/{repo}/pulls/N --jq '{title, body, author: .user.login, head: .head.ref, headRefOid: .head.sha, base: .base.ref, draft, state, merged}'` |
| `gh pr view N --json files` / `commits` | `gh api --paginate repos/{owner}/{repo}/pulls/N/files --jq '.[].filename'` / `…/pulls/N/commits --jq '.[] \| .sha[0:7] + " " + (.commit.message | split("\n")[0])'` |
| `gh pr view N --json comments` | the issue-comments command above, with the PR's number |
| `gh pr view N --json statusCheckRollup` / `gh pr checks N` | `gh api --paginate repos/{owner}/{repo}/commits/<headRefOid>/check-runs --jq '.check_runs[] \| [.name, .status, .conclusion] \| @tsv'` |
| `gh pr diff N` | `gh api repos/{owner}/{repo}/pulls/N -H 'Accept: application/vnd.github.diff'` |
| `gh pr checkout N` | `git fetch origin pull/N/head:pr-N && git checkout pr-N` |
| `@me` | `gh api user --jq .login` |

The issue a PR fixes is the `Fixes #N` (or `Part of #N`) line in its body.

## Write

Put long text in a file and pass it with `-F body=@<file>`; `-f` sends text as is.

| Instead of | Run |
|---|---|
| `gh issue comment N` / `gh pr comment N` | `gh api repos/{owner}/{repo}/issues/N/comments -F body=@<file>` |
| `gh issue edit N --add-label L` | `gh api repos/{owner}/{repo}/issues/N/labels -f 'labels[]=L'` |
| `gh issue edit N --remove-label L` | `gh api -X DELETE repos/{owner}/{repo}/issues/N/labels/L` |
| `gh issue edit N --add-assignee <login>` / `--remove-assignee` | `gh api repos/{owner}/{repo}/issues/N/assignees -f 'assignees[]=<login>'` / the same with `-X DELETE` |
| `gh issue close N --reason "not planned"` | `gh api -X PATCH repos/{owner}/{repo}/issues/N -f state=closed -f state_reason=not_planned` (comment first) |
| `gh issue create` | `gh api repos/{owner}/{repo}/issues -f title='<title>' -F body=@<file> -f 'labels[]=status:triage'` |
| `gh label create L --color ededed` | `gh api repos/{owner}/{repo}/labels -f name='L' -f color=ededed` |
| `gh pr create` | push the branch, then `gh api repos/{owner}/{repo}/pulls -f title='<title>' -f head='<branch>' -f base=main -F body=@<file>` (add `-F draft=true` for a draft) |

Never merge, in any form: no `pulls/N/merge` call.
