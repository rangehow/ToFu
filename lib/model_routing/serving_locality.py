"""Pure serving-location classification from owned route facts, never model names.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from lib.model_routing._rust_bridge import call as _rust_call


def is_local_inference(*, protocol="", credential_kind="", brand="", base_url=""):
    from lib.llm_dispatch.discovery._url import _local_cidrs

    return bool(
        _rust_call(
            "is_local_inference",
            {
                "protocol": str(protocol or ""),
                "credential_kind": str(credential_kind or ""),
                "brand": str(brand or ""),
                "base_url": str(base_url or ""),
                "local_cidrs": [str(net) for net in _local_cidrs()],
            },
        )
    )


def candidate_is_local_inference(candidate):
    return is_local_inference(
        protocol=candidate.connection.get("protocol", ""),
        credential_kind=candidate.credential.get("kind", ""),
        brand=candidate.provider.get("brand", ""),
        base_url=candidate.connection.get("base_url", ""),
    )
