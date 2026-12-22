#!/usr/bin/env bash
# Verify the issuing workflow, operator, artifact and revision before using this release.
set -euo pipefail
[[ "$BUILD_RUN_ID" =~ ^[1-9][0-9]*$ && "$ARTIFACT_ID" =~ ^[1-9][0-9]*$ ]] || exit 1
# A web-only release cannot be a first start.
[[ "$RELEASE_SHA256" =~ ^[0-9a-f]{64}$ && "$FIRST_START $WEB_ONLY" =~ ^(true\ false|false\ (true|false))$ ]] || exit 1
api="repos/$GITHUB_REPOSITORY/actions"
workflow_id=$(gh api "$api/workflows/build-mainnet.yml" --jq .id)
[[ "$workflow_id" =~ ^[1-9][0-9]*$ ]] || exit 1
gh api "$api/runs/$BUILD_RUN_ID" | jq -e --arg workflow "$workflow_id" '
  (.id | tostring) == env.BUILD_RUN_ID and .run_attempt == 1 and
  (.repository.id | tostring) == env.GITHUB_REPOSITORY_ID and
  (.head_repository.id | tostring) == env.GITHUB_REPOSITORY_ID and
  (.actor.id | tostring) == env.GITHUB_ACTOR_ID and
  (.workflow_id | tostring) == $workflow and
  .event == "workflow_dispatch" and .head_branch == "main" and
  .head_sha == env.GITHUB_SHA and
  .status == "completed" and .conclusion == "success"' > /dev/null
gh api "$api/artifacts/$ARTIFACT_ID" |
  jq -e --arg name "mainnet-$BUILD_RUN_ID-1" '
    (.id | tostring) == env.ARTIFACT_ID and .name == $name and
    .expired == false and (.workflow_run.id | tostring) == env.BUILD_RUN_ID and
    (.workflow_run.repository_id | tostring) == env.GITHUB_REPOSITORY_ID and
    (.workflow_run.head_repository_id | tostring) == env.GITHUB_REPOSITORY_ID and
    .workflow_run.head_branch == "main" and .workflow_run.head_sha == env.GITHUB_SHA' > /dev/null
# Check the current tip last; the second call runs immediately before SSH.
tip=$(gh api "repos/$GITHUB_REPOSITORY/git/ref/heads/main" --jq .object.sha)
[[ "$tip" == "$GITHUB_SHA" ]] || exit 1
