#!/usr/bin/env python3
"""Generate golden cases for company assign and split routes.

Run from the internal checkout:

  PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
    scripts/golden/internal_api_w2c2c.py tests/fixtures/rt/internal_api_w2c2c/golden
"""
from __future__ import annotations

import datetime as _dt
import json
import os
import shutil
import sys
import tempfile
from datetime import timedelta, timezone
from pathlib import Path

V1_ROOT = Path("/Users/user/dev/animaworks")
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

BASE = _dt.datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
CLOCK = {"now": BASE}
_real_datetime = _dt.datetime


class FrozenDateTime(_real_datetime):
    @classmethod
    def now(cls, tz=None):
        now = CLOCK["now"]
        return now.astimezone(tz) if tz is not None else now.replace(tzinfo=None)

    @classmethod
    def utcnow(cls):
        return CLOCK["now"].astimezone(timezone.utc).replace(tzinfo=None)


_dt.datetime = FrozenDateTime

SECRET = bytes(range(32))
AUTH_HEADER = "X-AnimaWorks-Internal-Auth"
AUTH = None
TEMP_ROOT: Path | None = None
RAW_CONFIG = {
    "locale": "ja",
    "credentials": {"anthropic": {"type": "api_key", "api_key": "seed-anthropic"}},
    "server": {"internal_api_auth": "enforce"},
    "animas": {
        "alice": {"company": "alpha"},
        "bob": {"company": "alpha"},
        "carol": {},
    },
}


