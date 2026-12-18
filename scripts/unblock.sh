#!/usr/bin/env bash
# The unblock step of the triage sweep in .github/workflows/tickets.yml (#441): for every open
# status:blocked issue whose owner-authored "Blocked by #N" tickets are all closed, move it to
# status:ready (when scripts/check-ready.sh passes), else to status:triage, or close it when it is a
# "Split into ..." umbrella. Repeats while a pass changes something, since a close made with the
# workflow token starts no workflow.
# Needs GH_REPO and OWNER in the environment, and an authenticated `gh` on PATH. Tests stub `gh`:
# scripts/tests/unblock.test.sh.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
# Only owner-authored text counts (body when opened by the owner, plus owner comments),
# read by scripts/ticket-text.sh, which ignores HTML comments, fenced code, quoted lines
# and inline code. Moves to status:triage (not ready) so triage re-checks readiness and any
# non-issue blockers, or to status:ready when scripts/check-ready.sh passes (#441).
extract_blockers() { "$here/ticket-text.sh" blockers; }
# An owner comment saying "Split into ..." and naming its sub-issues marks an umbrella
# ticket: once they all close there is nothing left to do on it, so it closes itself.
is_split() { "$here/ticket-text.sh" umbrella; }

nl=$'\n'
err_file="$(mktemp)"
trap 'rm -f "$err_file"' EXIT

