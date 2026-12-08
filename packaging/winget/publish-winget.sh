#!/usr/bin/env bash
# Open a microsoft/winget-pkgs pull request for each Axon Windows package of a
# GitHub Release (ADR 0120):
#
#   TAG=v0.3.2 WINGET_TOKEN=... packaging/winget/publish-winget.sh [app...]
#
# Apps are axon-server, axon-tui and axon (all three by default). For each,
# render.sh fills the templates from the release, the manifests are committed
# to a new branch of the matrix-axon/winget-pkgs fork through the GitHub API
# (winget-pkgs is far too large to clone for three files), and a pull request
# is opened against microsoft/winget-pkgs master.
#
# Only stable vX.Y.Z tags publish. A package is skipped, not failed, when
# winget-pkgs already has that version or a newer one, or has an open pull
# request for it, so re-running a tag is safe. The desktop installer is
# attached by desktop-build.yml, usually after this workflow's zips: if it
# has not appeared after 20 minutes, the server and TUI are still submitted,
# and a later run of the same tag submits the desktop app.
#
# WINGET_TOKEN is a classic personal access token with public_repo, able to
# push to the fork. It is used only for writes; reads use gh's own login
# (GH_TOKEN in CI). The script un-exports it on start, so only gh_write's gh
# calls see it in their environment.
#
# Dry run (no token, no writes): check, render, and print what would be
# submitted.
#
#   TAG=v0.3.2 packaging/winget/publish-winget.sh --dry-run
set -euo pipefail

repo=${REPO:-matrix-axon/matrix-axon}
upstream=${UPSTREAM_REPO:-microsoft/winget-pkgs}
fork=${FORK_REPO:-matrix-axon/winget-pkgs}
here=$(CDPATH="" cd -- "$(dirname "$0")" && pwd)

dry_run=0
apps=()
while [ $# -gt 0 ]; do
	case "$1" in
	--dry-run)
		dry_run=1
		shift
		;;
	-h | --help)
		sed -n '2,27p' "$0" >&2
		exit 0
		;;
	-*)
		echo "unknown argument: $1" >&2
		exit 2
		;;
	*)
		apps+=("$1")
		shift
		;;
	esac
