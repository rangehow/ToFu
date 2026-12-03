"""Append-only billing ledger repository over semantic Sidecar RPC (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import time
from typing import List, Optional

from lib.billing import _rust_bridge
from lib.billing.generated_billing_contract import LEDGER_KINDS
from lib.ids import short_id
from lib.storage import get_storage_client


@dataclass(frozen=True)
class LedgerEntry:
    id: str
    user_id: str
    ts: int
    amount_micro: int
    kind: str
    ref_type: str
    ref_id: str
    balance_after_micro: int
    note: str = ''

    @classmethod
    def from_row(cls, row) -> 'LedgerEntry':
        return cls(str(row['id']), str(row['user_id']), int(row['ts']), int(row['amount_micro']), str(row['kind']), str(row.get('ref_type') or ''), str(row.get('ref_id') or ''), int(row['balance_after_micro']), str(row.get('note') or ''))


def find_existing(user_id: str, kind: str, ref_type: str, ref_id: str) -> Optional[LedgerEntry]:
    if not (ref_type and ref_id):
        return None
    val = get_storage_client().query('billing.ledger.find', {'user_id': user_id, 'kind': kind, 'ref_type': ref_type, 'ref_id': ref_id}, deadline=2.0)
    return LedgerEntry.from_row(val) if val is not None else None


def append_entry(*, user_id: str, amount_micro: int, kind: str, balance_after_micro: int, ref_type: str = '', ref_id: str = '', note: str = '', ts: Optional[int] = None) -> LedgerEntry:
    prepared = _rust_bridge.call('bill_ledger_prepare_append', {
        'ledger_id': short_id('led_'), 'user_id': user_id or '', 'ts': int(time.time()) if ts is None else int(ts),
        'amount_micro': int(amount_micro), 'kind': kind, 'ref_type': ref_type, 'ref_id': ref_id,
        'balance_after_micro': int(balance_after_micro), 'note': note,
    })
    return LedgerEntry.from_row(get_storage_client(write=True).command('billing.ledger.append', prepared['payload'], prepared['command_id'], deadline=5.0))


def list_entries(user_id: str, *, limit: int = 100, offset: int = 0, kinds: Optional[List[str]] = None, since_ts: Optional[int] = None) -> List[LedgerEntry]:
    payload = {'user_id': user_id, 'limit': int(limit), 'offset': int(offset), 'kinds': list(kinds or [])}
    if since_ts is not None:
        payload['since_ts'] = int(since_ts)
    return [LedgerEntry.from_row(r) for r in get_storage_client().query('billing.ledger.list', payload, deadline=5.0)]


def recompute_balance(user_id: str) -> int:
    return int(get_storage_client().query('billing.ledger.recompute', {'user_id': user_id}, deadline=5.0)['balance_micro'])


__all__ = ['LEDGER_KINDS', 'LedgerEntry', 'append_entry', 'find_existing', 'list_entries', 'recompute_balance']
