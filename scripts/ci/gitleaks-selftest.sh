#!/usr/bin/env bash
# Self-test for the custom gitleaks rule `url-embedded-credentials` in .gitleaks.toml.
# Proves the rule FIRES on an inline URL password and does NOT fire on an env-var placeholder.
# Usage: scripts/ci/gitleaks-selftest.sh <path-to-gitleaks-binary>   (run from the repo root)
# The positive sample is assembled at runtime so this file itself never matches the rule.
set -euo pipefail
gl="${1:?usage: $0 <gitleaks-binary>}"
cfg="$PWD/.gitleaks.toml"
work="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/gitleaks-selftest.$$"
rm -rf "$work"; mkdir -p "$work/pos" "$work/neg"
trap 'rm -rf "$work"' EXIT

pw="Sup3r""S3cretPw"
printf 'DATABASE_URL=postgres://u:%s@localhost/db\n' "$pw" > "$work/pos/sample.env"
# Placeholders must not fire. ${VAR} is the required case; $VAR and <password> also exercise the
# rule's own exclusion of $ < > { } (gitleaks filters ${VAR} by itself, so that line alone would
# not notice the exclusion being dropped).
printf '%s\n' 'DATABASE_URL=postgres://perp:${PERP_DB_PASSWORD}@localhost/db' \
               'DATABASE_URL=postgres://perp:$PERP_DB_PASSWORD@localhost/db' \
               'DATABASE_URL=postgres://perp:<password>@localhost/db' > "$work/neg/sample.env"

# --exit-code 42 so "found a leak" is distinguishable from any other failure (a missing rule,
# a bad config): the positive case must return EXACTLY 42, the negative case EXACTLY 0.
scan() { rc=0; "$gl" dir "$1" --config "$cfg" --gitleaks-ignore-path "$work" --redact --no-banner \
           --enable-rule url-embedded-credentials --exit-code 42 --log-level error || rc=$?; }

scan "$work/pos"
if [ "$rc" -ne 42 ]; then
  echo "::error::self-test FAILED: url-embedded-credentials did not fire on an inline URL password (rc=$rc)"; exit 1
fi
echo "ok: url-embedded-credentials fires on postgres://u:<password>@localhost/db"
scan "$work/neg"
if [ "$rc" -ne 0 ]; then
  echo "::error::self-test FAILED: url-embedded-credentials fired on a placeholder (rc=$rc)"; exit 1
fi
echo 'ok: url-embedded-credentials ignores postgres://perp:${PERP_DB_PASSWORD}@localhost/db (and $VAR, <password>)'
