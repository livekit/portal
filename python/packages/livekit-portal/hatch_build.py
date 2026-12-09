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

import sys

from hatchling.builders.hooks.plugin.interface import BuildHookInterface
from packaging.tags import sys_tags


class CustomBuildHook(BuildHookInterface):
    PLUGIN_NAME = "custom"

    def initialize(self, version, build_data):
        if self.target_name != "wheel":
            return
        # The cdylib is loaded with ctypes, not built against Python: one wheel
        # per platform serves every Python 3. The platform is the one
        # hatchling's `infer_tag` picks: plain linux_*, which CI retags.
        tag = next(t for t in sys_tags() if "manylinux" not in t.platform and "musllinux" not in t.platform)
        platform = tag.platform
        if sys.platform == "darwin":
            from hatchling.builders.macos import process_macos_plat_tag

            platform = process_macos_plat_tag(platform, compat=self.build_config.macos_max_compat)
        build_data["pure_python"] = False
        build_data["tag"] = f"py3-none-{platform}"
