"""Secret redaction utilities ensuring zero token or API key leakage across logs and reports."""
from __future__ import annotations

import re
from typing import Any, Iterable

REDACTED = "[REDACTED]"

_BEARER_RE = re.compile(r"(?i)(\bBearer\s+)(?!\[REDACTED\])([^\s\"',;\]\}]+)")
_JSON_SECRET_RE = re.compile(
    r"""(?i)(["'](?:x[-_])?(?:api[-_]?key|(?:access|auth|bearer)[-_]token|token)["']\s*:\s*["'])(?!\[REDACTED\])([^"'\r\n]+)(["'])"""
)
_KV_SECRET_RE = re.compile(
    r"""(?i)((?:^|[\s,?&({\[]|["'])(?:x[-_])?(?:api[-_]?key|(?:access|auth|bearer)[-_]token|token)(?![A-Za-z0-9_-])["']?\s*[:=]\s*)(?!\[REDACTED\]|["']?\[REDACTED\]|(?:null|none|true|false)(?![A-Za-z0-9_-]))(?:"([^"\r\n]+)"|'([^'\r\n]+)'|([^\s,&;)}\]"']+))"""
)
_SK_TOKEN_RE = re.compile(r"\bsk-[A-Za-z0-9_\-]{12,}\b")

_SENSITIVE_DICT_KEYS: frozenset[str] = frozenset(
    {
        "authorization",
        "x-api-key",
        "x_api_key",
        "api_key",
        "api-key",
        "apikey",
        "access_token",
        "access-token",
        "auth_token",
        "auth-token",
        "bearer_token",
        "bearer-token",
        "token",
    }
)


def _kv_replace(match: re.Match[str]) -> str:
    prefix = match.group(1)
    if match.group(2) is not None:
        return f'{prefix}"{REDACTED}"'
    if match.group(3) is not None:
        return f"{prefix}'{REDACTED}'"
    return f"{prefix}{REDACTED}"


def sanitize_secret(text: object, secrets: str | Iterable[str] | None = None) -> str:
    """Replace all exact registered secrets and Bearer/API-key/token patterns with [REDACTED]."""
    rendered = str(text)
    if isinstance(secrets, str):
        secret_list = [secrets] if secrets else []
    elif secrets is not None:
        secret_list = [s for s in secrets if isinstance(s, str) and s]
    else:
        secret_list = []

    # Replace longest secrets first to avoid partial substring residue.
    for secret in sorted(set(secret_list), key=len, reverse=True):
        if secret in rendered:
            rendered = rendered.replace(secret, REDACTED)

    rendered = _BEARER_RE.sub(rf"\1{REDACTED}", rendered)
    rendered = _JSON_SECRET_RE.sub(rf"\1{REDACTED}\3", rendered)
    rendered = _KV_SECRET_RE.sub(_kv_replace, rendered)
    rendered = _SK_TOKEN_RE.sub(REDACTED, rendered)
    return rendered


class SecretScrubber:
    """Stateful registry of active secrets (access tokens, model API keys) for deep scrubbing."""

    def __init__(self, initial_secrets: Iterable[str] = ()) -> None:
        self._secrets: set[str] = set()
        for item in initial_secrets:
            self.register(item)

    def register(self, secret: str | None) -> None:
        if secret and len(secret.strip()) >= 4:
            self._secrets.add(secret.strip())

    def secrets(self) -> tuple[str, ...]:
        return tuple(sorted(self._secrets, key=len, reverse=True))

    def scrub_text(self, value: object) -> str:
        return sanitize_secret(value, self._secrets)

    def scrub_obj(self, value: Any) -> Any:
        if isinstance(value, str):
            return self.scrub_text(value)
        if isinstance(value, list):
            return [self.scrub_obj(item) for item in value]
        if isinstance(value, tuple):
            return [self.scrub_obj(item) for item in value]
        if isinstance(value, dict):
            out: dict[Any, Any] = {}
            for k, v in value.items():
                sk = self.scrub_text(k) if isinstance(k, str) else k
                if isinstance(k, str) and k.strip().lower() in _SENSITIVE_DICT_KEYS and isinstance(v, str) and v.strip():
                    out[sk] = REDACTED
                else:
                    out[sk] = self.scrub_obj(v)
            return out
        return value
