#!/usr/bin/env bash
# Tests for scripts/release-dates.sh (#581), with curl stubbed. Run: scripts/tests/release-dates.test.sh
set -euo pipefail
script="$(cd "$(dirname "$0")" && pwd)/../release-dates.sh"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
cat > "$work/curl" <<'STUB'
#!/usr/bin/env bash
case "${@: -1}" in
  */crates/libc/0.2.1) echo '{"version": {"num": "0.2.1", "created_at": "2027-01-01T00:00:00Z", "yanked": false, "extra": 1}}' ;;
  *) exit 22 ;;
esac
STUB
chmod +x "$work/curl"
got="$(printf '%s\n' "libc 0.2.1" "gone 1.0.0" "../x 1.0.0" "" | PATH="$work:$PATH" REGISTRY_WAIT=0 "$script")"
want='[{"name":"libc","version":"0.2.1","created_at":"2027-01-01T00:00:00Z","yanked":false}]'
[ "$got" = "$want" ] || { echo "FAIL release dates: $got"; exit 1; }
echo "release-dates.test.sh: all passed"
