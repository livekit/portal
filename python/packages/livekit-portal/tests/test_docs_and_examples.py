# Copyright 2026 LiveKit, Inc.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

from __future__ import annotations

import ast
import importlib
import importlib.util
import pathlib
import py_compile
import re


REPO = pathlib.Path(__file__).resolve().parents[4]
EXAMPLES = sorted(
    p
    for p in (REPO / "examples" / "python").rglob("*.py")
    if not {".venv", "site-packages"} & set(p.parts)
)
DOCS = sorted(REPO.glob("docs/**/*.md")) + [REPO / "README.md"]
MARKDOWN = sorted(
    p for p in REPO.rglob("*.md") if not {".venv", "node_modules", "target", ".pytest_cache"} & set(p.parts)
)
SOURCES = [
    p
    for root, suffix in [("livekit-portal", "rs"), ("livekit-portal-core", "rs"), ("python/packages", "py")]
    for p in (REPO / root).rglob(f"*.{suffix}")
    if not {".venv", "tests", "target"} & set(p.relative_to(REPO).parts)
]
IMPORT = re.compile(r"^\s*from (livekit\.portal(?:\.\w+)*) import \(?([^)\n]+)", re.MULTILINE)
PYTHON_BLOCK = re.compile(r"```python\n(.*?)```", re.DOTALL)
YAML_BLOCK = re.compile(r"```yaml\n(.*?)```", re.DOTALL)
FENCE = re.compile(r"^```.*?^```", re.DOTALL | re.MULTILINE)
LINK = re.compile(r"\]\(([^)\s]+)\)|href=\"([^\"]+)\"")
LOG_TAG = re.compile(r"log::\w+!\(\s*\"\[([a-z][a-z-]*)\]")


def test_every_example_compiles(tmp_path):
    assert EXAMPLES
    failed = []
    for path in EXAMPLES:
        try:
            py_compile.compile(str(path), cfile=str(tmp_path / "out.pyc"), doraise=True)
        except py_compile.PyCompileError as e:
            failed.append(f"{path.relative_to(REPO)}: {e.msg}")
    assert failed == []


def test_docs_import_real_names():
    imports = {
        (doc.relative_to(REPO), module, name.strip().split(" as ")[0].strip())
        for doc in DOCS
        for block in PYTHON_BLOCK.findall(doc.read_text())
        for module, names in IMPORT.findall(block)
        for name in names.split(",")
        if name.strip().split(" as ")[0].strip().isidentifier()
    }
    assert DOCS and imports
    missing = [
        f"{doc}: {module}.{name}"
        for doc, module, name in sorted(imports)
        # `RrdSink` needs the optional rerun-sdk.
        if not (module == "livekit.portal.recording" and name == "RrdSink" and not _has("rerun"))
        and not hasattr(importlib.import_module(module), name)
    ]
    assert missing == []


def test_examples_import_real_names():
    """Names from `livekit.portal`, and from the example's own `_common.py`."""

    def defined(path: pathlib.Path) -> set:
        tree = ast.parse(path.read_text())
        names = set()
        for node in tree.body:
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                names.add(node.name)
            elif isinstance(node, ast.Assign):
                names.update(t.id for t in node.targets if isinstance(t, ast.Name))
            elif isinstance(node, (ast.Import, ast.ImportFrom)):
                names.update((a.asname or a.name).split(".")[0] for a in node.names)
        return names

    missing = []
    for path in EXAMPLES:
        for node in ast.walk(ast.parse(path.read_text())):
            if not isinstance(node, ast.ImportFrom) or node.module is None:
                continue
            names = [a.name for a in node.names]
            if node.module == "_common":
                missing += [f"{path.relative_to(REPO)}: _common.{n}" for n in names if n not in defined(path.parent / "_common.py")]
            elif node.module.startswith("livekit.portal"):
                module = importlib.import_module(node.module)
                missing += [f"{path.relative_to(REPO)}: {node.module}.{n}" for n in names if not hasattr(module, n)]
    assert missing == []


def test_doc_schemas_parse():
    from livekit.portal import RobotSchema

    blocks = [
        (doc.relative_to(REPO), block)
        for doc in MARKDOWN
        for block in YAML_BLOCK.findall(doc.read_text())
        if re.search(r"^version: 2$", block, re.MULTILINE)
    ]
    assert blocks
    failed = []
    for doc, block in blocks:
        try:
            RobotSchema.parse(block)
        except Exception as e:  # noqa: BLE001 - report every failing block
            failed.append(f"{doc}: {e}")
    assert failed == []


def test_troubleshooting_lists_every_log_tag():
    """Each `### tag` under Warning tags is logged somewhere, and every tag the
    Rust crates log is listed."""
    page = (REPO / "docs" / "06-troubleshooting.md").read_text()
    section = page.split("## Warning tags", 1)[1].split("\n## ", 1)[0]
    listed = {
        tag.strip()
        for heading in re.findall(r"^### (.+)$", section, re.MULTILINE)
        if heading != "Untagged"
        for tag in heading.split(",")
    }
    sources = "\n".join(p.read_text() for p in SOURCES)
    logged = set(LOG_TAG.findall(sources))
    assert listed and sorted(t for t in listed if f"[{t}]" not in sources) == []
    assert sorted(logged - listed) == []


def test_relative_links_resolve():
    broken = []
    for doc in MARKDOWN:
        text = FENCE.sub("", doc.read_text())
        for match in LINK.finditer(text):
            target = match.group(1) or match.group(2)
            if re.match(r"[a-z]+:", target):
                continue
            path, _, anchor = target.partition("#")
            resolved = (REPO / path.lstrip("/")) if path.startswith("/") else (doc.parent / path if path else doc)
            if not resolved.exists():
                broken.append(f"{doc.relative_to(REPO)}: {target}")
            elif anchor and resolved.suffix == ".md" and anchor not in _anchors(resolved):
                broken.append(f"{doc.relative_to(REPO)}: {target}")
    assert broken == []


def _anchors(doc: pathlib.Path) -> set:
    """GitHub's heading ids: lowercase, punctuation dropped, spaces to `-`,
    a repeat suffixed `-1`, `-2`."""
    seen: dict = {}
    for heading in re.findall(r"^#+ (.+)$", FENCE.sub("", doc.read_text()), re.MULTILINE):
        slug = re.sub(r"[^\w\- ]", "", heading.strip().lower()).replace(" ", "-")
        count = seen.get(slug, 0)
        seen[slug] = count + 1
        if count:
            seen[f"{slug}-{count}"] = 1
    return set(seen)


def _has(module: str) -> bool:
    return importlib.util.find_spec(module) is not None
