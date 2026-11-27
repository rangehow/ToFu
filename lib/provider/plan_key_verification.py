"""Extra key-possession proofs for plan vendors whose model listing is public.

A coding-plan key must be proven by an endpoint that refuses an unknown key.
Most vendors' authenticated ``/models`` listing does that.  Command Code's
Provider API publishes its catalog without authentication, so a 200 listing is
not evidence that the pasted key exists; its control-plane identity read is.
The registry keeps that vendor-specific proof out of the generic plan-connect
flow while still running before any credential is staged.
"""

from __future__ import annotations

from lib.provider.command_code_usage import verify_command_code_plan_key

#: Plan provider id → callable that raises a typed ModelRoutingError unless the
#: pasted key is accepted by an authenticated endpoint.
PLAN_KEY_VERIFIERS = {
    'command_code': verify_command_code_plan_key,
}


def verify_plan_key_possession(provider: str, api_key: str) -> None:
    """Run the plan's extra key proof when one is registered."""
    verifier = PLAN_KEY_VERIFIERS.get(str(provider or '').strip())
    if verifier is not None:
        verifier(api_key)


__all__ = ['PLAN_KEY_VERIFIERS', 'verify_plan_key_possession']
