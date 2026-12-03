"""Immutable application results for repository-free authoring operations."""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class AuthoringPlanResult:
    plan: dict
    inspection: dict


@dataclass(frozen=True)
class AuthoringBuiltinResult:
    definition: dict | None
    inspection: dict | None


__all__ = ['AuthoringPlanResult', 'AuthoringBuiltinResult']
