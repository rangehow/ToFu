"""Private subscription-account fields on the revisioned routing aggregate.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from lib.model_routing._rust_bridge import call as _rust_call

ACCOUNT_FIELD = "subscription_accounts"
SECRET_PREFIX = "oauth_"
PROVIDER_PATTERN = r"[a-z0-9][a-z0-9_.-]{0,63}"


def account_default_scope(method: str) -> str:
    return str(_rust_call("account_default_scope", {"method": str(method or "")}))


def normalize_accounts(rows):
    return list(_rust_call("normalize_accounts", {"rows": rows}))


def retain_private_accounts(candidate, current, *, account_mutation):
    """Preserve private account metadata on generic aggregate writes."""
    return dict(
        _rust_call(
            "retain_private_accounts",
            {
                "candidate": candidate,
                "current": current,
                "account_mutation": bool(account_mutation),
            },
        )
    )