# Closing an umbrella can unblock the ticket waiting on it, and a close made with this
# token starts no workflow: so go round again until a pass changes nothing.
  for _ in 1 2 3 4 5; do
  changed=false
  blocked="$(gh api --paginate "repos/$GH_REPO/issues?state=open&labels=status:blocked&per_page=100" \
    --jq '.[] | select(.pull_request == null) | [.number, .user.login, (.body // "")] | @json')"
  while IFS= read -r row; do
    [ -n "$row" ] || continue
    n="$(printf '%s' "$row" | jq -r '.[0]')"
    author="$(printf '%s' "$row" | jq -r '.[1]')"
    body="$(printf '%s' "$row" | jq -r '.[2]')"

    raw=""
    if [ "$author" = "$OWNER" ]; then
      raw="$(printf '%s' "$body" | extract_blockers)"
    fi

    comments="$(gh api --paginate "repos/$GH_REPO/issues/$n/comments?per_page=100" \
      --jq '.[] | [.user.login, (.created_at // ""), (.body // "")] | @json')"
    last_unblock=""
    split=false
    while IFS= read -r crow; do
      [ -n "$crow" ] || continue
      cauthor="$(printf '%s' "$crow" | jq -r '.[0]')"
      ccreated="$(printf '%s' "$crow" | jq -r '.[1]')"
      cbody="$(printf '%s' "$crow" | jq -r '.[2]')"
      if [ "$cauthor" = "$OWNER" ]; then
        if printf '%s' "$cbody" | is_split; then split=true; fi
        found="$(printf '%s' "$cbody" | extract_blockers)"
        if [ -n "$found" ]; then
          raw="${raw:+$raw$nl}$found"
        fi
      elif [ "$cauthor" = "github-actions[bot]" ] && printf '%s' "$cbody" | grep -qE '^Unblocked \('; then
        if [ -z "$last_unblock" ] || [[ "$ccreated" > "$last_unblock" ]]; then
          last_unblock="$ccreated"
        fi
      fi
    done <<< "$comments"

    blockers="$(printf '%s\n' "$raw" | grep -E '^[0-9]+$' | sort -nu || true)"
    if [ -z "$blockers" ]; then
      echo "#$n: no owner-authored Blocked by #N reference, left blocked"
      continue
    fi

    all_closed=true
    max_closed_at=""
    list=""
    for b in $blockers; do
      if bjson="$(gh api "repos/$GH_REPO/issues/$b" 2>"$err_file")"; then
        bstate="$(printf '%s' "$bjson" | jq -r '.state')"
        bclosed="$(printf '%s' "$bjson" | jq -r '.closed_at // ""')"
      elif grep -qE 'HTTP (404|410)' "$err_file"; then
        echo "#$n: blocker #$b not found (404/410), left blocked"
        all_closed=false
        break
      else
        cat "$err_file" >&2
        exit 1
      fi
      if [ "$bstate" != closed ]; then
        echo "#$n: still blocked by #$b ($bstate)"
        all_closed=false
        break
      fi
      if [ -n "$bclosed" ] && { [ -z "$max_closed_at" ] || [[ "$bclosed" > "$max_closed_at" ]]; }; then
        max_closed_at="$bclosed"
      fi
      list="${list:+$list, }#$b"
    done
    [ "$all_closed" = true ] || continue

    # Avoid ping-ponging if triage later re-applied status:blocked for a non-issue reason
    # without removing an older closed Blocked by #N reference.
    if [ -n "$last_unblock" ] && { [ -z "$max_closed_at" ] || ! [[ "$max_closed_at" > "$last_unblock" ]]; }; then
      echo "#$n: already unblocked at $last_unblock and no blocker closed since, left blocked"
      continue
    fi

    # The list may be stale: triage relabels tickets too, and its closes start this sweep.
    now="$(gh issue view "$n" --json state,labels \
      --jq '[.state, (.labels[].name | select(startswith("status:")))] | join(",")')"
    if [ "$now" != OPEN,status:blocked ]; then echo "#$n: is $now now, left alone"; continue; fi
    # An umbrella whose sub-issues are all closed has nothing left: close it, which in turn
    # frees whatever waits on it (next pass).
    if [ "$split" = true ] && [ "$author" = "$OWNER" ]; then
      gh issue edit "$n" --remove-label status:blocked >/dev/null
      gh issue close "$n" --reason completed --comment "Closed: split into sub-issues ($list), and they are all closed. (#441)" >/dev/null
      echo "#$n: closed (split; $list closed)"
      changed=true
      continue
    fi

    # Every blocker is closed: if the mechanical half of the Definition of Ready also holds
    # (scripts/check-ready.sh, #441), the ticket is workable now, not at the next triage run.
    # Only the owner's own tickets are judged, and only their text reaches the script.
    target=status:triage
    if [ "$author" = "$OWNER" ]; then
      ISSUE_LABELS="$(gh issue view "$n" --json labels --jq '.labels[].name | select(. != "status:blocked")'; echo status:triage)"
      ISSUE_BODY="$body"
      ISSUE_AUTHOR="$author"
      ISSUE_COMMENTS="$(printf '%s' "$comments" | jq -rs --arg owner "$OWNER" '[.[] | select(.[0] == $owner) | .[2]] | join("\u001e")')"
      export ISSUE_LABELS ISSUE_BODY ISSUE_AUTHOR ISSUE_COMMENTS
      if BLOCKERS_CLOSED=1 "$here/check-ready.sh" >/dev/null; then target=status:ready; fi
    fi
    gh issue edit "$n" --remove-label status:blocked --add-label "$target" >/dev/null
    if [ "$target" = status:ready ]; then
      gh issue comment "$n" --body "Unblocked ($list closed) and complete on every mechanical check of the Definition of Ready: moved to status:ready without waiting for the daily triage run. Duplicates were not searched. (\`scripts/check-ready.sh\`, #441)" >/dev/null
      # A label set with this token starts no workflow, so native-status won't run for it.
      gh api -X PATCH "repos/$GH_REPO/issues/$n" -f status='Todo' --silent \
        || echo "::warning::#$n: native status not set; the daily sweep retries"
    else
      gh issue comment "$n" --body "Unblocked ($list closed). Moved to status:triage." >/dev/null
    fi
    echo "#$n: $target (was status:blocked; $list closed)"
    changed=true
  done <<< "$blocked"
  [ "$changed" = true ] || break
  done
