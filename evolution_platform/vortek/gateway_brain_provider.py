"""Optional gateway-backed BrainPort for VORTEK (opt-in, default off).

This module is a drop-in addition to ``evolution_platform/vortek``. It does
not modify ``OllamaLocalBrain``; Claude can choose it through the existing
``LiveConversationRuntime(provider=...)`` injection point.

The provider sends exactly one non-streaming ``POST /v1/chat/completions`` to
the local Ferrum gateway on loopback. The gateway owns provider selection,
NVIDIA key storage and routing policy. The provider itself:
- requires an explicit opt-in (``VORTEK_GATEWAY_BRAIN_ENABLED=true``);
- requires the gateway bearer token (``FERRUM_GATEWAY_TOKEN``);
- calls ``authorize()`` once immediately before the HTTP request;
- has no retries and no silent fallback;
- validates that complete routing diagnostics are present;
- separates mode opt-in (``allow_cloud``) from explicit per-request data
  sharing consent (``allow_cloud_context``, default false);
- uses the gateway's local-only route unless both are true AND the call
  carries no conversation, memory or project context;
- never logs, returns or embeds the bearer token or prompt in errors.

Error classes and prompt/response helpers come from the existing
``brain_provider`` module, so the runtime's existing error handling, JSON
validation, turn identity and dispatch authorization stay unchanged.
"""

from __future__ import annotations

import json
import os
import re
import socket
from typing import Any, Callable, Mapping, NoReturn
from urllib import error as urlerror
from urllib import request as urlrequest
from urllib.parse import urlsplit

from .brain_provider import (
    BrainProposalInvalidError,
    BrainTimeoutError,
    BrainUnavailableError,
    build_brain_prompt,
    parse_brain_response,
)

DEFAULT_GATEWAY_URL = "http://127.0.0.1:8787"
DEFAULT_TIMEOUT_MS = 6000
ENV_ENABLED = "VORTEK_GATEWAY_BRAIN_ENABLED"
ENV_GATEWAY_URL = "VORTEK_GATEWAY_URL"
ENV_TOKEN = "FERRUM_GATEWAY_TOKEN"
ENV_MODEL = "VORTEK_GATEWAY_BRAIN_MODEL"
ENV_TIMEOUT_MS = "VORTEK_GATEWAY_BRAIN_TIMEOUT_MS"
ENV_EXPECTED_MODE = "VORTEK_GATEWAY_EXPECTED_MODE"
ENV_ALLOW_CLOUD = "VORTEK_GATEWAY_BRAIN_ALLOW_CLOUD"
ENV_ALLOW_CLOUD_CONTEXT = "VORTEK_GATEWAY_BRAIN_ALLOW_CLOUD_CONTEXT"

_MODEL_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._:/-]{0,79}$")
_NVAPI_RE = re.compile(r"nvapi-[A-Za-z0-9._-]+", re.IGNORECASE)
_LOOPBACK_HOSTS = ("127.0.0.1", "localhost", "::1")
_ROUTING_MODES = ("local", "hybrid", "cloud")
_PROVIDER_CLASSES = ("local", "cloud")
_MAX_RESPONSE_BYTES = 1_048_576
_MAX_ERROR_BODY_BYTES = 512
_TRUE_VALUES = frozenset(("1", "true", "yes", "on"))
_FALSE_VALUES = frozenset(("", "0", "false", "no", "off"))


def _env_bool(value: str | None, *, default: bool = False) -> bool:
    if value is None:
        return default
    lowered = value.strip().lower()
    if lowered in _TRUE_VALUES:
        return True
    if lowered in _FALSE_VALUES:
        return False
    # Fail-closed: unknown opt-in values stay off.
    return False


def gateway_brain_enabled(environ: Mapping[str, str] | None = None) -> bool:
    """Return True only with an explicit, valid opt-in value."""
    env = os.environ if environ is None else environ
    return _env_bool(env.get(ENV_ENABLED), default=False)


