#!/usr/bin/env bash
# The caller must have signed both the file and its exact tag on a hosted runner.
set -euo pipefail
case "$1" in registry|advisories) ;; *) exit 2 ;; esac
file="bundle/$1.json"
branch="catalog/$GITHUB_REF_NAME"
git fetch origin main
test "$(git rev-parse FETCH_HEAD)" = "$GITHUB_SHA"
git switch -c "$branch"
git add -- "$file" "$file.sigstore.json"
git -c user.name='github-actions[bot]' -c user.email='41898282+github-actions[bot]@users.noreply.github.com' \
  commit -m "bundle: refresh $1 for $GITHUB_REF_NAME" -- "$file" "$file.sigstore.json"
git push origin "HEAD:refs/heads/$branch"
gh pr create --base main --head "$branch" --title "bundle: refresh $1 for $GITHUB_REF_NAME" \
  --body "Signed metadata from $GITHUB_SHA. Review and merge separately. No client defaults changed."
