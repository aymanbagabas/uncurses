"""Print the ucs-detect probe strings as `category<TAB>hex code points<TAB>width`.

Usage: python3 ucs_detect_probes.py PATH/TO/ucs-detect > probes.tsv
"""

import runpy
import sys
from pathlib import Path

root = Path(sys.argv[1]) / "ucs_detect"


def table(name, var):
    return runpy.run_path(str(root / f"table_{name}.py"))[var]


def emit(category, cps, width):
    if isinstance(cps, str):
        cps = [ord(c) for c in cps]
    elif isinstance(cps, int):
        cps = [cps]
    print(f"{category}\t{' '.join(f'{cp:X}' for cp in cps)}\t{width}")


singles = {
    "wide": ("wide", "WIDE_CHARACTERS", 2),
    "narrow": ("narrow", "NARROW_CHARACTERS", 1),
    "sri": ("sri", "STANDALONE_REGIONAL_INDICATORS", 2),
    "sfz": ("sfz", "STANDALONE_FITZPATRICK", 2),
    "ri": ("ri", "REGIONAL_INDICATOR_FLAGS", 2),
    "zwj": ("zwj", "EMOJI_ZWJ_SEQUENCES", 2),
    "vs15": ("vs15", "VS15_WIDE_TO_NARROW", 1),
    "vs16": ("vs16", "VS16_NARROW_TO_WIDE", 2),
}
for category, (name, var, width) in singles.items():
    for _, items in table(name, var):
        for item in items:
            emit(category, item, width)
            if category == "vs16":
                emit("vs16-base", item[0], 1)

for width, langs in table("lang", "LANG_GRAPHEMES"):
    for _, strings in langs:
        for s in strings:
            emit("lang", s, width)