def _normalize_loopback_url(base_url: Any) -> str:
    if not isinstance(base_url, str) or not base_url.strip():
        raise ValueError("gateway_base_url_not_loopback")
    base = base_url.strip().rstrip("/")
    parsed = urlsplit(base)
    try:
        _ = parsed.port
    except ValueError as exc:
        raise ValueError("gateway_base_url_not_loopback") from exc
    host = (parsed.hostname or "").lower()
    if (
        parsed.scheme != "http"
        or host not in _LOOPBACK_HOSTS
        or parsed.username
        or parsed.password
        or parsed.query
        or parsed.fragment
        or parsed.path not in ("", "/")
    ):
        raise ValueError("gateway_base_url_not_loopback")
    return base


def _validate_token(token: Any) -> str:
    if not isinstance(token, str):
        raise ValueError("gateway_brain_token_invalid")
    value = token.strip()
    if not value:
        raise ValueError("gateway_brain_token_missing")
    if any(ch.isspace() or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value):
        raise ValueError("gateway_brain_token_invalid")
    if len(value) > 1024:
        raise ValueError("gateway_brain_token_invalid")
    return value


def _allowed_capabilities(capabilities: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Mirror the existing CA05 read-only capability filter."""
    allowed: list[dict[str, Any]] = []
    for cap in capabilities or []:
        if not isinstance(cap, dict):
            continue
        if (
            cap.get("action_id") == "system.read_status"
            and cap.get("action_version") == "0.1.0"
            and cap.get("effect_class") == "read_only"
            and cap.get("risk_tier") == 0
        ):
            allowed.append(
                {
                    "capability_id": cap.get("capability_id"),
                    "version": cap.get("version"),
                    "action_id": "system.read_status",
                    "action_version": "0.1.0",
                    "effect_class": "read_only",
                    "risk_tier": 0,
                }
            )
    return allowed


class _NoRedirectHandler(urlrequest.HTTPRedirectHandler):
    """Never follow redirects: a redirect could leak the bearer token."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[override]
        return None


class GatewayBrainProvider:
    """BrainPort implementation that calls the local Ferrum gateway."""

    provider_id = "ferrum-gateway"

    def __init__(
        self,
        *,
        base_url: str = DEFAULT_GATEWAY_URL,
        token: str,
        model: str | None = None,
        timeout_ms: int = DEFAULT_TIMEOUT_MS,
        expected_mode: str | None = None,
        allow_cloud: bool = False,
        allow_cloud_context: bool = False,
    ) -> None:
        self.base_url = _normalize_loopback_url(base_url)
        self._token = _validate_token(token)
        if model is not None:
            if not isinstance(model, str) or not _MODEL_RE.match(model.strip()):
                raise ValueError("brain_model_invalid")
            model = model.strip()
        if (
            isinstance(timeout_ms, bool)
            or not isinstance(timeout_ms, int)
            or not (50 <= timeout_ms <= 30000)
        ):
            raise ValueError("brain_timeout_invalid")
        if expected_mode is not None:
            expected_mode = str(expected_mode).strip().lower()
            if expected_mode not in _ROUTING_MODES:
                raise ValueError("gateway_expected_mode_invalid")
        if not isinstance(allow_cloud, bool):
            raise ValueError("gateway_allow_cloud_invalid")
        if not isinstance(allow_cloud_context, bool):
            raise ValueError("gateway_allow_cloud_context_invalid")
        self.model = model
        self.timeout_ms = timeout_ms
        self.expected_mode = expected_mode
        self.allow_cloud = allow_cloud
        self.allow_cloud_context = allow_cloud_context
        self.last_request_options: dict[str, Any] | None = None
        self.last_routing: dict[str, Any] | None = None
        self.last_error: str | None = None
        self.last_timeout_class: str | None = None
        self.calls = 0
        self._opener = urlrequest.build_opener(_NoRedirectHandler())

    # ------------------------------------------------------------ helpers
    def _redact(self, text: str, limit: int = 200) -> str:
        cleaned = str(text or "")
        if self._token:
            cleaned = cleaned.replace(self._token, "[redacted]")
        cleaned = _NVAPI_RE.sub("[redacted]", cleaned)
        cleaned = "".join(
            ch if ch.isprintable() and ch not in "\r\n\t" else " " for ch in cleaned
        )
        return cleaned[:limit].strip()

    def _unavailable(self, message: str) -> NoReturn:
        self.last_error = "brain_unavailable"
        raise BrainUnavailableError(self._redact(message))

    def _timeout(self) -> NoReturn:
        self.last_error = "brain_timeout"
        self.last_timeout_class = "inference_timeout"
        raise BrainTimeoutError()

    def _metadata_value(
        self,
        headers: Any,
        ferrum: dict[str, Any],
        header_name: str,
        key: str,
    ) -> str | None:
        value: Any = None
        if headers is not None:
            value = headers.get(header_name)
        if value is None:
            value = ferrum.get(key)
        if not isinstance(value, str):
            return None
        cleaned = value.strip()
        if not cleaned or len(cleaned) > 128:
            return None
        if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in cleaned):
            return None
        return cleaned

    # -------------------------------------------------------------- BrainPort
    def propose(
        self,
        utterance: str,
        capabilities: list[dict[str, Any]],
        observations: list[dict[str, Any]],
        *,
        authorize: Callable[[], bool] | None = None,
        allow_cloud_context: bool | None = None,
    ) -> dict[str, Any] | None:
        return self.propose_context(
            utterance,
            capabilities,
            observations,
            {},
            authorize=authorize,
            allow_cloud_context=allow_cloud_context,
        )

    def propose_context(
        self,
        utterance: str,
        capabilities: list[dict[str, Any]],
        observations: list[dict[str, Any]],
        context: dict[str, Any],
        *,
        authorize: Callable[[], bool] | None = None,
        allow_cloud_context: bool | None = None,
    ) -> dict[str, Any] | None:
        if observations or not isinstance(utterance, str) or not utterance.strip():
            return None
        if allow_cloud_context is not None and not isinstance(allow_cloud_context, bool):
            raise ValueError("gateway_allow_cloud_context_invalid")
        allowed = _allowed_capabilities(capabilities)
        if not allowed:
            return None
        context_consent = (
            self.allow_cloud_context
            if allow_cloud_context is None
            else allow_cloud_context
        )
        prompt = build_brain_prompt(utterance, allowed, context)
        # allow_cloud releases the utterance only, never accompanying context.
        local_only = (
            not self.allow_cloud
            or not context_consent
            or any(dict(context or {}).values())
        )
        path = "/v1/local/chat/completions" if local_only else "/v1/chat/completions"
        self.calls += 1
        self.last_error = None
        self.last_timeout_class = None
        self.last_routing = None
        self.last_request_options = {
            "endpoint": f"{self.base_url}{path}",
            "model": self.model,
            "stream": False,
        }
        payload: dict[str, Any] = {
            "messages": [{"role": "user", "content": prompt}],
            "stream": False,
            # Explicit per-request data sharing consent, separate from
            # allow_cloud (mode opt-in). Default false: gateway must stay local.
            "allow_cloud_context": context_consent,
        }
        if self.model is not None:
            payload["model"] = self.model
        body = json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode(
            "utf-8"
        )
        request = urlrequest.Request(
            f"{self.base_url}{path}",
            data=body,
            method="POST",
            headers={
                "Authorization": f"Bearer {self._token}",
                "Content-Type": "application/json",
                "Accept": "application/json",
            },
        )

        # Dispatch authorization is consumed at the transport boundary, directly
        # before the single HTTP request. Without authorization nothing is sent.
        if authorize is not None:
            if not callable(authorize):
                self._unavailable("Gateway-Brain-Autorisierung ungueltig.")
            try:
                permitted = bool(authorize())
            except Exception as exc:
                self.last_error = "brain_unavailable"
                raise BrainUnavailableError(
                    self._redact("Gateway-Brain-Autorisierung fehlgeschlagen.")
                ) from exc
            if not permitted:
                self._unavailable("Gateway-Brain-Aufruf nicht autorisiert.")

        timeout = max(0.05, self.timeout_ms / 1000.0)
        try:
            with self._opener.open(request, timeout=timeout) as response:
                status = getattr(response, "status", 200)
                headers = response.headers
                raw = response.read(_MAX_RESPONSE_BYTES + 1)
        except urlerror.HTTPError as exc:
            status = exc.code
            try:
                detail = exc.read(_MAX_ERROR_BODY_BYTES).decode("utf-8", "replace")
            except Exception:
                detail = ""
            finally:
                try:
                    exc.close()
                except Exception:
                    pass
            if status in (408, 504):
                self._timeout()
            snippet = self._redact(detail, 160)
            message = f"Gateway HTTP {status}"
            if snippet:
                message += f": {snippet}"
            self._unavailable(message)
        except (urlerror.URLError, TimeoutError, socket.timeout) as exc:
            reason = getattr(exc, "reason", exc)
            if isinstance(reason, (TimeoutError, socket.timeout)) or "timed out" in str(
                reason
            ).lower():
                self._timeout()
            self._unavailable("Gateway nicht erreichbar.")
        except OSError as exc:
            if isinstance(exc, (TimeoutError, socket.timeout)):
                self._timeout()
            self._unavailable("Gateway nicht erreichbar.")
        except Exception as exc:
            self.last_error = "brain_unavailable"
            raise BrainUnavailableError(
                self._redact(f"Gateway-Aufruf fehlgeschlagen: {exc}")
            ) from exc

        if status in (408, 504):
            self._timeout()
        if status != 200:
            self._unavailable(f"Gateway HTTP {status}")
        if len(raw) > _MAX_RESPONSE_BYTES:
            self._unavailable("Gateway-Antwort ueberschreitet das Groessenlimit.")
        try:
            parsed_body = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            self._unavailable("Gateway-Antwort ist kein gueltiges JSON.")
        if not isinstance(parsed_body, dict):
            self._unavailable("Gateway-Antwort hat ein ungueltiges Format.")
        ferrum = parsed_body.get("ferrum")
        if not isinstance(ferrum, dict):
            ferrum = {}

        provider = self._metadata_value(headers, ferrum, "x-ferrum-provider", "provider")
        provider_class = self._metadata_value(
            headers, ferrum, "x-ferrum-provider-class", "provider_class"
        )
        model = self._metadata_value(headers, ferrum, "x-ferrum-model", "model")
        if model is None and isinstance(parsed_body.get("model"), str):
            model = self._metadata_value(
                {"x-ferrum-model": parsed_body.get("model")},
                {},
                "x-ferrum-model",
                "model",
            )
        mode = self._metadata_value(
            headers, ferrum, "x-ferrum-routing-mode", "mode"
        )
        reason = self._metadata_value(
            headers, ferrum, "x-ferrum-routing-reason", "reason"
        )
        if (
            provider is None
            or provider_class not in _PROVIDER_CLASSES
            or model is None
            or mode not in _ROUTING_MODES
            or reason is None
        ):
            self._unavailable(
                "Gateway-Antwort ohne vollstaendige Routing-Diagnose (fail-closed)."
            )
        if local_only and (mode, provider_class) != ("local", "local"):
            self._unavailable("Lokale Gateway-Route lieferte keine lokale Antwort.")
        if (
            self.expected_mode is not None
            and mode != self.expected_mode
            and not local_only
        ):
            self._unavailable("Gateway-Routing-Modus weicht von der Erwartung ab.")
        if mode == "local" and provider_class != "local":
            self._unavailable("Gateway-Diagnose widerspruechlich (local/cloud).")
        if mode == "cloud" and provider_class != "cloud":
            self._unavailable("Gateway-Diagnose widerspruechlich (cloud/local).")
        if provider_class == "cloud" and not self.allow_cloud:
            self._unavailable("Cloud-Antwort ohne Runtime-Opt-in abgelehnt.")
        if provider_class == "cloud" and not context_consent:
            self._unavailable(
                "Cloud-Antwort ohne explizite Datenfreigabe abgelehnt."
            )

        content_policy = self._metadata_value(
            {}, ferrum, "x-ferrum-content-policy", "content_policy"
        )
        candidates_value = ferrum.get("candidates")
        candidates: list[str] = []
        if isinstance(candidates_value, list):
            for item in candidates_value[:16]:
                if isinstance(item, str):
                    cleaned = self._metadata_value(
                        {"x": item}, {}, "x", "x"
                    )
                    if cleaned is not None:
                        candidates.append(cleaned)
        complex_value = ferrum.get("complex")
        self.last_routing = {
            "provider": provider,
            "provider_class": provider_class,
            "model": model,
            "mode": mode,
            "reason": reason,
            "content_policy": content_policy,
            "complex": complex_value if isinstance(complex_value, bool) else None,
            "candidates": candidates,
        }

        choices = parsed_body.get("choices")
        if (
            not isinstance(choices, list)
            or not choices
            or not isinstance(choices[0], dict)
            or not isinstance(choices[0].get("message"), dict)
        ):
            self._unavailable("Gateway-Antwort enthaelt keine Brain-Nachricht.")
        content = choices[0]["message"].get("content")
        if not isinstance(content, str):
            self._unavailable("Gateway-Antwort enthaelt keinen Textinhalt.")
        try:
            return parse_brain_response(content, allowed, utterance=utterance)
        except BrainProposalInvalidError:
            self.last_error = "proposal_invalid"
            raise


