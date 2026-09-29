#!/usr/bin/env python3
"""Offline checks for the shared context, skills, links, and spec snapshots."""

import hashlib
import json
from pathlib import Path
import re
import sys
import tempfile
from urllib.parse import unquote, urlsplit


ROOT = Path(__file__).resolve().parents[1]


def prose(text):
    """Ignore fenced examples and math when inspecting links and headings."""
    text = re.sub(r"(?ms)^(`{3,}|~{3,})[^\n]*\n.*?^\1\s*$", "", text)
    return re.sub(r"\$\$.*?\$\$|\$[^\n$]*\$", "", text, flags=re.S)


def anchors(text):
    used = set()
    for heading in re.findall(r"(?m)^#{1,6}\s+(.+?)\s*#*\s*$", prose(text)):
        slug = re.sub(r"[^\w\- ]", "", heading.lower()).replace(" ", "-")
        candidate, suffix = slug, 0
        while candidate in used:
            suffix += 1
            candidate = f"{slug}-{suffix}"
        used.add(candidate)
    return used


def check(root):
    root = root.resolve()
    errors = []

    def require(ok, message):
        if not ok:
            errors.append(message)

    def linked(path, target):
        require(path.is_symlink(), f"{path.relative_to(root)}: restore the relative symlink")
        if path.is_symlink():
            require(not path.readlink().is_absolute(), f"{path}: symlink must be relative")
            require(path.resolve() == target.resolve() and path.exists(),
                    f"{path}: expected target {target.relative_to(root)}")

    entry = root / "AGENTS.md"
    require(entry.is_file(), "AGENTS.md: missing project map")
    if entry.is_file():
        require(entry.stat().st_size <= 6000 and len(entry.read_text().splitlines()) <= 100,
                "AGENTS.md: keep within 100 lines / 6000 bytes; move detail into docs")
    for name in ("CLAUDE.md", "GEMINI.md"):
        linked(root / name, entry)

    skill_root = root / ".agents/skills"
    skills = sorted(skill_root.glob("*/SKILL.md"))
    require(bool(skills), ".agents/skills: missing domain skills")
    for skill in skills:
        text = skill.read_text()
        # ponytail: two plain scalar fields; use a YAML parser if metadata grows.
        match = re.fullmatch(r"---\nname: ([a-z0-9]+(?:-[a-z0-9]+)*)\n"
                             r"description: ([^\n]+)\n---\n(.+)", text, re.S)
        require(match is not None, f"{skill}: use name and description as plain single-line fields")
        if match:
            name, description, body = match.groups()
            require(name == skill.parent.name and len(name) <= 64,
                    f"{skill}: name must match directory and fit 64 characters")
            require(0 < len(description.strip()) <= 1024 and ": " not in description
                    and " #" not in description and description[0].isalnum(),
                    f"{skill}: description must be a plain YAML scalar, 1–1024 characters")
            require(bool(body.strip()), f"{skill}: missing instructions")
        require(len(text.encode()) <= 8000 and len(text.splitlines()) <= 150,
                f"{skill}: move detail into a linked guide (limit 150 lines / 8000 bytes)")
    for harness in (".claude", ".gemini"):
        directory = root / harness / "skills"
        require({p.name for p in directory.glob("*")} == {p.parent.name for p in skills},
                f"{harness}/skills: aliases must match the canonical skills")
        for skill in skills:
            linked(directory / skill.parent.name, skill.parent)

    documents = [root / name for name in ("AGENTS.md", "README.md", "CONTRIBUTING.md", "API.md")]
    documents += sorted((root / "docs").rglob("*.md")) + skills
    for document in documents:
        require(document.is_file(), f"{document}: missing document")
        if not document.is_file():
            continue
        # ponytail: inline links with space-free targets; use a Markdown parser
        # if authored docs start using reference links or complex link syntax.
        for link in re.findall(r"\[[^\]\n]*\]\(([^\s)]+)\)", prose(document.read_text())):
            url = urlsplit(link)
            if url.scheme or url.netloc:
                continue
            target = (document.parent / unquote(url.path)).resolve() if url.path else document
            if not target.is_relative_to(root):
                errors.append(f"{document}: link leaves repository: {link}")
            elif not target.exists():
                errors.append(f"{document}: broken link: {link}")
            elif url.fragment and target.suffix == ".md":
                require(unquote(url.fragment) in anchors(target.read_text()),
                        f"{document}: missing heading: {link}")

    manifest = root / "docs/spec/sources.json"
    require(manifest.is_file(), "docs/spec/sources.json: missing snapshot provenance")
    if manifest.is_file():
        try:
            records = json.loads(manifest.read_text())
            require(bool(re.fullmatch(r"\d{4}-\d{2}-\d{2}", records["retrieved"])),
                    "sources.json: record the retrieval date")
            require(bool(records["files"]), "sources.json: no snapshots recorded")
            for record in records["files"]:
                path = manifest.parent / record["path"]
                if not path.resolve().is_relative_to(manifest.parent.resolve()) or not path.is_file():
                    errors.append(f"sources.json: missing or escaping snapshot {record['path']}")
                    continue
                require(record["source"].startswith("https://")
                        and re.fullmatch(r"[a-f0-9]{64}", record["source_sha256"]),
                        f"{path}: missing source URL or source checksum")
                require(hashlib.sha256(path.read_bytes()).hexdigest() == record["sha256"],
                        f"{path}: snapshot changed; review and update provenance deliberately")
        except (KeyError, TypeError, ValueError) as error:
            errors.append(f"sources.json: invalid provenance: {error}")
    return errors