def write_json(path: Path, value, indent=2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def build_config_text() -> str:
    from core.config.schemas import AnimaWorksConfig

    model = AnimaWorksConfig.model_validate(RAW_CONFIG)
    return json.dumps(model.model_dump(mode="json"), indent=2, ensure_ascii=False) + "\n"


def write_anima(data: Path, name: str, status: dict) -> None:
    anima_dir = data / "animas" / name
    anima_dir.mkdir(parents=True, exist_ok=True)
    write_json(anima_dir / "status.json", status)


def write_seed(data: Path, config_text: str) -> None:
    (data / "config.json").write_text(config_text, encoding="utf-8")
    write_json(
        data / "auth.json",
        {
            "auth_mode": "password",
            "trust_localhost": True,
            "owner": {
                "username": "owner",
                "display_name": "Owner",
                "bio": "",
                "password_hash": "$2b$12$seed-password-hash",
                "role": "owner",
                "created_at": "2026-01-02T03:04:05",
            },
            "users": [],
            "token_version": 1,
            "sessions": {},
            "secret_key": "seed-auth-secret",
        },
    )
    alpha = data / "companies" / "alpha"
    write_json(
        alpha / "company.json",
        {
            "name": "alpha",
            "display_name": "Alpha Works",
            "created_at": "2026-01-01T00:00:00+00:00",
        },
    )
    (alpha / "vision.md").write_text("Alpha Worksの理念。\n", encoding="utf-8")
    for child in ("knowledge", "skills", "shared", "credentials", "animas"):
        (alpha / child).mkdir(parents=True, exist_ok=True)

    write_anima(data, "alice", {"company": "alpha", "enabled": True})
    write_anima(data, "bob", {"company": "alpha", "enabled": True})
    write_anima(data, "carol", {"enabled": True})

    shared = data / "shared"
    (shared / "bundle" / "nested").mkdir(parents=True, exist_ok=True)
    (shared / "report.md").write_text("# Report\n", encoding="utf-8")
    (shared / "dataset.txt").write_text("dataset\n", encoding="utf-8")
    (shared / "target.txt").write_text("target\n", encoding="utf-8")
    (shared / "bundle" / "data.txt").write_text("bundle data\n", encoding="utf-8")
    (shared / "bundle" / "nested" / "note.txt").write_text("nested note\n", encoding="utf-8")
    os.symlink("target.txt", shared / "linked.txt")
    os.symlink("../../../animas/alice", alpha / "animas" / "alice")
    os.symlink("../../../animas/alice", alpha / "animas" / "bob")


def normalize_text(text: str, data: Path) -> str:
    replacements = [(str(data), "<DATA>"), (str(TEMP_ROOT), "<TEMP>")]
    for prefix, token in sorted(replacements, key=lambda pair: len(pair[0]), reverse=True):
        text = text.replace(prefix, token)
    return text


def normalize_value(value, data: Path):
    if isinstance(value, str):
        return normalize_text(value, data)
    if isinstance(value, list):
        return [normalize_value(item, data) for item in value]
    if isinstance(value, dict):
        return {key: normalize_value(item, data) for key, item in value.items()}
    return value


def expand_data(value, data: Path):
    if isinstance(value, str):
        return value.replace("<DATA>", str(data))
    if isinstance(value, list):
        return [expand_data(item, data) for item in value]
    if isinstance(value, dict):
        return {key: expand_data(item, data) for key, item in value.items()}
    return value


def snapshot_files(data: Path) -> dict[str, bytes]:
    files: dict[str, bytes] = {}
    for path in sorted(data.rglob("*"), key=lambda p: p.relative_to(data).as_posix()):
        if path.is_symlink() or not path.is_file():
            continue
        files[path.relative_to(data).as_posix()] = path.read_bytes()
    return files


def changed_files(before: dict[str, bytes], after: dict[str, bytes]) -> dict[str, str | None]:
    changed: dict[str, str | None] = {}
    for rel in sorted(after):
        if before.get(rel) != after[rel]:
            changed[rel] = after[rel].decode("utf-8")
    for rel in sorted(before):
        if rel not in after:
            changed[rel] = None
    return changed


def snapshot_tree(data: Path) -> list[dict[str, str]]:
    entries: list[dict[str, str]] = []
    for path in sorted(data.rglob("*"), key=lambda p: p.relative_to(data).as_posix()):
        rel = path.relative_to(data).as_posix()
        if path.is_symlink():
            entries.append(
                {
                    "path": rel,
                    "type": "symlink",
                    "target": normalize_text(os.readlink(path), data),
                }
            )
        elif path.is_dir():
            entries.append({"path": rel, "type": "dir"})
        else:
            entries.append({"path": rel, "type": "file"})
    return entries


def header_for(caller: str | None) -> dict[str, str]:
    if caller is None:
        return {}
    token = AUTH.operator_token() if caller == "operator" else AUTH.token_for_anima(caller)
    return {AUTH_HEADER: token}


def manifest_json(value) -> str:
    return json.dumps(value, indent=2, ensure_ascii=False) + "\n"


def main() -> None:
    global AUTH, TEMP_ROOT
    if len(sys.argv) != 2:
        raise SystemExit("usage: internal_api_w2c2c.py <fixture-dir>")
    root = Path(sys.argv[1]).resolve()
    if root.name != "golden" or root.parent.name != "internal_api_w2c2c":
        raise SystemExit("refusing: <fixture-dir> must be .../internal_api_w2c2c/golden")
    TEMP_ROOT = Path(tempfile.mkdtemp(prefix="anima-golden-w2c2c-")).resolve()
    try:
        seed_temp = TEMP_ROOT / "seed"
        seed_temp.mkdir(parents=True)
        config_text = build_config_text()
        write_seed(seed_temp, config_text)

        seed_symlinks = {
            path.relative_to(seed_temp).as_posix(): os.readlink(path)
            for path in sorted(seed_temp.rglob("*"), key=lambda p: p.relative_to(seed_temp).as_posix())
            if path.is_symlink()
        }
        seed_empty_dirs = sorted(
            path.relative_to(seed_temp).as_posix()
            for path in seed_temp.rglob("*")
            if path.is_dir() and not any(path.iterdir())
        )

        fixture_seed = root / "seed"
        if fixture_seed.exists():
            shutil.rmtree(fixture_seed)
        shutil.copytree(seed_temp, fixture_seed / "data", symlinks=True)
        fixture_data = fixture_seed / "data"
        for rel in seed_symlinks:
            (fixture_data / rel).unlink()
        for rel in reversed(seed_empty_dirs):
            (fixture_data / rel).rmdir()

        os.environ["ANIMAWORKS_DATA_DIR"] = str(seed_temp)
        os.environ.pop("ANIMAWORKS_PROCESS_ROLE", None)
        import core.config.io as config_io
        import server.routes.internal as internal_routes
        from fastapi import FastAPI
        from fastapi.testclient import TestClient
        from server.internal_auth import InternalAuth

        AUTH = InternalAuth(SECRET)
        app = FastAPI()
        app.state.internal_auth = AUTH
        app.include_router(internal_routes.create_internal_router(), prefix="/api")
        client = TestClient(app, raise_server_exceptions=False)

        def fresh_data(name: str) -> Path:
            data = TEMP_ROOT / f"case-{name}"
            if data.exists():
                shutil.rmtree(data)
            shutil.copytree(fixture_data, data)
            for rel in seed_empty_dirs:
                (data / rel).mkdir(parents=True, exist_ok=True)
            for rel, target in seed_symlinks.items():
                link = data / rel
                link.parent.mkdir(parents=True, exist_ok=True)
                os.symlink(target, link)
            return data

        cases: list[dict] = []

        def case(
            name: str,
            endpoint: str,
            *,
            caller: str | None = "operator",
            body=None,
            prelude_files: dict[str, str] | None = None,
            prelude_symlinks: dict[str, str] | None = None,
            prelude_dirs: list[str] | None = None,
        ) -> None:
            data = fresh_data(name)
            os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
            config_io.invalidate_cache()
            files = dict(prelude_files or {})
            for rel in sorted(prelude_dirs or []):
                (data / rel).mkdir(parents=True, exist_ok=True)
            for rel, content in files.items():
                target = data / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text(content, encoding="utf-8")
            for rel, target_text in (prelude_symlinks or {}).items():
                link = data / rel
                link.parent.mkdir(parents=True, exist_ok=True)
                if link.is_symlink() or link.is_file():
                    link.unlink()
                elif link.is_dir():
                    shutil.rmtree(link)
                os.symlink(target_text, link)

            CLOCK["now"] = BASE
            headers = header_for(caller)
            actual_body = expand_data(body, data) if body is not None else None
            body_text = (
                json.dumps(actual_body, ensure_ascii=False, separators=(",", ":"))
                if actual_body is not None
                else None
            )
            request_headers = dict(headers)
            if body_text is not None:
                request_headers["Content-Type"] = "application/json"
            before = snapshot_files(data)
            if body_text is None:
                response = client.post(endpoint, headers=request_headers)
            else:
                response = client.post(
                    endpoint,
                    headers=request_headers,
                    content=body_text.encode("utf-8"),
                )
            after = snapshot_files(data)
            cases.append(
                {
                    "name": name,
                    "method": "POST",
                    "path": endpoint,
                    "headers": request_headers,
                    "auth_mode": "enforce",
                    "body": normalize_text(body_text, data) if body_text is not None else None,
                    "prelude_files": {
                        rel: normalize_text(content, data) for rel, content in sorted(files.items())
                    },
                    "prelude_symlinks": {
                        rel: normalize_text(target, data)
                        for rel, target in sorted((prelude_symlinks or {}).items())
                    },
                    "prelude_dirs": sorted(prelude_dirs or []),
                    "status": response.status_code,
                    "raw_body": normalize_text(response.content.decode("utf-8"), data),
                    "tree": snapshot_tree(data),
                    "changed_files": {
                        rel: normalize_text(value, data) if value is not None else None
                        for rel, value in changed_files(before, after).items()
                    },
                }
            )

        assign = "/api/internal/company/assign"
        split = "/api/internal/company/split"

        # ---- assign ----
        case("assign_new", assign, body={"anima_names": ["carol"], "company_name": "alpha"})
        case(
            "assign_reassign",
            assign,
            body={"anima_names": ["carol"], "company_name": "alpha"},
            prelude_files={
                "animas/carol/status.json": '{"company": "beta", "enabled": true}\n',
                "companies/beta/company.json": manifest_json(
                    {
                        "name": "beta",
                        "display_name": "Beta Works",
                        "created_at": "2026-01-01T00:00:00+00:00",
                    }
                ),
            },
            prelude_dirs=["companies/beta/animas"],
            prelude_symlinks={"companies/beta/animas/carol": "../../../animas/carol"},
        )
        case("assign_already_assigned", assign, body={"anima_names": ["alice"], "company_name": "alpha"})
        case("assign_repair_wrong_link", assign, body={"anima_names": ["bob"], "company_name": "alpha"})
        case("assign_unassign", assign, body={"anima_names": ["alice"], "unassign": True})
        case("assign_already_unassigned", assign, body={"anima_names": ["carol"], "unassign": True})
        case(
            "assign_both",
            assign,
            body={"anima_names": ["carol"], "company_name": "alpha", "unassign": True},
        )
        case("assign_neither", assign, body={"anima_names": ["carol"]})
        case("assign_empty", assign, body={"anima_names": [], "company_name": "alpha"})
        case(
            "assign_duplicate_names",
            assign,
            body={"anima_names": ["carol", "carol"], "company_name": "alpha"},
        )
        case("assign_unknown_anima", assign, body={"anima_names": ["ghost"], "company_name": "alpha"})
        case("assign_unknown_company", assign, body={"anima_names": ["carol"], "company_name": "gamma"})
        case(
            "assign_invalid_company",
            assign,
            body={"anima_names": ["carol"], "company_name": "Bad Name"},
        )
        case(
            "assign_invalid_anima",
            assign,
            body={"anima_names": ["../bad"], "company_name": "alpha"},
        )
        case(
            "assign_anima_caller",
            assign,
            caller="alice",
            body={"anima_names": ["carol"], "company_name": "alpha"},
        )
        case("assign_body_missing", assign, body={"company_name": "alpha"})
        case(
            "assign_body_wrong_type",
            assign,
            body={"anima_names": "carol", "company_name": "alpha"},
        )

        # ---- split: JSON manifests ----
        create_manifest = {
            "companies": [
                {
                    "name": "beta",
                    "display_name": "Beta Works",
                    "members": ["alice", "carol"],
                    "adopt": [
                        {"path": "shared/report.md"},
                        {"path": "shared/dataset.txt", "dest": "shared", "symlink": False},
                        {"path": "shared/bundle", "dest": "skills", "symlink": True},
                    ],
                }
            ]
        }
        create_text = manifest_json(create_manifest)
        case(
            "split_dry_run",
            split,
            body={"manifest_path": "<DATA>/manifests/create.json", "execute": False},
            prelude_files={"manifests/create.json": create_text},
        )
        case(
            "split_execute",
            split,
            body={"manifest_path": "<DATA>/manifests/create.json", "execute": True},
            prelude_files={"manifests/create.json": create_text},
        )
        skip_manifest = {
            "companies": [
                {
                    "name": "alpha",
                    "display_name": "Alpha Works",
                    "members": ["alice"],
                    "adopt": [{"path": "shared/report.md", "dest": "knowledge"}],
                }
            ]
        }
        case(
            "split_skip_all",
            split,
            body={"manifest_path": "<DATA>/manifests/skip.json", "execute": True},
            prelude_files={
                "manifests/skip.json": manifest_json(skip_manifest),
                "companies/alpha/knowledge/report.md": "# Report\n",
            },
            prelude_symlinks={"shared/report.md": "../companies/alpha/knowledge/report.md"},
        )
        yaml_bool = (
            "companies:\n"
            "  - name: beta\n"
            "    display_name: YAML Beta\n"
            "    members: [carol]\n"
            "    adopt:\n"
            "      - path: shared/report.md\n"
            "        dest: knowledge\n"
            "        symlink: yes\n"
            "      - path: shared/dataset.txt\n"
            "        dest: shared\n"
            "        symlink: no\n"
        )
        case(
            "split_yaml_bools",
            split,
            body={"manifest_path": "<DATA>/manifests/bools.yaml", "execute": True},
            prelude_files={"manifests/bools.yaml": yaml_bool},
        )
        yaml_quoted = (
            "companies:\n"
            "  - name: beta\n"
            "    adopt:\n"
            "      - path: shared/report.md\n"
            '        symlink: "yes"\n'
        )
        case(
            "split_yaml_quoted_yes",
            split,
            body={"manifest_path": "<DATA>/manifests/quoted.yaml", "execute": False},
            prelude_files={"manifests/quoted.yaml": yaml_quoted},
        )

        # ---- split: manifest loading errors ----
        case(
            "split_manifest_missing_file",
            split,
            body={"manifest_path": "<DATA>/manifests/missing.json", "execute": False},
        )
        case(
            "split_manifest_invalid_json",
            split,
            body={"manifest_path": "<DATA>/manifests/broken.json", "execute": False},
            prelude_files={"manifests/broken.json": "{broken\n"},
        )
        case(
            "split_manifest_invalid_yaml",
            split,
            body={"manifest_path": "<DATA>/manifests/broken.yaml", "execute": False},
            prelude_files={
                "manifests/broken.yaml": "companies:\n  - name: beta\n    members: [alice\n"
            },
        )
        manifest_errors = [
            ("split_manifest_root_list", "root.json", []),
            ("split_manifest_companies_object", "companies.json", {"companies": {}}),
            ("split_manifest_entry_not_object", "entry.json", {"companies": ["beta"]}),
            ("split_manifest_invalid_name", "name.json", {"companies": [{"name": "Bad Name"}]}),
            (
                "split_manifest_duplicate_name",
                "duplicate.json",
                {"companies": [{"name": "beta"}, {"name": "beta"}]},
            ),
            (
                "split_manifest_display_not_string",
                "display.json",
                {"companies": [{"name": "beta", "display_name": 123}]},
            ),
            (
                "split_manifest_members_not_list",
                "members.json",
                {"companies": [{"name": "beta", "members": "alice"}]},
            ),
            (
                "split_manifest_member_not_string",
                "member.json",
                {"companies": [{"name": "beta", "members": [123]}]},
            ),
            (
                "split_manifest_adopt_not_list",
                "adopt.json",
                {"companies": [{"name": "beta", "adopt": {}}]},
            ),
            (
                "split_manifest_adopt_entry_not_object",
                "adopt_entry.json",
                {"companies": [{"name": "beta", "adopt": ["shared/report.md"]}]},
            ),
            (
                "split_manifest_adopt_missing_path",
                "adopt_path.json",
                {"companies": [{"name": "beta", "adopt": [{"dest": "knowledge"}]}]},
            ),
            (
                "split_manifest_dest_not_string",
                "dest.json",
                {
                    "companies": [
                        {
                            "name": "beta",
                            "adopt": [{"path": "shared/report.md", "dest": 123}],
                        }
                    ]
                },
            ),
            (
                "split_manifest_invalid_dest",
                "bad_dest.json",
                {
                    "companies": [
                        {
                            "name": "beta",
                            "adopt": [{"path": "shared/report.md", "dest": "bad"}],
                        }
                    ]
                },
            ),
            (
                "split_manifest_symlink_not_bool",
                "symlink.json",
                {
                    "companies": [
                        {
                            "name": "beta",
                            "adopt": [{"path": "shared/report.md", "symlink": "yes"}],
                        }
                    ]
                },
            ),
        ]
        for case_name, filename, value in manifest_errors:
            case(
                case_name,
                split,
                body={"manifest_path": f"<DATA>/manifests/{filename}", "execute": False},
                prelude_files={f"manifests/{filename}": manifest_json(value)},
            )

        # ---- split: runtime branches ----
        case(
            "split_unexpected_symlink",
            split,
            body={"manifest_path": "<DATA>/manifests/link.json", "execute": True},
            prelude_files={
                "manifests/link.json": manifest_json(
                    {
                        "companies": [
                            {
                                "name": "alpha",
                                "adopt": [{"path": "shared/linked.txt"}],
                            }
                        ]
                    }
                )
            },
        )
        case(
            "split_invalid_dangling_symlink",
            split,
            body={"manifest_path": "<DATA>/manifests/dangling.json", "execute": True},
            prelude_files={
                "manifests/dangling.json": manifest_json(
                    {
                        "companies": [
                            {
                                "name": "alpha",
                                "adopt": [{"path": "shared/dangling.txt"}],
                            }
                        ]
                    }
                )
            },
            prelude_symlinks={"shared/dangling.txt": "missing.txt"},
        )
        case(
            "split_adopt_destination_exists",
            split,
            body={"manifest_path": "<DATA>/manifests/exists.json", "execute": True},
            prelude_files={
                "manifests/exists.json": manifest_json(
                    {
                        "companies": [
                            {
                                "name": "alpha",
                                "adopt": [
                                    {
                                        "path": "shared/dataset.txt",
                                        "dest": "knowledge",
                                    }
                                ],
                            }
                        ]
                    }
                ),
                "companies/alpha/knowledge/dataset.txt": "existing\n",
            },
        )
        case(
            "split_adopt_missing_source",
            split,
            body={"manifest_path": "<DATA>/manifests/missing_src.json", "execute": True},
            prelude_files={
                "manifests/missing_src.json": manifest_json(
                    {
                        "companies": [
                            {
                                "name": "alpha",
                                "adopt": [{"path": "shared/missing.txt"}],
                            }
                        ]
                    }
                )
            },
        )
        case(
            "split_adopt_data_dir",
            split,
            body={"manifest_path": "<DATA>/manifests/data_dir.json", "execute": True},
            prelude_files={
                "manifests/data_dir.json": manifest_json(
                    {
                        "companies": [
                            {
                                "name": "alpha",
                                "adopt": [{"path": "."}],
                            }
                        ]
                    }
                )
            },
        )
        case(
            "split_mid_execute_failure",
            split,
            body={"manifest_path": "<DATA>/manifests/mid.json", "execute": True},
            prelude_files={
                "manifests/mid.json": manifest_json(
                    {
                        "companies": [
                            {
                                "name": "beta",
                                "display_name": "Beta Works",
                                "members": ["ghost"],
                            }
                        ]
                    }
                )
            },
        )

        # ---- split: body validation ----
        case("split_body_missing", split, body={"execute": False})
        case(
            "split_body_wrong_type",
            split,
            body={"manifest_path": 123, "execute": False},
        )

        client.close()
        write_json(
            root / "expected.json",
            {
                "seed_auth_secret_hex": SECRET.hex(),
                "seed_empty_dirs": seed_empty_dirs,
                "seed_symlinks": seed_symlinks,
                "cases": cases,
            },
        )
    finally:
        shutil.rmtree(TEMP_ROOT)


if __name__ == "__main__":
    main()
