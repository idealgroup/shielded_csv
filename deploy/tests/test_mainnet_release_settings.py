import copy
import runpy
import unittest
from pathlib import Path
from unittest.mock import patch


CHECK = Path(__file__).resolve().parents[1] / "mainnet" / "check-release-settings.py"
VERIFY = runpy.run_path(str(CHECK))["verify"]
REPO = "repos/idealgroup/archive_shielded_csv"
VARIABLE = f"{REPO}/actions/variables/MAINNET_OPERATOR_ID"
ENVIRONMENT = f"{REPO}/environments/bitcoin-mainnet"
BRANCHES = f"{ENVIRONMENT}/deployment-branch-policies"
RESPONSES = {
    REPO: {"id": 1179041667, "private": True, "fork": False, "full_name": REPO[6:]},
    "user": {"id": 42},
    VARIABLE: {"value": "42"},
    ENVIRONMENT: {"deployment_branch_policy": {"custom_branch_policies": True,
                                               "protected_branches": False}},
    BRANCHES: {"total_count": 1, "branch_policies": [{"type": "branch", "name": "main"}]},
}


class ReleaseSettings(unittest.TestCase):
    def check(self, responses):
        with patch.dict(VERIFY.__globals__, {"get": responses.__getitem__}):
            VERIFY(REPO[6:])

    def test_private_team_branch_only_environment(self):
        self.check(RESPONSES)

    def test_refuse_wrong_repository_operator_or_environment(self):
        for endpoint, change in (
            (REPO, {"id": 9}), (REPO, {"private": False}), (REPO, {"fork": True}),
            (VARIABLE, {"value": ""}), (VARIABLE, {"value": "401"}),
            (ENVIRONMENT, {"deployment_branch_policy": None}),
            (BRANCHES, {"total_count": 2}),
            (BRANCHES, {"branch_policies": [{"type": "tag", "name": "main"}]}),
        ):
            with self.subTest(endpoint=endpoint, change=change), self.assertRaises(ValueError):
                responses = copy.deepcopy(RESPONSES)
                responses[endpoint].update(change)
                self.check(responses)

        del_var = RESPONSES.copy()
        del del_var[VARIABLE]
        with self.assertRaises(KeyError):
            self.check(del_var)
