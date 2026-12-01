"""Desktop Agent — thin Tier C launcher, config, and pairing shim.

The desktop node runtime (bridge v3 poll loop, command dispatch, project/exec/
GUI/egress/paper/codex-login handlers, browser relay, and call journal) lives
in the compiled Rust binary ``tofu-node`` (``packages/tofu-node``).

This package retains only the small Python boundary still called by the
packaged desktop launcher (``desktop/launcher.py``, ``desktop/role_window.py``,
``desktop/connect_ui.py``) and the ``python -m lib.desktop_agent`` CLI shim:

  * :mod:`lib.desktop_agent.config` — local ``desktop_agent.json`` store
  * :mod:`lib.desktop_agent.attachments` — pairing-link redeem & save
  * :mod:`lib.desktop_agent.host_identity` — per-host identity slot digests
  * :mod:`lib.desktop_agent._permissions` — deny-by-default permission policy
  * :mod:`lib.desktop_agent.links` — :class:`RustNodeLinks` supervisor

A bare import never spawns processes, touches config files, or pulls optional
GUI dependencies.
"""

from lib.desktop_agent import _permissions, attachments, config, host_identity, links

__all__ = [
    '_permissions',
    'attachments',
    'config',
    'host_identity',
    'links',
]
