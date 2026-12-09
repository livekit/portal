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
IMPORT = re.compile(r"^\s*from (livekit\.portal(?:\.\w+)*) import \(?([^)\n]+)", re.MULTILINE)
PYTHON_BLOCK = re.compile(r"```python\n(.*?)```", re.DOTALL)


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


def _has(module: str) -> bool:
    return importlib.util.find_spec(module) is not None
