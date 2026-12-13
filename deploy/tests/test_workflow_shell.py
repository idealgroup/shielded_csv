"""The deploy workflows' steps are scripts bash can parse."""
import re
import subprocess
import unittest

from deploy_test_support import ROOT


def run_blocks(workflow):
    """Each `run: |` block of `workflow` as (line number, script)."""
    lines = workflow.read_text().split('\n')
    index = 0
    while index < len(lines):
        line = lines[index]
        index += 1
        if line.strip() != 'run: |':
            continue
        start, indent = index, len(line) - len(line.lstrip())
        while index < len(lines) and (not lines[index].strip()
                                      or len(lines[index]) - len(lines[index].lstrip()) > indent):
            index += 1
        yield start, re.sub(r'\$\{\{.*?\}\}', 'X', '\n'.join(lines[start:index]))


class WorkflowShell(unittest.TestCase):
    def test_every_step_parses(self):
        # A step that runs its script on the host as one quoted ssh argument
        # ends it at the first apostrophe, a comment's included: what follows
        # would run on the runner, and the quote left open is refused here.
        for workflow in sorted((ROOT / '.github/workflows').glob('deploy*.yml')):
            for line, script in run_blocks(workflow):
                result = subprocess.run(['bash', '-n'], input=script, text=True, capture_output=True)
                self.assertEqual(result.returncode, 0, f'{workflow.name}:{line}: {result.stderr}')


if __name__ == '__main__':
    unittest.main()
