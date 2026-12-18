#!/usr/bin/env python3
"""Verify the private release repository, solo operator and deployment branch policy."""

import argparse
import json
import subprocess
import sys


def get(path):
    return json.loads(subprocess.check_output(["gh", "api", "--method", "GET", path]))


def require(condition, message):
    if not condition:
        raise ValueError(message)


def verify(repository):
    repo = get(f"repos/{repository}")
    require(repo["id"] == 1179041667 and repo["private"] is True and repo["fork"] is False,
            "expected the original private launch repository")
    base = f"repos/{repo['full_name']}"
    operator = get("user")["id"]
    configured = get(f"{base}/actions/variables/MAINNET_OPERATOR_ID")["value"]
    require(type(operator) is int and operator > 0 and str(operator) == configured,
            "the authenticated operator must match MAINNET_OPERATOR_ID")

    environment = f"{base}/environments/bitcoin-mainnet"
    rules = get(environment)["deployment_branch_policy"]
    require(rules and rules["custom_branch_policies"] is True and rules["protected_branches"] is False,
            "bitcoin-mainnet requires selected deployment branches")
    branches = get(f"{environment}/deployment-branch-policies")
    policies = branches["branch_policies"]
    require(branches["total_count"] == len(policies) == 1 and
            policies[0]["type"] == "branch" and policies[0]["name"] == "main",
            "bitcoin-mainnet must select only the main branch")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repository", help="current OWNER/REPO of the original repository")
    try:
        verify(parser.parse_args().repository)
    except (KeyError, TypeError, ValueError, OSError, subprocess.CalledProcessError) as exc:
        sys.exit(f"Release settings check failed: {exc}")
    print("Confirmed the original private repository, dispatch operator and main-only deployment policy.")
