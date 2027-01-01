#!/usr/bin/env bash
# Release helper: bump version, test, commit, tag, push branch+tag atomically.
# Pushing the vX.Y.Z tag triggers .github/workflows/release.yml.
set -euo pipefail

die() {
  echo "release: $*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
usage: scripts/release.sh [patch|minor|major|X.Y.Z] [--yes] [--no-push]

Bumps PKGBUILD pkgver/pkgrel, Cargo.toml and Cargo.lock, runs tests,
creates a release commit, tags vX.Y.Z, and pushes branch + tag atomically.
EOF
}

bump="patch"
assume_yes=0
do_push=1
for arg in "$@"; do
  case "$arg" in
    -h|--help) usage; exit 0 ;;
    -y|--yes) assume_yes=1 ;;
    --no-push) do_push=0 ;;
    patch|minor|major) bump="$arg" ;;
    v[0-9]*.[0-9]*.[0-9]*|[0-9]*.[0-9]*.[0-9]*) bump="${arg#v}" ;;
    *) usage >&2; die "unknown argument: $arg" ;;
  esac
done

root=$(git rev-parse --show-toplevel)
cd "$root"
branch=$(git branch --show-current)
[ -n "$branch" ] || die "detached HEAD; check out a branch"

if ! git diff --quiet || ! git diff --cached --quiet; then
  die "working tree has uncommitted changes"
fi
if [ -n "$(git ls-files --others --exclude-standard)" ]; then
  die "working tree has untracked files"
fi

remote="${REMOTE:-$(git config --get "branch.$branch.remote" || true)}"
remote="${remote:-origin}"
git remote get-url "$remote" >/dev/null 2>&1 \
  || die "remote '$remote' not found"

version_files=(PKGBUILD Cargo.toml Cargo.lock)
lock_pkgs=(vesper)

old_ver=$(sed -n 's/^pkgver=//p' PKGBUILD)
[[ "$old_ver" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
  || die "PKGBUILD pkgver must be X.Y.Z (got '$old_ver')"

cargo_ver=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' Cargo.toml | head -n 1)
[ "$cargo_ver" = "$old_ver" ] \
  || die "Cargo.toml version '$cargo_ver' does not match PKGBUILD pkgver '$old_ver'"

if [[ "$bump" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  new_ver="$bump"
else
  IFS=. read -r major minor patch <<<"$old_ver"
  case "$bump" in
    major) new_ver="$((major + 1)).0.0" ;;
    minor) new_ver="$major.$((minor + 1)).0" ;;
    patch) new_ver="$major.$minor.$((patch + 1))" ;;
  esac
fi

[ "$new_ver" != "$old_ver" ] || die "new version equals current version $old_ver"
highest=$(printf '%s\n%s\n' "$old_ver" "$new_ver" | sort -V | tail -n 1)
[ "$highest" = "$new_ver" ] \
  || die "new version $new_ver must be greater than $old_ver"

if git rev-parse -q --verify "refs/tags/v$new_ver" >/dev/null; then
  die "tag v$new_ver already exists locally"
fi
remote_tag=$(git ls-remote --tags "$remote" "refs/tags/v$new_ver") \
  || die "cannot query remote '$remote'"
[ -z "$remote_tag" ] || die "tag v$new_ver already exists on $remote"

sed -i "s/^pkgver=.*/pkgver=$new_ver/" PKGBUILD
sed -i "s/^pkgrel=.*/pkgrel=1/" PKGBUILD
sed -i "s/^version = \".*\"/version = \"$new_ver\"/" Cargo.toml
for pkg in "${lock_pkgs[@]}"; do
  sed -i "/^name = \"$pkg\"$/{n;s/^version = \"[^\"]*\"$/version = \"$new_ver\"/;}" Cargo.lock
done

ok=1
grep -qx "pkgver=$new_ver" PKGBUILD || ok=0
grep -qx "pkgrel=1" PKGBUILD || ok=0
[ "$(sed -n 's/^version = "\([^"]*\)"$/\1/p' Cargo.toml | head -n 1)" = "$new_ver" ] || ok=0
for pkg in "${lock_pkgs[@]}"; do
  grep -A1 -x "name = \"$pkg\"" Cargo.lock \
    | grep -qx "version = \"$new_ver\"" || ok=0
done
if [ "$ok" -ne 1 ]; then
  git checkout -- "${version_files[@]}"
  die "failed to update version fields"
fi

echo "Running tests..."
if ! cargo test --locked; then
  git checkout -- "${version_files[@]}"
  die "tests failed; version files restored"
fi

echo
echo "Release $old_ver -> $new_ver (tag v$new_ver)"
git --no-pager diff -- "${version_files[@]}"
echo
if [ "$assume_yes" -ne 1 ]; then
  read -r -p "Create commit and tag v$new_ver? [y/N] " answer
  case "$answer" in
    y|Y|yes|YES) ;;
    *) git checkout -- "${version_files[@]}"; echo "aborted."; exit 1 ;;
  esac
fi

git add "${version_files[@]}"
git commit -m "release: v$new_ver"
git tag "v$new_ver"

if [ "$do_push" -ne 1 ]; then
  echo "Created local commit and tag v$new_ver."
  echo "Push with: git push --atomic $remote $branch v$new_ver"
  exit 0
fi

git push --atomic "$remote" "$branch" "v$new_ver"
echo "Pushed $branch and v$new_ver to $remote; release workflow triggered."
