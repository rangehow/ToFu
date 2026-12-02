"""Exact payment amounts (pure-Rust arbitrary-precision decimal & ROUND_HALF_EVEN)."""

from decimal import Decimal
import math

from lib.billing import _rust_bridge


def _to_wire_decimal(value: object, field: str):
    if isinstance(value, bool) or not isinstance(value, (str, int, float, Decimal)):
        raise ValueError(f'{field} must be a finite positive decimal')
    if isinstance(value, float) and not math.isfinite(value):
        return str(value)
    return str(value)


def positive_decimal(value: object, *, field: str) -> Decimal:
    wire = _to_wire_decimal(value, field)
    normalized = _rust_bridge.call(
        'bill_payment_positive_decimal',
        {'value': wire, 'field': field},
    )
    return Decimal(normalized)


def credit_micro(amount_minor: int, rate: Decimal) -> int:
    if type(amount_minor) is not int:
        raise ValueError('amount_minor must be a positive signed 64-bit integer')
    rate_wire = _to_wire_decimal(rate, 'credit_micro')
    return int(
        _rust_bridge.call(
            'bill_payment_credit_micro',
            {'amount_minor': amount_minor, 'rate': rate_wire},
        )
    )


def yuan_to_minor(value: object) -> int:
    wire = _to_wire_decimal(value, 'amount_yuan')
    return int(_rust_bridge.call('bill_payment_yuan_to_minor', {'value': wire}))