done
[ ${#apps[@]} -gt 0 ] || apps=(axon-server axon-tui axon)

if [ -z "${TAG:-}" ]; then
	echo "TAG is required (the release tag, for example v0.3.2)" >&2
	exit 2
fi
if ! printf '%s' "$TAG" | grep -Eq '^v[0-9]+(\.[0-9]+)+$'; then
	echo "skipping $TAG: only stable vX.Y.Z tags are published to winget"
	exit 0
fi
for r in "$repo" "$upstream" "$fork"; do
	if ! printf '%s' "$r" | grep -Eq '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$'; then
		echo "refusing repository name: $r" >&2
		exit 1
	fi
done
if [ "$dry_run" -eq 0 ] && [ -z "${WINGET_TOKEN:-}" ]; then
	echo "WINGET_TOKEN is required to push to $fork and open pull requests on $upstream" >&2
	echo "In GitHub Actions the workflow copies secrets.WINGET_TOKEN into it." >&2
	exit 1
fi
# Strip a trailing newline so it is not part of the token.
if [ -n "${WINGET_TOKEN:-}" ]; then
	WINGET_TOKEN=${WINGET_TOKEN//$'\r'/}
	WINGET_TOKEN=${WINGET_TOKEN//$'\n'/}
	# Keep it a shell variable only, so render.sh and gh read calls do not
	# inherit it; gh_write passes it to gh alone.
	export -n WINGET_TOKEN
fi

version=${TAG#v}
fork_owner=${fork%%/*}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Writes go through WINGET_TOKEN; everything else uses gh's own login.
gh_write() {
	GH_TOKEN="$WINGET_TOKEN" gh "$@"
}

# True when dotted-numeric version $1 is older than $2.
version_lt() {
	[ "$1" = "$2" ] && return 1
	[ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | head -n 1)" = "$1" ]
}

# The versions of a package on winget-pkgs master, one per line; nothing for
# a package that does not exist there yet. Any error other than "not found"
# stops the script rather than being read as "no versions".
published_versions() {
	local out
	if out=$(gh api "repos/$upstream/contents/manifests/m/MatrixAxon/$1?ref=master" \
		--jq '.[] | select(.type == "dir") | .name' 2>"$work/api.err"); then
		printf '%s\n' "$out"
	elif grep -q 'HTTP 404' "$work/api.err"; then
		return 0
	else
		cat "$work/api.err" >&2
		return 1
	fi
}

# The number of an open pull request on winget-pkgs for this package and
# version, by title ("New version: MatrixAxon.X version V" or "New package:
# ..."), or nothing.
open_pr() {
	gh pr list --repo "$upstream" --state open \
		--search "\"MatrixAxon.$1 version $2\" in:title" \
		--json number,title |
		jq -r --arg t "MatrixAxon.$1 version $2" '.[] | select(.title | endswith($t)) | .number' |
		head -n 1
}

# Poll the release for an asset: $1 name, $2 attempts, $3 seconds between.
wait_for_asset() {
	local attempt=1 names
	while [ "$attempt" -le "$2" ]; do
		# Capture the list first: grep -q exits at its first match, and under
		# pipefail a still-writing gh would then read as "not found".
		if names=$(gh release view "$TAG" --repo "$repo" --json assets --jq '.assets[].name') &&
			grep -Fxq "$1" <<<"$names"; then
			return 0
		fi
		echo "waiting for $1 on $TAG (attempt $attempt of $2)" >&2
		sleep "$3"
		attempt=$((attempt + 1))
	done
	return 1
}

fork_synced=0
# Bring the fork's master up to microsoft/winget-pkgs master, once per run, so
# a branch made from it is current. Fails if the fork's master has commits of
# its own; nothing should ever be committed there.
sync_fork() {
	[ "$fork_synced" -eq 1 ] && return 0
	gh_write api -X POST "repos/$fork/merge-upstream" -f branch=master --jq .message || return 1
	fork_synced=1
}

pr_body() {
	local pkg=$1 kind=$2
	# The templates come from the checkout this run uses, which on a manual
	# run is the dispatching ref and not necessarily $TAG.
	local ref
	ref=$(git -C "$here" rev-parse HEAD 2>/dev/null) || ref=$TAG
	cat <<EOF
## 📖 Description

$kind \`MatrixAxon.$pkg\` $version, from the Axon [$TAG release](https://github.com/$repo/releases/tag/$TAG).

Opened by the Axon release workflow. The manifests are rendered from the templates in [\`packaging/winget\`](https://github.com/$repo/tree/$ref/packaging/winget), with the installer hash computed from the release asset. The workflow does not run \`winget validate\` or \`winget install\`, so those boxes are not ticked.

## ✅ Checklist

- [x] Signed the [Contributor License Agreement](https://cla.opensource.microsoft.com)
- [ ] Linked to an issue (if applicable)

## 📦 Manifest Checklist

- [x] Checked that there aren't other open [pull requests](https://github.com/microsoft/winget-pkgs/pulls) for the same manifest update/change
- [x] This PR only modifies one (1) manifest
- [ ] Validated manifest locally with \`winget validate --manifest <path>\`
- [ ] Tested manifest locally with \`winget install --manifest <path>\`
- [ ] Manifest conforms to the latest schema (these declare 1.12.0)
EOF
}

# Commit the rendered manifests to a branch of the fork and open the pull
# request. $1 package, $2 manifest directory, $3 title.
submit() {
	local pkg=$1 dir=$2 title=$3
	local branch="MatrixAxon.$pkg-$version"
	local path_prefix="manifests/m/MatrixAxon/$pkg/$version"
	local base base_tree tree commit f

	# The caller runs this in an || list, where set -e does not apply, so
	# every step reports its own failure.
	sync_fork || return 1
	base=$(gh_write api "repos/$fork/git/ref/heads/master" --jq .object.sha) || return 1
	base_tree=$(gh_write api "repos/$fork/git/commits/$base" --jq .tree.sha) || return 1

	for f in "$dir"/*.yaml; do
		jq -n --arg path "$path_prefix/$(basename "$f")" --rawfile content "$f" \
			'{path: $path, mode: "100644", type: "blob", content: $content}'
	done | jq -s --arg base "$base_tree" '{base_tree: $base, tree: .}' >"$work/tree.json" || return 1
	tree=$(gh_write api "repos/$fork/git/trees" --input "$work/tree.json" --jq .sha) || return 1

	jq -n --arg message "$title" --arg tree "$tree" --arg parent "$base" \
		'{message: $message, tree: $tree, parents: [$parent]}' >"$work/commit.json" || return 1
	commit=$(gh_write api "repos/$fork/git/commits" --input "$work/commit.json" --jq .sha) || return 1

	# A branch left by an earlier run that never opened its pull request
	# answers 422 "Reference already exists" and is moved to the new commit;
	# any other error (auth, rate limit) is reported as it is.
	if ! gh_write api "repos/$fork/git/refs" -f "ref=refs/heads/$branch" -f "sha=$commit" \
		--silent 2>"$work/ref.err"; then
		if ! grep -q 'HTTP 422' "$work/ref.err"; then
			cat "$work/ref.err" >&2
			return 1
		fi
		gh_write api -X PATCH "repos/$fork/git/refs/heads/$branch" \
			-f "sha=$commit" -F force=true --silent || return 1
	fi

	jq -n --arg title "$title" --arg head "$fork_owner:$branch" --rawfile body "$work/body.md" \
		'{title: $title, head: $head, base: "master", body: $body}' \
		>"$work/pr.json" || return 1
	gh_write api "repos/$upstream/pulls" --input "$work/pr.json" --jq .html_url
}

failed=0
for app in "${apps[@]}"; do
	case "$app" in
	axon-server) pkg=AxonServer asset=axon-server-windows.zip attempts=6 delay=10 ;;
	axon-tui) pkg=AxonTui asset=axon-tui-windows.zip attempts=6 delay=10 ;;
	axon) pkg=Axon asset="Axon_${version}_x64-setup.exe" attempts=40 delay=30 ;;
	*)
		echo "unknown app: $app (axon-server, axon-tui or axon)" >&2
		exit 2
		;;
	esac

	if ! versions=$(published_versions "$pkg"); then
		echo "could not list MatrixAxon.$pkg in $upstream; going on to the next package" >&2
		failed=1
		continue
	fi
	if grep -Fxq "$version" <<<"$versions"; then
		echo "MatrixAxon.$pkg $version is already in $upstream; skipping"
		continue
	fi
	newest=$(printf '%s\n' "$versions" | sed '/^$/d' | sort -V | tail -n 1)
	if [ -n "$newest" ] && version_lt "$version" "$newest"; then
		echo "MatrixAxon.$pkg has $newest in $upstream, newer than $version; skipping"
		continue
	fi
	pr=$(open_pr "$pkg" "$version")
	if [ -n "$pr" ]; then
		echo "MatrixAxon.$pkg $version already has an open pull request: https://github.com/$upstream/pull/$pr; skipping"
		continue
	fi

	if ! wait_for_asset "$asset" "$attempts" "$delay"; then
		echo "release $TAG has no $asset; not submitting MatrixAxon.$pkg (a later run of $TAG will)" >&2
		failed=1
		continue
	fi

	if ! REPO=$repo TAG=$TAG "$here/render.sh" "$work/out" "$app"; then
		echo "could not render MatrixAxon.$pkg $version; going on to the next package" >&2
		failed=1
		continue
	fi
	dir="$work/out/manifests/m/MatrixAxon/$pkg/$version"
	if [ -n "$newest" ]; then
		kind="New version:" desc="New version of"
	else
		kind="New package:" desc="First submission of"
	fi
	title="$kind MatrixAxon.$pkg version $version"
	pr_body "$pkg" "$desc" >"$work/body.md"

	if [ "$dry_run" -eq 1 ]; then
		echo "dry run: would open \"$title\" from $fork_owner:MatrixAxon.$pkg-$version with:"
		ls "$dir"
		continue
	fi
	if ! submit "$pkg" "$dir" "$title"; then
		echo "could not submit MatrixAxon.$pkg $version; going on to the next package" >&2
		failed=1
	fi
done

exit "$failed"
