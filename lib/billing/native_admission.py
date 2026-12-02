"""Protect original native-execution holds through the existing wallet ledger (Rust-backed)."""

import threading

from lib.billing import _rust_bridge
from lib.billing.generated_billing_contract import NATIVE_ADMISSION_KIND
from lib.identity import require_user_id


def is_protected(client, *, wallet_user_id, task_id):
    entry = client.query('billing.ledger.find', {'user_id': wallet_user_id, 'kind': NATIVE_ADMISSION_KIND, 'ref_type': 'reserve', 'ref_id': task_id}, deadline=2.0)
    if entry is None:
        return False
    _validate_entry(entry, wallet_user_id, task_id)
    return True


def _validate_entry(entry, wallet_user_id, task_id):
    if not isinstance(entry, dict):
        raise ValueError('Native reservation admission evidence differs')
    try:
        _rust_bridge.call('bill_admission_validate_entry', {'entry': entry, 'wallet': wallet_user_id, 'request_id': task_id, 'kind': NATIVE_ADMISSION_KIND, 'error_message': 'Native reservation admission evidence differs'})
    except TypeError as exc:
        raise ValueError('Native reservation admission evidence differs') from exc


def protect_before_dispatch(participant, *, budget, owner):
    owner = require_user_id(owner, context='native billing admission')
    root = budget.owned_execution_root(participant, owner=owner)
    wallet, held = root.get('_billingUserId'), root.get('_billing_reservation_micro', 0)
    if type(held) is not int or held < 0:
        raise ValueError('Native reservation requires an exact nonnegative amount')
    identity, prior = (root['id'], owner, wallet, held), root.get('_nativeBillingAdmission')
    if prior is not None and prior != identity:
        raise ValueError('Native reservation admission identity changed')
    if held and (not isinstance(wallet, str) or not wallet):
        raise ValueError('Native reservation has no original wallet')
    if not wallet or held == 0:
        return
    if root.get('_nativePricingRequired') is not True:
        raise ValueError('Native billed root has no exact fee owner')
    lock = root.get('_nativeBillingAdmissionLock') or root.setdefault('_nativeBillingAdmissionLock', threading.Lock())
    with lock:
        budget.owned_execution_root(participant, owner=owner)
        prior = root.get('_nativeBillingAdmission')
        if prior is not None:
            if prior != identity:
                raise ValueError('Native reservation admission identity changed')
            return
        from lib.billing.reservation_admission import acknowledge
        acknowledge(owner=owner, wallet=wallet, request_id=root['id'], held=held, kind=NATIVE_ADMISSION_KIND)
        budget.owned_execution_root(participant, owner=owner)
        if identity != (root['id'], root.get('_userId'), root.get('_billingUserId'), root.get('_billing_reservation_micro')):
            raise ValueError('Native reservation changed during admission')
        root['_nativeBillingAdmission'] = identity
