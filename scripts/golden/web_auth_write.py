#!/usr/bin/env python3
"""Generate normalized v1 HTTP golden responses for the W4b auth write routes.

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/web_auth_write.py tests/fixtures/rt/web_auth_write

Every case starts from a fresh copy of the committed seed auth/config, applies
an optional small prepare step (owner hash, synthetic sessions, or an extra
owner-role user), freezes both the Python datetime clock and time.time, and
sends one request through the same ProxyHeadersMiddleware setup as web_auth.py.
The raw response body, status, normalized Set-Cookie header, Location, raw
normalized auth.json text, and any created user profiles are recorded.
"""
from __future__ import annotations

import atexit
import base64
import copy
import datetime as datetime_module
import hashlib
import json
import os
import re
import shutil
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
SEED = ROOT / "tests" / "fixtures" / "rt" / "web_auth_write" / "seed"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: web_auth_write.py <out-dir>")
OUT = Path(sys.argv[1])
if OUT.name != "web_auth_write":
    raise SystemExit(f"output directory must be named 'web_auth_write': {OUT}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORK = Path(tempfile.mkdtemp(prefix="animaworks-web-auth-write-golden-")).resolve()
atexit.register(lambda: shutil.rmtree(WORK, ignore_errors=True))

REAL_DATETIME = datetime_module.datetime

BASE_CLOCK = {
    "local": "2026-12-20T12:00:00.123456",
    "utc": "2026-12-20T12:00:00.123456Z",
}
EXPIRED_CLOCK = {
    "local": "2027-04-01T12:00:00.123456",
    "utc": "2027-04-01T12:00:00.123456Z",
}
CURRENT_EPOCH = 0.0


class FrozenDatetime(REAL_DATETIME):
    _local = None
    _utc = None

    @classmethod
    def now(cls, tz=None):
        if tz is None:
            return cls._local
        return cls._utc.astimezone(tz)


def set_clock(clock: dict[str, str]) -> None:
    global CURRENT_EPOCH
    local = REAL_DATETIME.fromisoformat(clock["local"])
    utc = REAL_DATETIME.fromisoformat(clock["utc"].replace("Z", "+00:00"))
    FrozenDatetime._local = local
    FrozenDatetime._utc = utc
    CURRENT_EPOCH = utc.timestamp()


set_clock(BASE_CLOCK)

CLIENT_IP = "203.0.113.9"
CLIENT_PORT = 50000
HOST = "127.0.0.1:18500"

V1_HASH = (
    "$argon2id$v=19$m=65536,t=3,p=4$rjoeD/kV0f/jECHE731uSg$"
    "3d9KPBGpuXgX5JLPb8tTy1eieUUlbIfgb+GszWz5oUE"
)
CHANGED_HASH = (
    "$argon2id$v=19$m=65536,t=3,p=4$MDEyMzQ1Njc4OWFiY2RlZg$"
    "/bfiI/wOXrc6AfJtNgaKLnDyVCIDTwqajdhCvPx/S2g"
)


def write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def token_for(label: str) -> str:
    token = base64.urlsafe_b64encode(hashlib.sha384(label.encode("utf-8")).digest())
    token = token.rstrip(b"=").decode("ascii")
    assert len(token) == 64 and re.fullmatch(r"[A-Za-z0-9_-]{64}", token)
    return token


BASE_CREATED = BASE_CLOCK["local"]

OWNER_SESSION = {"token": token_for("owner"), "username": "owner", "created_at": BASE_CREATED}
MEMBER_SESSION = {"token": token_for("member"), "username": "member", "created_at": BASE_CREATED}
MEMBER_SESSION_2 = {
    "token": token_for("member-2"),
    "username": "member",
    "created_at": BASE_CREATED,
}
BOSS_SESSION = {"token": token_for("boss"), "username": "boss", "created_at": BASE_CREATED}
EXPIRED_SESSION = {
    "token": token_for("expired"),
    "username": "member",
    "created_at": BASE_CREATED,
}
UNKNOWN_TOKEN = token_for("unknown")

BOSS_USER = {
    "username": "boss",
    "display_name": "Boss User",
    "bio": "boss bio",
    "password_hash": None,
    "role": "owner",
    "created_at": BASE_CREATED,
}


def json_text(value) -> str:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def prep(*, owner_patch=None, remove_owner=False, sessions=None, users_append=None) -> dict:
    out: dict = {}
    if owner_patch is not None:
        out["owner_patch"] = owner_patch
    if remove_owner:
        out["remove_owner"] = True
    if sessions:
        out["sessions"] = copy.deepcopy(sessions)
    if users_append:
        out["users_append"] = copy.deepcopy(users_append)
    return out


OWNER_PREP = prep(sessions=[OWNER_SESSION])
MEMBER_PREP = prep(sessions=[MEMBER_SESSION])


def make_case(
    cid: str,
    method: str,
    path: str,
    *,
    body: str = "",
    content_type: str | None = "application/json",
    auth_mode: str = "password",
    trust_localhost: bool = True,
    session_token: str | None = None,
    forwarded_proto: str | None = None,
    session_ttl_days: int | None = 90,
    prepare: dict | None = None,
    hook: str | None = None,
    clock: dict | None = None,
) -> dict:
    if method in ("GET", "HEAD"):
        origin = None
        if content_type == "application/json" and not body:
            content_type = None
    else:
        origin = f"http://{HOST}"
    return {
        "id": cid,
        "method": method,
        "path": path,
        "auth_mode": auth_mode,
        "trust_localhost": trust_localhost,
        "client": [CLIENT_IP, CLIENT_PORT],
        "host": HOST,
        "origin": origin,
        "session_token": session_token,
        "forwarded_proto": forwarded_proto,
        "content_type": content_type,
        "body": body,
        "session_ttl_days": session_ttl_days,
        "prepare": prepare or {},
        "hook": hook,
        "clock": clock,
    }


PHC_RE = re.compile(
    r"^\$argon2id\$v=19\$m=65536,t=3,p=4\$[A-Za-z0-9+/]{22}\$[A-Za-z0-9+/]{43}$"
)
TOKEN_RE = re.compile(r"^[A-Za-z0-9_-]+$")


def validate_token(token: str, length: int) -> None:
    if len(token) != length or not TOKEN_RE.fullmatch(token):
        raise AssertionError(f"unexpected token shape: {token!r}")


def normalize_auth_text(raw: str) -> str:
    """Replace non-deterministic values in raw auth.json text, never re-serialize it."""
    hash_count = 0
    hash_re = re.compile(r'(?m)^( +"password_hash": ")([^"]*)(")')

    def repl_hash(match: re.Match[str]) -> str:
        nonlocal hash_count
        value = match.group(2)
        if value == "":
            return match.group(0)
        if not PHC_RE.fullmatch(value):
            raise AssertionError(f"unexpected password_hash: {value!r}")
        hash_count += 1
        return f"{match.group(1)}<HASH_{hash_count}>{match.group(3)}"

    raw = hash_re.sub(repl_hash, raw)

    token_count = 0
    session_re = re.compile(r'(?m)^(    ")([^"]+)(": \{$)')

    def repl_session(match: re.Match[str]) -> str:
        nonlocal token_count
        token = match.group(2)
        validate_token(token, 64)
        token_count += 1
        return f"{match.group(1)}<TOKEN_{token_count}>{match.group(3)}"

    raw = session_re.sub(repl_session, raw)

    secret_re = re.compile(r'(?m)^(  "secret_key": ")([^"]*)(")')

    def repl_secret(match: re.Match[str]) -> str:
        value = match.group(2)
        if value == "":
            return match.group(0)
        validate_token(value, 43)
        return f"{match.group(1)}<SECRET_1>{match.group(3)}"

    raw = secret_re.sub(repl_secret, raw)
    return raw


def normalize_set_cookie(value: str) -> str:
    prefix = "session_token="
    if value.startswith(prefix):
        rest = value[len(prefix) :]
        end = rest.find(";")
        if end == -1:
            end = len(rest)
        token = rest[:end]
        if TOKEN_RE.fullmatch(token) and len(token) in (43, 64):
            if len(token) != 64:
                raise AssertionError(f"unexpected session token cookie: {value!r}")
            return f"{prefix}<TOKEN>{rest[end:]}"
    return value


def apply_prepare(auth: dict, case: dict) -> None:
    auth["auth_mode"] = case["auth_mode"]
    auth["trust_localhost"] = case["trust_localhost"]
    prepare = case.get("prepare") or {}
    if prepare.get("remove_owner"):
        auth["owner"] = None
    if "owner_patch" in prepare and auth["owner"] is not None:
        auth["owner"].update(prepare["owner_patch"])
    if prepare.get("sessions"):
        auth["sessions"] = {
            session["token"]: {
                "username": session["username"],
                "created_at": session["created_at"],
            }
            for session in prepare["sessions"]
        }
    if prepare.get("users_append"):
        auth["users"].extend(copy.deepcopy(prepare["users_append"]))


def reset_auth(path: Path, auth: dict) -> None:
    if path.exists():
        path.unlink()
    path.write_text(json.dumps(auth, ensure_ascii=False, indent=2), encoding="utf-8")


def reset_config(path: Path, config: dict) -> None:
    if path.exists():
        path.unlink()
    path.write_text(json.dumps(config, ensure_ascii=False, indent=2), encoding="utf-8")


def collect_profiles(data: Path) -> dict[str, str]:
    users_dir = data / "shared" / "users"
    profiles: dict[str, str] = {}
    if users_dir.is_dir():
        for path in sorted(users_dir.rglob("*")):
            if path.is_file():
                rel = path.relative_to(data).as_posix()
                profiles[rel] = path.read_text(encoding="utf-8")
    return profiles


def run() -> None:
    data = WORK / "data"
    shutil.copytree(SEED / "data", data)
    (data / "animas").mkdir(parents=True, exist_ok=True)
    (data / "animas" / "anima_user").mkdir(parents=True, exist_ok=True)
    (data / "shared").mkdir(parents=True, exist_ok=True)

    home = WORK / "home"
    home.mkdir()
    os.environ["HOME"] = str(home)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)

    from fastapi.testclient import TestClient  # noqa: E402
    from uvicorn.middleware.proxy_headers import ProxyHeadersMiddleware  # noqa: E402
    from core.auth import manager as mgr  # noqa: E402
    from core.auth.models import AuthUser, Session as RealSession  # noqa: E402
    from core.config import io as config_io  # noqa: E402
    from core.infra import startup_progress  # noqa: E402
    from server.app import create_app  # noqa: E402

    app = create_app(data / "animas", data / "shared")
    startup_progress.set_phase("ready", detail="test")
    asgi = ProxyHeadersMiddleware(app, trusted_hosts="127.0.0.1,::1")

    # All Pydantic schemas are built above with the real datetime class. Patch
    # the two runtime timestamp sources v1 uses: manager.validate_session's
    # local `from datetime import datetime`, and Session() in create_session.
    datetime_module.datetime = FrozenDatetime

    def FrozenSession(*args, **kwargs):
        kwargs.setdefault("created_at", FrozenDatetime._local)
        return RealSession(*args, **kwargs)

    mgr.Session = FrozenSession

    # add_user() constructs AuthUser without created_at; patch its module binding so
    # the Pydantic default is frozen too.
    from server.routes import users as users_routes  # noqa: E402

    RealAuthUser = users_routes.AuthUser

    def FrozenAuthUser(*args, **kwargs):
        kwargs.setdefault("created_at", FrozenDatetime._local)
        return RealAuthUser(*args, **kwargs)

    users_routes.AuthUser = FrozenAuthUser

    base_auth = json.loads((data / "auth.json").read_text(encoding="utf-8"))
    base_config = json.loads((data / "config.json").read_text(encoding="utf-8"))

    def apply_hook(name: str) -> None:
        auth_config = mgr.load_auth()
        if name == "login_hash_changed":
            user = mgr.find_user(auth_config, "member")
            assert user is not None
            user.password_hash = CHANGED_HASH
            mgr.save_auth(auth_config)
        elif name == "login_user_removed":
            auth_config.users = [u for u in auth_config.users if u.username != "member"]
            mgr.save_auth(auth_config)
        elif name == "add_duplicate":
            auth_config.users.append(
                AuthUser(
                    username="racer",
                    display_name="Race User",
                    bio="",
                    password_hash=None,
                    created_at=BASE_CREATED,
                )
            )
            mgr.save_auth(auth_config)
        elif name == "change_password_hash_changed":
            user = mgr.find_user(auth_config, "member")
            assert user is not None
            user.password_hash = CHANGED_HASH
            mgr.save_auth(auth_config)
        elif name == "change_password_user_removed":
            auth_config.users = [u for u in auth_config.users if u.username != "member"]
            mgr.save_auth(auth_config)
        else:
            raise AssertionError(f"unknown hook: {name}")

    cases = [
        # ── login ──────────────────────────────────────────────────────────
        make_case(
            "login-local-trust",
            "POST",
            "/api/auth/login",
            auth_mode="local_trust",
            body=json_text({"username": "member", "password": "member-password"}),
        ),
        make_case(
            "login-password-too-long",
            "POST",
            "/api/auth/login",
            body=json_text({"username": "member", "password": "x" * 129}),
        ),
        make_case(
            "login-unknown-user",
            "POST",
            "/api/auth/login",
            body=json_text({"username": "ghost", "password": "whatever"}),
        ),
        make_case(
            "login-owner-no-hash",
            "POST",
            "/api/auth/login",
            body=json_text({"username": "owner", "password": "anything"}),
        ),
        make_case(
            "login-owner-empty-hash",
            "POST",
            "/api/auth/login",
            prepare=prep(owner_patch={"password_hash": ""}),
            body=json_text({"username": "owner", "password": "anything"}),
        ),
        make_case(
            "login-wrong-password",
            "POST",
            "/api/auth/login",
            body=json_text({"username": "member", "password": "wrong-password"}),
        ),
        make_case(
            "login-success-member",
            "POST",
            "/api/auth/login",
            body=json_text({"username": "member", "password": "member-password"}),
        ),
        make_case(
            "login-success-member-https",
            "POST",
            "/api/auth/login",
            forwarded_proto="https",
            body=json_text({"username": "member", "password": "member-password"}),
        ),
        make_case(
            "login-success-owner",
            "POST",
            "/api/auth/login",
            prepare=prep(owner_patch={"password_hash": V1_HASH}),
            body=json_text({"username": "owner", "password": "member-password"}),
        ),
        make_case(
            "login-race-hash-changed",
            "POST",
            "/api/auth/login",
            hook="login_hash_changed",
            body=json_text({"username": "member", "password": "member-password"}),
        ),
        make_case(
            "login-race-user-removed",
            "POST",
            "/api/auth/login",
            hook="login_user_removed",
            body=json_text({"username": "member", "password": "member-password"}),
        ),
        # ── login 422 shapes ──────────────────────────────────────────────
        make_case("login-empty-body", "POST", "/api/auth/login", body=""),
        make_case("login-json-null", "POST", "/api/auth/login", body="null"),
        make_case(
            "login-text-plain",
            "POST",
            "/api/auth/login",
            content_type="text/plain",
            body="hello",
        ),
        make_case(
            "login-form-urlencoded",
            "POST",
            "/api/auth/login",
            content_type="application/x-www-form-urlencoded",
            body="username=member&password=member-password",
        ),
        make_case(
            "login-missing-content-type",
            "POST",
            "/api/auth/login",
            content_type=None,
            body=json_text({"username": "member", "password": "member-password"}),
        ),
        make_case("login-json-string", "POST", "/api/auth/login", body='"hi"'),
        make_case("login-json-array", "POST", "/api/auth/login", body="[]"),
        make_case("login-json-number", "POST", "/api/auth/login", body="42"),
        make_case("login-json-bool", "POST", "/api/auth/login", body="true"),
        make_case("login-missing-fields", "POST", "/api/auth/login", body="{}"),
        make_case(
            "login-missing-password",
            "POST",
            "/api/auth/login",
            body=json_text({"username": "member"}),
        ),
        make_case(
            "login-wrong-field-types",
            "POST",
            "/api/auth/login",
            body=json_text({"username": 1, "password": ["x"]}),
        ),
        make_case(
            "login-invalid-json-property",
            "POST",
            "/api/auth/login",
            body="{bad}",
        ),
        make_case(
            "login-invalid-json-whitespace",
            "POST",
            "/api/auth/login",
            body="   ",
        ),
        make_case(
            "login-invalid-json-trailing",
            "POST",
            "/api/auth/login",
            body=json_text({"username": "member", "password": "member-password"}) + "x",
        ),
        make_case(
            "login-invalid-json-bad-literal",
            "POST",
            "/api/auth/login",
            body="tru",
        ),
        # ── logout ────────────────────────────────────────────────────────
        make_case(
            "logout-local-trust-no-cookie",
            "POST",
            "/api/auth/logout",
            auth_mode="local_trust",
            content_type=None,
            body="",
        ),
        make_case(
            "logout-session",
            "POST",
            "/api/auth/logout",
            session_token=MEMBER_SESSION["token"],
            prepare=MEMBER_PREP,
            content_type=None,
            body="",
        ),
        make_case(
            "logout-unknown-token",
            "POST",
            "/api/auth/logout",
            session_token=UNKNOWN_TOKEN,
            content_type=None,
            body="",
        ),
        # ── users list ────────────────────────────────────────────────────
        make_case(
            "users-list-owner-session",
            "GET",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
        ),
        make_case(
            "users-list-local-trust",
            "GET",
            "/api/users",
            auth_mode="local_trust",
        ),
        make_case("users-list-unauthorized", "GET", "/api/users"),
        make_case(
            "users-list-expired-session",
            "GET",
            "/api/users",
            session_token=EXPIRED_SESSION["token"],
            prepare=prep(sessions=[EXPIRED_SESSION]),
            clock=EXPIRED_CLOCK,
        ),
        # ── add user ──────────────────────────────────────────────────────
        make_case(
            "add-user-owner-success",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text(
                {
                    "username": "alice",
                    "display_name": "Alice Example",
                    "password": "alice-password",
                    "bio": "Alice bio",
                    "role": "admin",
                }
            ),
        ),
        make_case(
            "add-user-owner-defaults",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"username": "bob", "password": "bob-password"}),
        ),
        make_case(
            "add-user-empty-display-name",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text(
                {
                    "username": "carol",
                    "display_name": "",
                    "password": "carol-password",
                    "bio": "Carol bio",
                    "role": "user",
                }
            ),
        ),
        make_case(
            "add-user-unicode",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text(
                {
                    "username": "alice_unicode",
                    "display_name": "追加 ユーザー",
                    "password": "unicode-pass",
                    "bio": "自己紹介",
                    "role": "user",
                }
            ),
        ),
        make_case(
            "add-user-newline-username",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"username": "ab\n", "password": "newline-pass"}),
        ),
        make_case(
            "add-user-invalid-short",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"username": "a", "password": "validpass"}),
        ),
        make_case(
            "add-user-invalid-start-digit",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"username": "1abc", "password": "validpass"}),
        ),
        make_case(
            "add-user-invalid-long",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"username": "a" * 32, "password": "validpass"}),
        ),
        make_case(
            "add-user-invalid-hyphen",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"username": "ab-c", "password": "validpass"}),
        ),
        make_case(
            "add-user-password-short",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"username": "shortpw", "password": "abc"}),
        ),
        make_case(
            "add-user-password-long",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"username": "longpw", "password": "x" * 129}),
        ),
        make_case(
            "add-user-duplicate-existing",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"username": "member", "password": "validpass"}),
        ),
        make_case(
            "add-user-duplicate-race",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            hook="add_duplicate",
            body=json_text({"username": "racer", "password": "racer-password"}),
        ),
        make_case(
            "add-user-anima-dir-collision",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"username": "anima_user", "password": "validpass"}),
        ),
        make_case(
            "add-user-anima-config-collision",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"username": "config_anima", "password": "validpass"}),
        ),
        make_case(
            "add-user-forbidden-member",
            "POST",
            "/api/users",
            session_token=MEMBER_SESSION["token"],
            prepare=MEMBER_PREP,
            body=json_text({"username": "newuser", "password": "validpass"}),
        ),
        make_case(
            "add-user-forbidden-local-trust",
            "POST",
            "/api/users",
            auth_mode="local_trust",
            body=json_text({"username": "newuser", "password": "validpass"}),
        ),
        make_case(
            "add-user-422-missing",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text({"display_name": "No Password"}),
        ),
        make_case(
            "add-user-422-role-invalid",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text(
                {"username": "validuser", "password": "validpass", "role": "superuser"}
            ),
        ),
        make_case(
            "add-user-422-role-null",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text(
                {"username": "validuser", "password": "validpass", "role": None}
            ),
        ),
        make_case(
            "add-user-422-types",
            "POST",
            "/api/users",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text(
                {
                    "username": 123,
                    "display_name": None,
                    "password": True,
                    "bio": [],
                    "role": "user",
                }
            ),
        ),
        # ── delete user ───────────────────────────────────────────────────
        make_case(
            "delete-user-success",
            "DELETE",
            "/api/users/member",
            session_token=OWNER_SESSION["token"],
            prepare=prep(sessions=[OWNER_SESSION, MEMBER_SESSION, MEMBER_SESSION_2]),
        ),
        make_case(
            "delete-user-forbidden-member",
            "DELETE",
            "/api/users/owner",
            session_token=MEMBER_SESSION["token"],
            prepare=MEMBER_PREP,
        ),
        make_case(
            "delete-user-forbidden-local-trust",
            "DELETE",
            "/api/users/member",
            auth_mode="local_trust",
        ),
        make_case(
            "delete-user-self",
            "DELETE",
            "/api/users/owner",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
        ),
        make_case(
            "delete-user-not-found",
            "DELETE",
            "/api/users/ghost",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
        ),
        make_case(
            "delete-user-owner-account",
            "DELETE",
            "/api/users/owner",
            session_token=BOSS_SESSION["token"],
            prepare=prep(sessions=[BOSS_SESSION], users_append=[BOSS_USER]),
        ),
        # ── change password ───────────────────────────────────────────────
        make_case(
            "change-password-local-trust-upgrade",
            "PUT",
            "/api/users/me/password",
            auth_mode="local_trust",
            body=json_text(
                {"current_password": "", "new_password": "new-owner-pass"}
            ),
        ),
        make_case(
            "change-password-local-trust-upgrade-existing-hash",
            "PUT",
            "/api/users/me/password",
            auth_mode="local_trust",
            prepare=prep(owner_patch={"password_hash": V1_HASH}),
            body=json_text(
                {"current_password": "wrong-current", "new_password": "new-owner-pass"}
            ),
        ),
        make_case(
            "change-password-local-trust-no-owner",
            "PUT",
            "/api/users/me/password",
            auth_mode="local_trust",
            prepare=prep(remove_owner=True),
            body=json_text(
                {"current_password": "", "new_password": "newpass"}
            ),
        ),
        make_case(
            "change-password-session-initially-set",
            "PUT",
            "/api/users/me/password",
            session_token=OWNER_SESSION["token"],
            prepare=OWNER_PREP,
            body=json_text(
                {"current_password": "ignored-current", "new_password": "owner-pass"}
            ),
        ),
        make_case(
            "change-password-success",
            "PUT",
            "/api/users/me/password",
            session_token=MEMBER_SESSION["token"],
            prepare=prep(sessions=[OWNER_SESSION, MEMBER_SESSION, MEMBER_SESSION_2]),
            body=json_text(
                {
                    "current_password": "member-password",
                    "new_password": "new-member-password",
                }
            ),
        ),
        make_case(
            "change-password-wrong-current",
            "PUT",
            "/api/users/me/password",
            session_token=MEMBER_SESSION["token"],
            prepare=MEMBER_PREP,
            body=json_text(
                {"current_password": "wrong-password", "new_password": "newpass"}
            ),
        ),
        make_case(
            "change-password-short-new",
            "PUT",
            "/api/users/me/password",
            session_token=MEMBER_SESSION["token"],
            prepare=MEMBER_PREP,
            body=json_text(
                {"current_password": "member-password", "new_password": "abc"}
            ),
        ),
        make_case(
            "change-password-long-new",
            "PUT",
            "/api/users/me/password",
            session_token=MEMBER_SESSION["token"],
            prepare=MEMBER_PREP,
            body=json_text(
                {
                    "current_password": "member-password",
                    "new_password": "x" * 129,
                }
            ),
        ),
        make_case(
            "change-password-race-hash-changed",
            "PUT",
            "/api/users/me/password",
            session_token=MEMBER_SESSION["token"],
            prepare=MEMBER_PREP,
            hook="change_password_hash_changed",
            body=json_text(
                {"current_password": "member-password", "new_password": "newpass"}
            ),
        ),
        make_case(
            "change-password-race-user-removed",
            "PUT",
            "/api/users/me/password",
            session_token=MEMBER_SESSION["token"],
            prepare=MEMBER_PREP,
            hook="change_password_user_removed",
            body=json_text(
                {"current_password": "member-password", "new_password": "newpass"}
            ),
        ),
        make_case(
            "change-password-422-missing",
            "PUT",
            "/api/users/me/password",
            session_token=MEMBER_SESSION["token"],
            prepare=MEMBER_PREP,
            body=json_text({"current_password": "x"}),
        ),
        make_case(
            "change-password-422-types",
            "PUT",
            "/api/users/me/password",
            session_token=MEMBER_SESSION["token"],
            prepare=MEMBER_PREP,
            body=json_text({"current_password": 1, "new_password": None}),
        ),
        # ── setup guard after setup complete ──────────────────────────────
        make_case("setup-api-complete", "GET", "/api/setup/status"),
        make_case(
            "setup-api-complete-post",
            "POST",
            "/api/setup/complete",
            content_type="application/json",
            body="{}",
        ),
        make_case("setup-redirect", "GET", "/setup"),
        make_case("setup-redirect-nested", "GET", "/setup/complete"),
    ]

    original_time = time.time
    time.time = lambda: CURRENT_EPOCH
    try:
        cases_out = []
        for case in cases:
            effective_clock = case.get("clock") or BASE_CLOCK
            set_clock(effective_clock)

            auth = copy.deepcopy(base_auth)
            apply_prepare(auth, case)
            auth_path = data / "auth.json"
            reset_auth(auth_path, auth)

            config = copy.deepcopy(base_config)
            config["server"]["session_ttl_days"] = case["session_ttl_days"]
            config_path = data / "config.json"
            reset_config(config_path, config)
            config_io.invalidate_cache()

            users_dir = data / "shared" / "users"
            if users_dir.exists():
                shutil.rmtree(users_dir)

            headers = {"Host": case["host"]}
            if case["origin"] is not None:
                headers["Origin"] = case["origin"]
            if case["session_token"] is not None:
                headers["Cookie"] = f"session_token={case['session_token']}"
            if case["forwarded_proto"] is not None:
                headers["X-Forwarded-Proto"] = case["forwarded_proto"]
            if case["content_type"] is not None:
                headers["Content-Type"] = case["content_type"]

            hook = case.get("hook")
            auth_routes = None
            users_routes = None
            original_verify = None
            original_hash = None
            if hook is not None:
                if hook in ("login_hash_changed", "login_user_removed"):
                    from server.routes import auth as auth_routes
                    from server.routes import users as users_routes

                    original_verify = auth_routes.verify_password

                    def hooked_verify(password, password_hash):
                        ok = original_verify(password, password_hash)
                        if ok:
                            apply_hook(hook)
                        return ok

                    auth_routes.verify_password = hooked_verify
                    auth_routes = auth_routes
                    users_routes = users_routes
                elif hook in (
                    "add_duplicate",
                    "change_password_hash_changed",
                    "change_password_user_removed",
                ):
                    from server.routes import users as users_routes

                    original_hash = users_routes.hash_password

                    def hooked_hash(password):
                        value = original_hash(password)
                        apply_hook(hook)
                        return value

                    users_routes.hash_password = hooked_hash
                else:
                    raise AssertionError(f"unknown hook: {hook}")

            try:
                client = TestClient(asgi, client=tuple(case["client"]))
                resp = client.request(
                    case["method"],
                    case["path"],
                    headers=headers,
                    content=case["body"].encode("utf-8"),
                    follow_redirects=False,
                )
            finally:
                if hook in ("login_hash_changed", "login_user_removed"):
                    auth_routes.verify_password = original_verify
                elif hook is not None:
                    users_routes.hash_password = original_hash

            entry = copy.deepcopy(case)
            entry["status"] = resp.status_code
            entry["response_body"] = resp.content.decode("utf-8")
            entry["set_cookie"] = [
                normalize_set_cookie(value)
                for value in resp.headers.get_list("set-cookie")
            ]
            entry["location"] = resp.headers.get("location")
            entry["auth"] = normalize_auth_text(
                auth_path.read_text(encoding="utf-8")
            )
            entry["profiles"] = collect_profiles(data)
            cases_out.append(entry)

        OUT.mkdir(parents=True, exist_ok=True)
        write_json(
            OUT / "golden.json",
            {
                "seed": "tests/fixtures/rt/web_auth_write/seed",
                "clock": BASE_CLOCK,
                "cases": cases_out,
            },
        )
        print(f"wrote {len(cases_out)} cases to {OUT / 'golden.json'}")
    finally:
        time.time = original_time
        datetime_module.datetime = REAL_DATETIME


try:
    run()
finally:
    shutil.rmtree(WORK, ignore_errors=True)
