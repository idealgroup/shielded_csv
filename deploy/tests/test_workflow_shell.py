"""The deploy workflows' steps are scripts bash can parse."""
import re
import subprocess
import textwrap
import unittest

from deploy_test_support import ROOT

# A here-document with a quoted delimiter fed to bash (`bash -s … <<'REMOTE'`):
# a script run elsewhere, which `bash -n` of the step reads as text only.
BASH_HEREDOC = re.compile(r"\bbash\b.*<<-?\s*'(\w+)'")


def run_blocks(workflow):
    """Each `run: |` block of `workflow` as (line number, script), as the
    runner sees it: without the YAML's indentation, so a here-document's
    delimiter is found where bash looks for it."""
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
        script = textwrap.dedent('\n'.join(lines[start:index]))
        yield start, re.sub(r'\$\{\{.*?\}\}', 'X', script)


def bash_heredocs(script):
    """Each body of a here-document `script` feeds to bash, as (line offset,
    body). A delimiter never found is an error: bash would read the rest of
    the step as the body."""
    lines = script.split('\n')
    for index, line in enumerate(lines):
        match = BASH_HEREDOC.search(line)
        if not match:
            continue
        delimiter = match.group(1)
        try:
            end = lines.index(delimiter, index + 1)
        except ValueError:
            raise AssertionError(f'line {index}: here-document {delimiter} is never closed') from None
        yield index + 1, '\n'.join(lines[index + 1:end])


def parse(script):
    """bash -n's verdict on `script`: its error output, empty when it parses.
    A warning (a here-document closed by the end of the script) counts."""
    result = subprocess.run(['bash', '-n'], input=script, text=True, capture_output=True)
    return result.stderr or ('' if result.returncode == 0 else f'exit {result.returncode}')


class WorkflowShell(unittest.TestCase):
    def test_every_step_parses(self):
        # A step that runs its script on the host as one quoted ssh argument
        # ends it at the first apostrophe, a comment's included: what follows
        # would run on the runner, and the quote left open is refused here.
        # A script sent to the host as a here-document is parsed on its own.
        directory = ROOT / '.github/workflows'
        workflows = sorted(directory.glob('deploy*.yml'))
        self.assertTrue(workflows)
        workflows.extend([directory / 'build-mainnet.yml', directory / 'mainnet-build-fit.yml'])
        heredocs = 0
        for workflow in workflows:
            for line, script in run_blocks(workflow):
                self.assertEqual(parse(script), '', f'{workflow.name}:{line}')
                for offset, body in bash_heredocs(script):
                    heredocs += 1
                    self.assertEqual(parse(body), '', f'{workflow.name}:{line + offset}')
        self.assertGreater(heredocs, 0)

    def test_an_error_after_a_heredoc_is_found(self):
        script = textwrap.dedent('''\
            ssh host bash -s <<'REMOTE'
            if true; then
              echo remote
            fi
            REMOTE
            if true; then
              echo runner
            ''')
        self.assertNotEqual(parse(script), '')

    def test_an_error_in_a_heredoc_is_found(self):
        script = "ssh host bash -s <<'REMOTE'\nif true; then\nREMOTE\necho done\n"
        self.assertEqual(parse(script), '')
        (_, body), = bash_heredocs(script)
        self.assertNotEqual(parse(body), '')


if __name__ == '__main__':
    unittest.main()
