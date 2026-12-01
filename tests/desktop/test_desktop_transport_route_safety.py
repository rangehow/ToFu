"""Server-side bridge authentication rejection envelope contract.

Node-side route safety, TLS verification, ambient-auth suppression, and
error-envelope parsing live in Rust (``packages/tofu-node/src/poll.rs``,
``pairing.rs``, ``http.rs``) and are also verified end to end in
``tests/agent_core/test_agent_reachability_probe.py``.
"""
import asyncio

import pytest

pytestmark = pytest.mark.unit


def test_real_bridge_rejection_contract():
    from quart import Quart
    from routes._bridge_caller import bridge_unauthorized

    async def response_body():
        async with Quart(__name__).app_context():
            response, status = bridge_unauthorized()
            assert status == 401
            return await response.get_json()

    body = asyncio.run(response_body())
    assert body['error'] == 'bridge_auth_required'
