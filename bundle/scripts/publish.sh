#!/usr/bin/env bash
# Commit one signed file and its proof to the catalog branch that clients read.
# Usage: publish.sh DIRECTORY registry|advisories
set -euo pipefail
case "$2" in registry|advisories) ;; *) exit 2 ;; esac
dir=$(cd "$1" && pwd)
branch=refs/heads/catalog
seen=refs/remotes/origin/catalog
GIT_INDEX_FILE=$(mktemp -d)/index
export GIT_INDEX_FILE
export GIT_AUTHOR_NAME='github-actions[bot]' GIT_COMMITTER_NAME='github-actions[bot]'
export GIT_AUTHOR_EMAIL='41898282+github-actions[bot]@users.noreply.github.com'
export GIT_COMMITTER_EMAIL="$GIT_AUTHOR_EMAIL"
for attempt in 1 2 3 4 5; do
  parent=()
  git read-tree --empty
  # An unreachable remote must not look like a branch that does not exist yet.
  if [[ -n "$(git ls-remote origin "$branch")" ]]; then
    git fetch --quiet origin "+$branch:$seen"
    git read-tree "$seen"
    parent=(-p "$(git rev-parse "$seen")")
  fi
  for file in "$2.json" "$2.json.sigstore.json"; do
    test -s "$dir/$file"
    git update-index --add --cacheinfo "100644,$(git hash-object -w --no-filters "$dir/$file"),$file"
  done
  # A CDN can serve the new file beside the old proof for some minutes, so clients
  # look here first. Old proofs stay, because the old file can be served as well.
  digest=$(python3 -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$dir/$2.json")
  git update-index --add --cacheinfo "100644,$(git hash-object -w --no-filters "$dir/$2.json.sigstore.json"),proofs/$digest.sigstore.json"
  commit=$(git commit-tree "$(git write-tree)" ${parent[@]+"${parent[@]}"} -m "publish $2 from ${GITHUB_REF_NAME:?}")
  if git push --quiet origin "$commit:$branch"; then
    echo "published $2 as $commit"
    exit
  fi
  sleep "$attempt"
done
exit 1
