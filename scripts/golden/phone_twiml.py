#!/usr/bin/env python3
"""Generate PH1 phone TwiML fixtures from v1 route functions.

Run with the v1 Python environment (FastAPI/pydantic installed), e.g.:

    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/phone_twiml.py

No network, vault, or real data directory is used: config, vault PIN, TTS, and
the stream token issuer are synthetic monkeypatches around the v1 endpoints.
The generated fixtures are byte-compared by the Rust phone route tests.
"""
from __future__ import annotations

import asyncio
import os
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
OUT_DIR = Path(__file__).resolve().parents[2] / "tests" / "fixtures" / "rt" / "phone"

sys.path.insert(0, str(V1_ROOT))

import server.routes.phone as phone_mod  # noqa: E402
import core.phone.alert as alert_mod  # noqa: E402
from core.config.schemas import AnimaWorksConfig, PhoneConfig, VoiceConfig  # noqa: E402
from core.i18n import t  # noqa: E402
from core.phone.alert import PhoneAlert  # noqa: E402
from core.voice.speech_text import prepare_speech  # noqa: E402


PHONE = PhoneConfig(
    enabled=True,
    anima="aoi",
    public_base_url="https://phone.example.test",
    from_number="+15557654321",
    owner_numbers=["+15551234567"],
    pin_vault_key="AOI_PHONE_PIN",
)
APP = AnimaWorksConfig(phone=PHONE, voice=VoiceConfig(default_tts_provider="irodori"))
TEMP_ANIMAS = Path(tempfile.mkdtemp(prefix="phone-golden-animas-"))


def endpoint(path: str, method: str = "POST"):
    router = phone_mod.create_phone_router()
    for route in router.routes:
        if getattr(route, "path", None) == path and method in getattr(route, "methods", set()):
            return route.endpoint
    raise LookupError(f"{method} {path} not found")


class FakeRequest:
    def __init__(self, params: dict[str, str] | None = None, query: dict[str, str] | None = None):
        self.params = params or {}
        self.query_params = query or {}
        self.app = SimpleNamespace(state=SimpleNamespace(animas_dir=TEMP_ANIMAS))


async def fake_verified(request):
    return APP, PHONE, request.params


async def fake_synthesize_speech(*args, **kwargs):
    raise RuntimeError("synthetic TTS failure -> <Say> fallback")


def install_patches():
    phone_mod._start_warmup = lambda *args, **kwargs: None
    phone_mod._verified_request = fake_verified
    phone_mod._pin_from_vault = lambda _config: "1234"
    phone_mod.synthesize_speech = fake_synthesize_speech
    phone_mod.phone_stream_tokens.issue = lambda call_sid: "golden-stream-token"
    phone_mod.phone_stream_tokens.revoke_for_call = lambda call_sid: None


def register_alert(alert_id: str, subject: str, body: str) -> None:
    alert_text = t(
        "phone.alert_intro",
        locale=APP.locale,
        anima=PHONE.anima,
        subject=subject,
        body=body,
    )
    placeholder = t("phone.link_placeholder", locale=APP.locale)
    spoken = prepare_speech(
        alert_text,
        provider=None,
        link_placeholder=placeholder,
        max_chars=400,
    ).spoken
    alert_mod._alerts[alert_id] = PhoneAlert(
        alert_id=alert_id,
        anima=PHONE.anima,
        config=PHONE,
        spoken_text=spoken,
        audio_token="",
    )


async def main() -> None:
    install_patches()
    OUT_DIR.mkdir(parents=True, exist_ok=True)

    voice = endpoint("/webhooks/twilio/voice")
    pin = endpoint("/webhooks/twilio/pin")
    status = endpoint("/webhooks/twilio/status")

    def write(name: str, response) -> None:
        body = response.body
        expected = "<Response>" if name != "status.txt" else ""
        if name != "status.txt":
            assert body.startswith(b"<Response>") and body.endswith(b"</Response>"), body
        else:
            assert body == b""
        (OUT_DIR / name).write_bytes(body)

    register_alert("alert-1", "Synthetic alert", "Please check the synthetic alert body.")
    resp = await voice(
        FakeRequest(
            {
                "CallSid": "CA-alert-1",
                "Direction": "inbound",
                "From": "+15551234567",
            },
            query={"alert": "alert-1"},
        )
    )
    write("voice_alert.txt", resp)

    resp = await voice(
        FakeRequest(
            {"CallSid": "CA-alert-1", "Digits": "1"},
            query={"alert": "alert-1", "phase": "choice"},
        )
    )
    write("voice_alert_choice_ack.txt", resp)

    register_alert("alert-2", "Synthetic alert", "Please check the synthetic alert body.")
    resp = await voice(
        FakeRequest(
            {"CallSid": "CA-alert-2", "Digits": "2"},
            query={"alert": "alert-2", "phase": "choice"},
        )
    )
    write("voice_alert_choice_pin.txt", resp)

    phone_mod.phone_sessions.create("CA-pin-wrong", PHONE.anima, kind="inbound")
    resp = await pin(
        FakeRequest(
            {"CallSid": "CA-pin-wrong", "Digits": "9999"},
        )
    )
    write("voice_pin_wrong.txt", resp)

    phone_mod.phone_sessions.create("CA-pin-locked", PHONE.anima, kind="inbound")
    session = phone_mod.phone_sessions.get("CA-pin-locked")
    session.pin_failures = 2
    resp = await pin(
        FakeRequest(
            {"CallSid": "CA-pin-locked", "Digits": "9999"},
        )
    )
    write("voice_pin_locked.txt", resp)

    phone_mod.phone_sessions.create("CA-pin-ok", PHONE.anima, kind="inbound")
    resp = await pin(
        FakeRequest(
            {"CallSid": "CA-pin-ok", "Digits": "1234"},
        )
    )
    write("voice_pin_ok.txt", resp)

    resp = await voice(
        FakeRequest(
            {
                "CallSid": "CA-inbound-1",
                "Direction": "inbound",
                "From": "+15551234567",
            }
        )
    )
    write("no_alert_voice_owner.txt", resp)

    resp = await voice(
        FakeRequest(
            {
                "CallSid": "CA-inbound-2",
                "Direction": "inbound",
                "From": "+15559999999",
            }
        )
    )
    write("no_alert_voice_stranger.txt", resp)

    resp = await status(
        FakeRequest(
            {"CallSid": "CA-alert-1", "CallStatus": "completed"},
            query={"alert": "alert-1"},
        )
    )
    write("status.txt", resp)

    print(f"wrote fixtures to {OUT_DIR}")


if __name__ == "__main__":
    asyncio.run(main())