def self_test():
    """A small fixture exercises the failures this CI gate promises to catch."""
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        for name in ("AGENTS.md", "README.md", "CONTRIBUTING.md", "API.md"):
            (root / name).write_text("# Context\n")
        for name in ("CLAUDE.md", "GEMINI.md"):
            (root / name).symlink_to("AGENTS.md")
        skill = root / ".agents/skills/example/SKILL.md"
        skill.parent.mkdir(parents=True)
        skill.write_text("---\nname: example\ndescription: Check an example.\n---\nBody.\n")
        for harness in (".claude", ".gemini"):
            alias = root / harness / "skills/example"
            alias.parent.mkdir(parents=True)
            alias.symlink_to("../../.agents/skills/example", target_is_directory=True)
        spec = root / "docs/spec/example.md"
        spec.parent.mkdir(parents=True)
        spec.write_text("# Example\n")
        digest = hashlib.sha256(spec.read_bytes()).hexdigest()
        (spec.parent / "sources.json").write_text(json.dumps({
            "retrieved": "2026-09-29", "files": [{"path": "example.md",
                "source": "https://example.org/spec", "source_sha256": digest, "sha256": digest}]}))
        assert check(root) == [], check(root)
        (root / "README.md").write_text("[ok](docs/spec/example.md#example)\n"
                                       "[bad](missing.md)\n[bad](AGENTS.md#absent)\n"
                                       "$$[e]([x]G-P)$$\n"
                                       "```md\n[example](ignored.md)\n```\n")
        failures = check(root)
        assert len(failures) == 2 and any("missing heading" in x for x in failures), failures
        (root / "AGENTS.md").write_text("x\n" * 101)
        (root / "CLAUDE.md").unlink()
        (root / "CLAUDE.md").write_text("AGENTS.md\n")
        skill.write_text(skill.read_text().replace("name: example", "name: wrong"))
        spec.write_text("# Changed\n")
        failures = check(root)
        for expected in ("100 lines", "relative symlink", "name must match", "snapshot changed"):
            assert any(expected in x for x in failures), (expected, failures)
        (root / ".gemini/skills/example").unlink()
        (root / ".gemini/skills/example").symlink_to("../../missing")
        assert any("expected target" in x for x in check(root))
    print("Context checker self-test passed")


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        self_test()
    elif sys.argv[1:]:
        sys.exit("usage: check-agent-context.py [--self-test]")
    else:
        failures = check(ROOT)
        if failures:
            sys.exit("\n".join(failures))
        entry = (ROOT / "AGENTS.md").read_text()
        print(f"Context OK: {len(entry.splitlines())} lines, {len(entry.encode())} bytes; "
              "skills, symlinks, local links, and snapshot checksums verified")
