#!/usr/bin/env python3
"""Generate v1 golden outputs for the shared `SkillIndex` and active catalog.

Usage:
    ANIMAWORKS_V1_DIR=/Users/user/dev/animaworks \
    /Users/user/dev/animaworks/.venv/bin/python scripts/golden/skill_index.py \
        tests/fixtures/rt/skill_index

The script builds a synthetic DATA tree in `<out-dir>/work` from the embedded
spec, runs v1 `SkillIndex` and the prompt-side active-skill catalog against it,
and writes `spec.json`, `index.json`, and `catalog.txt` into `<out-dir>`.
Every absolute path under the work root is normalized to `<ROOT>`.
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path

V1_DIR = Path(os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks"))


def skill(name: str, description: str, body: str, extra: str = "") -> str:
    return f"---\nname: {name}\ndescription: {description}\n{extra}---\n{body}\n"


SAME_TOOL = skill("same-tool", "Identical copy in two roots", "Same external body.")
DIFF_A = skill("diff-tool", "First differing copy", "Diff body from ext_a.")
DIFF_B = skill("diff-tool", "Second differing copy", "Diff body from ext_b.")

SPEC = {
    "files": [
        {
            "path": "animas/hana/status.json",
            "content": json.dumps({"company": "Acme"}),
        },
        {
            "path": "animas/hana/skills/Case-Tool.md",
            "content": skill("Case_Tool", "Native normalized collision", "Native case body."),
        },
        {
            "path": "animas/hana/skills/archived-skill.md",
            "content": skill(
                "archived-skill",
                "Hidden by curator lifecycle",
                "Archived body.",
                "lifecycle_state: archived\n",
            ),
        },
        {
            "path": "animas/hana/skills/inferred.md",
            "content": "# Inferred skill\n\nBody without frontmatter.\n",
        },
        {
            "path": "animas/hana/skills/native-personal/SKILL.md",
            "content": skill(
                "native-personal",
                "Personal skill body",
                "Personal body for active context.",
            ),
        },
        {
            "path": "animas/hana/procedures/incident-runbook.md",
            "content": skill(
                "incident-runbook",
                "Procedure description",
                "Procedure body for active context.",
            ),
        },
        {
            "path": "common_skills/common-tool/SKILL.md",
            "content": skill(
                "common-tool",
                "Common skill body",
                "Common body for active context.",
            ),
        },
        {
            "path": "common_skills/team/nested-tool/SKILL.md",
            "content": skill(
                "nested-tool",
                "Nested common skill",
                "Nested common body.",
            ),
        },
        {
            "path": "companies/Acme/skills/company-tool/SKILL.md",
            "content": skill(
                "company-tool",
                "Company skill body",
                "Company body for active context.",
            ),
        },
        {
            "path": "ext_a/CASE_TOOL/SKILL.md",
            "content": skill(
                "case_tool",
                "External normalized collision",
                "External case body, shadowed by native.",
            ),
        },
        {
            "path": "ext_a/same-tool/SKILL.md",
            "content": SAME_TOOL,
        },
        {
            "path": "ext_b/same-tool/SKILL.md",
            "content": SAME_TOOL,
        },
        {
            "path": "ext_a/diff-tool/SKILL.md",
            "content": DIFF_A,
        },
        {
            "path": "ext_b/diff-tool/SKILL.md",
            "content": DIFF_B,
        },
        {
            "path": "ext_a/Alpha_Tool/SKILL.md",
            "content": skill(
                "Alpha_Tool",
                "Alpha from ext_a",
                "Alpha ext_a body.",
            ),
        },
        {
            "path": "ext_b/alpha-tool/SKILL.md",
            "content": skill(
                "alpha-tool",
                "Alpha from ext_b",
                "Alpha ext_b body.",
            ),
        },
        {
            "path": "ext_a/pointer-tool/SKILL.md",
            "content": skill(
                "pointer-tool",
                "Pointer candidate from ext_a",
                "Pointer tool body should not be injected.",
                "skill_policy:\n  use_mode: candidate_hint\n",
            ),
        },
        {
            "path": "ext_a/invalid-tool/SKILL.md",
            "content": skill(
                "invalid-tool",
                "Invalid trust enum should be skipped",
                "Invalid body.",
                "trust_level: bogus\n",
            ),
        },
        {
            "path": "ext_a/not-a-skill/README.md",
            "content": "no SKILL.md here\n",
        },
        {
            "path": "ext_b/only-ext-b/SKILL.md",
            "content": skill(
                "only-ext-b",
                "Only in ext_b",
                "Only ext_b body.",
            ),
        },
        {
            "path": "ext_b/denied-skill/SKILL.md",
            "content": skill(
                "denied-skill",
                "Denied origin skill",
                "Denied body.",
            ),
        },
        {
            "path": "ext_c/only-ext-c/SKILL.md",
            "content": skill(
                "only-ext-c",
                "Only in lowest priority root",
                "Lowest priority root body.",
            ),
        },
        {
            "path": "ext_c/.hidden-skill/SKILL.md",
            "content": skill(
                "hidden-skill",
                "Hidden child directory",
                "Hidden body.",
            ),
        },
        {
            "path": "ext_disabled/disabled-tool/SKILL.md",
            "content": skill(
                "disabled-tool",
                "Disabled root skill",
                "Disabled body.",
            ),
        },
        {
            "path": "targets/linked-skill/SKILL.md",
            "content": skill(
                "linked-skill",
                "Symlinked external directory",
                "Linked skill body.",
            ),
        },
    ],
    "symlinks": [
        {"path": "ext_c/linked-skill", "target": "../targets/linked-skill"},
    ],
    "external_roots": [
        {"path": "ext_a", "engine": "claude", "enabled": True, "trust_level": "trusted"},
        {"path": "ext_b", "engine": "codex", "enabled": True, "trust_level": "trusted"},
        {"path": "ext_c", "engine": "grok", "enabled": True, "trust_level": "community"},
        {"path": "ext_disabled", "engine": "agents", "enabled": False, "trust_level": "trusted"},
    ],
    "permissions": {
        "file_roots_denied": ["ext_b/denied-skill"],
    },
    "active_refs": [
        "skills/native-personal/SKILL.md",
        "common_skills/common-tool/SKILL.md",
        "companies/Acme/skills/company-tool/SKILL.md",
        "external/claude/same-tool/SKILL.md",
        "external/grok/only-ext-c/SKILL.md",
        "external/claude/pointer-tool/SKILL.md",
        "external/grok/linked-skill/SKILL.md",
        "inferred",
        "incident-runbook",
    ],
    "resolve_refs": [
        "Case_Tool",
        "Case-Tool",
        "skills/Case-Tool.md",
        "skills/inferred.md",
        "inferred",
        "common_skills/common-tool/SKILL.md",
        "common_skills/team/nested-tool/SKILL.md",
        "companies/Acme/skills/company-tool/SKILL.md",
        "companies/Other/skills/company-tool/SKILL.md",
        "external/claude/same-tool/SKILL.md",
        "external/codex/same-tool/SKILL.md",
        "external/grok/only-ext-c/SKILL.md",
        "external/grok/linked-skill/SKILL.md",
        "external/claude/Alpha_Tool/SKILL.md",
        "external/claude/alpha-tool/SKILL.md",
        "external/codex/denied-skill/SKILL.md",
        "denied-skill",
        "nested-tool",
        "incident-runbook",
        "archived-skill",
        "../skills/native-personal/SKILL.md",
        "skills/missing/SKILL.md",
        "external/claude/.hidden-skill/SKILL.md",
        "disabled-tool",
    ],
}


def build_tree(spec: dict, root: Path) -> None:
    root.mkdir(parents=True, exist_ok=True)
    for item in spec["files"]:
        target = root / item["path"]
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(item["content"], encoding="utf-8")
    for link in spec["symlinks"]:
        target = root / link["path"]
        target.parent.mkdir(parents=True, exist_ok=True)
        if target.exists() or target.is_symlink():
            target.unlink()
        target.symlink_to(link["target"])
    config = {
        "version": 1,
        "locale": "ja",
        "system": {"mode": "server", "log_level": "INFO", "timezone": "Asia/Tokyo"},
        "credentials": {"anthropic": {"api_key": "", "base_url": None}},
        "anima_defaults": {"model": "claude-sonnet-4-6", "max_tokens": 1024, "credential": "anthropic"},
        "animas": {"hana": {}},
        "skills": {
            "external_roots": [
                {
                    **entry,
                    "path": str(root / entry["path"]),
                }
                for entry in spec["external_roots"]
            ]
        },
    }
    (root / "config.json").write_text(
        json.dumps(config, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    permissions = {
        "file_roots_denied": [
            str(root / denied) for denied in spec["permissions"]["file_roots_denied"]
        ]
    }
    anima_dir = root / "animas" / "hana"
    anima_dir.mkdir(parents=True, exist_ok=True)
    (anima_dir / "permissions.json").write_text(
        json.dumps(permissions, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    state_dir = anima_dir / "state"
    state_dir.mkdir(parents=True, exist_ok=True)
    active_state = {
        "version": 1,
        "threads": {
            "default": {
                "refs": list(spec["active_refs"]),
                "updated_at": "2026-01-01T00:00:00+09:00",
            }
        },
    }
    (state_dir / "active_skills.json").write_text(
        json.dumps(active_state, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )


def normalize(value: str, root: Path) -> str:
    text = str(value)
    for candidate in {root.resolve(), root}:
        text = text.replace(str(candidate), "<ROOT>")
    return text


def kind_of(meta) -> str:
    if meta.is_external:
        return "external"
    if meta.is_procedure:
        return "procedure"
    if meta.is_common:
        return "common"
    return "personal"


def engine_of(meta) -> str:
    source = getattr(meta, "source", None)
    engine = getattr(source, "engine", None) if source else None
    return engine or ""


def main() -> None:
    if len(sys.argv) < 2:
        raise SystemExit("usage: skill_index.py <out-dir>")
    out_dir = Path(sys.argv[1]).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    spec_path = out_dir / "spec.json"
    spec_path.write_text(json.dumps(SPEC, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    work = out_dir / "work"
    build_tree(SPEC, work)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(work)
    if str(V1_DIR) not in sys.path:
        sys.path.insert(0, str(V1_DIR))

    from core.config.models import load_config
    from core.skills.activation import _pointer_for_meta, build_active_skill_context
    from core.skills.index import SkillIndex

    anima_dir = work / "animas" / "hana"
    common_dir = work / "common_skills"
    roots = list(load_config().skills.external_roots)
    index = SkillIndex(
        anima_dir / "skills",
        common_dir,
        anima_dir / "procedures",
        anima_dir=anima_dir,
        external_roots=roots,
    )

    def entry_info(meta) -> dict:
        return {
            "name": meta.name,
            "kind": kind_of(meta),
            "engine": engine_of(meta),
            "pointer": normalize(_pointer_for_meta(anima_dir, common_dir, meta), work),
            "path": normalize(meta.path, work),
        }

    all_skills = [entry_info(meta) for meta in index.all_skills]
    shadowed = [
        {
            "dropped_name": item.dropped.name,
            "dropped_path": normalize(item.dropped.path, work),
            "dropped_engine": engine_of(item.dropped),
            "kept_name": item.kept.name,
            "kept_path": normalize(item.kept.path, work),
            "kept_engine": engine_of(item.kept),
            "reason": item.reason,
        }
        for item in index.shadowed
    ]
    excluded = sorted(
        ((normalize(origin, work), reason) for origin, reason in index.excluded.items()),
        key=lambda pair: pair[0],
    )
    resolved = []
    for ref in SPEC["resolve_refs"]:
        meta = index.resolve_skill_reference(ref)
        resolved.append({"ref": ref, "result": entry_info(meta) if meta is not None else None})

    golden = {
        "all_skills": all_skills,
        "shadowed": shadowed,
        "excluded": excluded,
        "resolve": resolved,
    }
    (out_dir / "index.json").write_text(
        json.dumps(golden, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )

    catalog = build_active_skill_context(anima_dir, record_usage=False).render()
    (out_dir / "catalog.txt").write_text(normalize(catalog, work) + "\n", encoding="utf-8")
    print(
        f"wrote {len(all_skills)} skills, {len(shadowed)} shadowed, "
        f"{len(resolved)} resolve results, and catalog.txt"
    )


if __name__ == "__main__":
    main()
