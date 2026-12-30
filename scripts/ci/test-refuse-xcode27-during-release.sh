#!/usr/bin/env bash
# Tests for refuse-xcode27-during-release.sh, against a fake gh.
#
#   scripts/ci/test-refuse-xcode27-during-release.sh
set -uo pipefail

here=$(CDPATH="" cd -- "$(dirname "$0")" && pwd)
script="$here/refuse-xcode27-during-release.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

fail() {
  echo "FAIL: $1" >&2
  failures=$((failures + 1))
}

mkdir -p "$work/bin" "$work/fx"
cat >"$work/bin/gh" <<'EOF'
#!/usr/bin/env bash
path=$2
name=$(printf '%s' "$path" | tr '/?=&' '____')
if [ -f "$FX/$name" ]; then
  cat "$FX/$name"
else
  echo '{"workflow_runs":[]}'
fi
EOF
chmod +x "$work/bin/gh"

run() {
  env -i PATH="$work/bin:$PATH" HOME="$HOME" FX="$work/fx" \
    GITHUB_REPOSITORY=o/r bash "$script" >"$work/log" 2>&1
  rc=$?
}

fixture() {
  workflow=$1
  status=$2
  body=$3
  path="repos/o/r/actions/workflows/${workflow}/runs?status=${status}&per_page=50"
  name=$(printf '%s' "$path" | tr '/?=&' '____')
  printf '%s\n' "$body" >"$work/fx/$name"
}

# An idle repo may use xcode-27.
run
if [ "$rc" -ne 0 ]; then
  fail "idle repo refused: $(tr '\n' ' ' <"$work/log")"
fi

# A tag cross-build still in progress refuses xcode-27.
fixture cross-build.yml in_progress '{"workflow_runs":[{"head_branch":"v0.4.2","html_url":"https://example.test/run/1"}]}'
run
if [ "$rc" -eq 0 ]; then
  fail "in-progress tag was allowed"
fi
if ! grep -q 'v0.4.2' "$work/log"; then
  fail "refusal did not name the tag: $(tr '\n' ' ' <"$work/log")"
fi

# A main-branch build is not a release tag.
rm -rf "$work/fx"
mkdir -p "$work/fx"
fixture cross-build.yml in_progress '{"workflow_runs":[{"head_branch":"main","html_url":"https://example.test/run/2"}]}'
run
if [ "$rc" -ne 0 ]; then
  fail "main cache warm refused xcode-27: $(tr '\n' ' ' <"$work/log")"
fi

# A queued desktop tag also refuses.
fixture desktop-build.yml queued '{"workflow_runs":[{"head_branch":"beta-3","event":"push","html_url":"https://example.test/run/3"}]}'
run
if [ "$rc" -eq 0 ]; then
  fail "queued beta tag was allowed"
fi

# A branch whose name starts with v is not a release tag.
rm -rf "$work/fx"
mkdir -p "$work/fx"
fixture desktop-build.yml in_progress '{"workflow_runs":[{"head_branch":"vendor-update","event":"workflow_dispatch","html_url":"https://example.test/run/4"}]}'
run
if [ "$rc" -ne 0 ]; then
  fail "vendor-update run refused xcode-27: $(tr '\n' ' ' <"$work/log")"
fi

# A pull request whose branch looks like a version tag is still not a release.
rm -rf "$work/fx"
mkdir -p "$work/fx"
fixture cross-build.yml queued '{"workflow_runs":[{"head_branch":"v0.4.3-fix","event":"pull_request","html_url":"https://example.test/run/5"}]}'
run
if [ "$rc" -ne 0 ]; then
  fail "version-like pull request refused xcode-27: $(tr '\n' ' ' <"$work/log")"
fi

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "refuse-xcode27-during-release tests passed"
