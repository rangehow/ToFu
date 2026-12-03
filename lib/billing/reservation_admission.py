"""Shared wallet barrier for native execution and direct provider requests (Rust-backed)."""

from lib.billing import _rust_bridge
from lib.billing.generated_billing_contract import NATIVE_ADMISSION_KIND, REQUEST_ADMISSION_KIND
from lib.identity import require_user_id


def validate_entry(entry, wallet, request_id, kind):
    if not isinstance(entry, dict):
        raise ValueError('Reservation admission evidence differs')
    try:
        _rust_bridge.call('bill_admission_validate_entry', {'entry': entry, 'wallet': wallet, 'request_id': request_id, 'kind': kind, 'error_message': 'Reservation admission evidence differs'})
    except TypeError as exc:
        raise ValueError('Reservation admission evidence differs') from exc


def acknowledge(*, owner, wallet, request_id, held, kind):
    from lib.billing.users import get_user
    from lib.ids import short_id
    from lib.storage import get_storage_client
    owner = require_user_id(owner, context='billing reservation admission')
    _rust_bridge.call('bill_admission_validate_reservation', {'wallet': wallet, 'request_id': request_id, 'held': held, 'kind': kind}, strict=False)
    user = get_user(wallet)
    if user is None or user.owner_user_id != owner:
        raise ValueError('Reservation wallet belongs to another owner')
    client = get_storage_client(write=True)
    reservation = client.query('billing.ledger.find', {'user_id': wallet, 'kind': 'reserve', 'ref_type': 'reserve', 'ref_id': request_id}, deadline=2.0)
    prepared = _rust_bridge.call('bill_admission_validate_reservation', {'wallet': wallet, 'request_id': request_id, 'held': held, 'kind': kind, 'reservation': reservation}, strict=False)
    result = client.command('billing.wallet.apply', {
        'user_id': wallet, 'amount_micro': 0, 'kind': kind, 'ref_type': 'reserve', 'ref_id': request_id,
        'note': 'Provider usage requires complete terminal settlement', 'allow_negative': True, 'ledger_id': prepared['ledger_id'],
    }, short_id('cmd_'), deadline=5.0)
    if not isinstance(result, dict) or not (result.get('applied') is True or result.get('duplicate') is True):
        raise ValueError('Reservation admission was not acknowledged')
    validate_entry(result.get('entry'), wallet, request_id, kind)
