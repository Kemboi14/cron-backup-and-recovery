#!/usr/bin/env bash
# In GitHub Actions: save how this run went, with the end of the log of each failed job, as
# refs/status/NAME of the repository. It is no branch. Whoever can fetch can read it:
#   git fetch origin refs/status/release && git show FETCH_HEAD:status.txt
set -euo pipefail
api="repos/$GITHUB_REPOSITORY/actions"
{
  echo "$GITHUB_WORKFLOW $GITHUB_REF_NAME $GITHUB_SHA $(date -u +%FT%TZ)"
  echo "$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID"
  gh api --paginate "$api/runs/$GITHUB_RUN_ID/jobs" --jq '.jobs[] | "\(.name): \(.conclusion // .status)" + ([.steps[]? | select(.conclusion == "failure") | " at: " + .name] | join(","))'
  if [[ $GITHUB_REF == refs/tags/* ]]; then
    echo "--- downloads"
    gh release view "$GITHUB_REF_NAME" --repo "$GITHUB_REPOSITORY" --json isDraft,isPrerelease,url,assets \
      --jq '"\(.url) draft=\(.isDraft) prerelease=\(.isPrerelease)", (.assets[] | "\(.size) \(.name)")' || echo "no release"
  fi
  for id in $(gh api --paginate "$api/runs/$GITHUB_RUN_ID/jobs" --jq '.jobs[] | select(.conclusion == "failure") | .id'); do
    echo "--- log of job $id"
    # curl, because gh refuses to print logs with colours.
    curl -sSfL -H "Authorization: Bearer $GH_TOKEN" "$GITHUB_API_URL/$api/jobs/$id/logs" | sed 's/\x1b\[[0-9;]*[A-Za-z]//g' | tail -n 250 | cut -c1-600 || echo "no log"
  done
} >status.txt 2>&1 || true
cat status.txt
export GIT_AUTHOR_NAME=ci GIT_AUTHOR_EMAIL=ci@localhost GIT_COMMITTER_NAME=ci GIT_COMMITTER_EMAIL=ci@localhost
blob=$(git hash-object -w status.txt)
tree=$(printf '100644 blob %s\tstatus.txt\n' "$blob" | git mktree)
git push --force origin "$(git commit-tree "$tree" -m "$GITHUB_WORKFLOW")":"refs/status/$1"