def gateway_brain_provider_from_env(
    *, environ: Mapping[str, str] | None = None
) -> GatewayBrainProvider | None:
    """Build the optional gateway provider from environment variables.

    Default is off: returns ``None`` unless ``VORTEK_GATEWAY_BRAIN_ENABLED`` is
    explicitly truthy. Missing token when enabled is a configuration error.
    """
    env = os.environ if environ is None else environ
    if not gateway_brain_enabled(env):
        return None
    token = env.get(ENV_TOKEN, "")
    if not isinstance(token, str) or not token.strip():
        raise ValueError("gateway_brain_token_missing")
    base_url = env.get(ENV_GATEWAY_URL, "")
    if not isinstance(base_url, str) or not base_url.strip():
        base_url = DEFAULT_GATEWAY_URL
    model_raw = env.get(ENV_MODEL, "")
    model = model_raw.strip() if isinstance(model_raw, str) and model_raw.strip() else None
    timeout_raw = env.get(ENV_TIMEOUT_MS, "")
    timeout_ms = DEFAULT_TIMEOUT_MS
    if isinstance(timeout_raw, str) and timeout_raw.strip():
        try:
            timeout_ms = int(timeout_raw.strip())
        except ValueError as exc:
            raise ValueError("gateway_brain_timeout_invalid") from exc
    expected_mode_raw = env.get(ENV_EXPECTED_MODE, "")
    expected_mode = (
        expected_mode_raw.strip().lower()
        if isinstance(expected_mode_raw, str) and expected_mode_raw.strip()
        else None
    )
    allow_cloud = _env_bool(env.get(ENV_ALLOW_CLOUD), default=False)
    allow_cloud_context = _env_bool(env.get(ENV_ALLOW_CLOUD_CONTEXT), default=False)
    return GatewayBrainProvider(
        base_url=base_url,
        token=token.strip(),
        model=model,
        timeout_ms=timeout_ms,
        expected_mode=expected_mode,
        allow_cloud=allow_cloud,
        allow_cloud_context=allow_cloud_context,
    )
