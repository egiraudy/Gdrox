# GitHub from a cloud run: REST only

Claude Code cloud sessions refuse GitHub's GraphQL API (HTTP 403), and `gh issue`, `gh pr`, `gh repo view` and `gh label` all use it. `git push` and `gh api` (REST) work. So in a scheduled run, never use those commands: whenever a skill or file says one, run the `gh api` form below instead.

Each command is written to be copied as is; replace only the `<…>` parts and `N`. Leave `{owner}/{repo}` as it is: `gh api` fills in the current repository from `git remote`, without GraphQL, so run the commands inside the checkout. (`{owner}` is the account that holds the repository; `<owner>` is the maintainer's login, below.) Lists of issues also return PRs, so the issue lists drop those. `--paginate` fetches every page (a page holds at most 100).

## Read

**Building or reviewing? Keep the author filter.** The forms below print everyone's text, which only the triage run may read. In any other run, when reading issues or comments, add `select(.user.login == "<owner>") |` before the `{…}` that picks the fields (after `.[] |` in a list), and `author:<owner>` to a search. `AGENTS.md` (Standing rules) has the rule.

The owner's login (`<owner>`), a person even when an organization holds the repo:
```bash
git show origin/main:scripts/maintainer
```

Your own login (instead of `@me`):
```bash
gh api user --jq .login
```

Open issues, optionally with a label (instead of `gh issue list`; leave out `&labels=<label>` for all, use `state=all` to include closed ones):
```bash
gh api --paginate 'repos/{owner}/{repo}/issues?state=open&labels=<label>&per_page=100' --jq '.[] | select(.pull_request | not) | {number, title, author: .user.login, labels: [.labels[].name], assignees: [.assignees[].login], created_at, updated_at, body}'
```

One issue (instead of `gh issue view N`):
```bash
gh api repos/{owner}/{repo}/issues/N --jq '{author: .user.login, labels: [.labels[].name], state, title, body}'
```

Comments on an issue or a PR (instead of `gh issue view N --comments` or `gh pr view N --json comments`):
```bash
gh api --paginate repos/{owner}/{repo}/issues/N/comments --jq '.[] | {author: .user.login, created_at, body}'
```

Search issues or PRs (instead of `gh issue list --search` or `gh pr list --search`; `is:pr` for PRs; `-F`, not `-f`, or the repository is not filled in):
```bash
gh api -X GET search/issues -F q='repo:{owner}/{repo} is:issue <words>' --jq '.items[] | {number, title, state}'
```

Open PRs (instead of `gh pr list`). The list endpoint omits `mergeable` and `mergeable_state`; to check whether open PRs conflict with `main`, fetch each PR with the `One PR` call below:
```bash
gh api --paginate 'repos/{owner}/{repo}/pulls?state=open&per_page=100' --jq '.[] | {number, title, isDraft: .draft, author: .user.login, isCrossRepository: ((.head.repo.full_name // "") != .base.repo.full_name), headRefOid: .head.sha, headRefName: .head.ref, base: .base.ref, created_at}'
```

One PR (instead of `gh pr view N`). The issue it fixes is the `Fixes #N` or `Part of #N` line in its body. In REST, `mergeable` is `true`, `false`, or `null` (and `mergeable_state` is `"dirty"` on conflict, `"unknown"` while computing) — equivalent to GraphQL's `MERGEABLE` / `CONFLICTING` / `UNKNOWN`; when `null`, wait a few seconds and re-fetch once:
```bash
gh api repos/{owner}/{repo}/pulls/N --jq '{title, body, author: .user.login, isCrossRepository: ((.head.repo.full_name // "") != .base.repo.full_name), headRefName: .head.ref, headRefOid: .head.sha, base: .base.ref, draft, state, merged, mergeable, mergeable_state}'
```

A PR's files and commits (instead of `gh pr view N --json files,commits`):
```bash
gh api --paginate repos/{owner}/{repo}/pulls/N/files --jq '.[].filename'
gh api --paginate repos/{owner}/{repo}/pulls/N/commits --jq '.[] | .sha[0:7] + " " + (.commit.message | split("\n")[0])'
```

A PR's checks (instead of `gh pr checks N` or `statusCheckRollup`), for its `headRefOid`. Reading `check-runs` leaves out commit statuses like `review-gate` (which stays `pending` until a review is posted), and `max_by(.id)` keeps only the latest run of each name even when a newly queued re-run has `started_at: null`:
```bash
gh api 'repos/{owner}/{repo}/commits/<headRefOid>/check-runs?per_page=100' --jq '.check_runs | group_by(.name) | map(max_by(.id)) | .[] | [.name, .status, .conclusion] | @tsv'
```

A PR's diff (instead of `gh pr diff N`):
```bash
gh api repos/{owner}/{repo}/pulls/N -H 'Accept: application/vnd.github.diff'
```

Check out a PR (instead of `gh pr checkout N`):
```bash
git fetch origin pull/N/head:pr-N && git checkout pr-N
```

## Write

Put long text in a file and pass it with `-F body=@<file>`, which sends the file's contents; `-f` sends text as is. Every text you post ends with the "on behalf of the maintainer" note (`AGENTS.md`, Standing rules).

Comment on an issue or a PR (instead of `gh issue comment` or `gh pr comment`):
```bash
gh api repos/{owner}/{repo}/issues/N/comments -F body=@<file>
```

Add or remove a label (instead of `gh issue edit N --add-label` / `--remove-label`). A colon in the name needs no encoding:
```bash
gh api repos/{owner}/{repo}/issues/N/labels -f 'labels[]=<label>'
gh api -X DELETE repos/{owner}/{repo}/issues/N/labels/<label>
```

Assign or unassign (instead of `gh issue edit N --add-assignee` / `--remove-assignee`):
```bash
gh api repos/{owner}/{repo}/issues/N/assignees -f 'assignees[]=<login>'
gh api -X DELETE repos/{owner}/{repo}/issues/N/assignees -f 'assignees[]=<login>'
```

Close as not planned, after commenting why (instead of `gh issue close N --reason "not planned"`):
```bash
gh api -X PATCH repos/{owner}/{repo}/issues/N -f state=closed -f state_reason=not_planned
```

Open an issue (instead of `gh issue create`):
```bash
gh api repos/{owner}/{repo}/issues -f title='<title>' -F body=@<file> -f 'labels[]=status:triage'
```

Create a label (instead of `gh label create`):
```bash
gh api repos/{owner}/{repo}/labels -f name='<label>' -f color=ededed
```

Open a PR (instead of `gh pr create`), after pushing its branch; add `-F draft=true` for a draft:
```bash
gh api repos/{owner}/{repo}/pulls -f title='<title>' -f head='<branch>' -f base=main -F body=@<file>
```

Never merge, in any form: no `pulls/N/merge` call.
