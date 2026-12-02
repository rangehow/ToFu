"""Secret counts do not admit demand; cleanup reaches beyond active prefixes."""
import json

import pytest

from lib.model_routing import InMemoryModelRoutingRepository, OwnerBoundary
from tests.support.rust_sql_authority import rust_sql_authority

pytestmark = pytest.mark.unit


def test_memory_secret_demand_preserves_late_update_and_owner_scope():
    repository = InMemoryModelRoutingRepository()
    boundary = OwnerBoundary(7, 'workspace')
    for index in range(2105):
        repository.put_secret(boundary, 'fixture-value', secret_reference=f'secret-{index:04}')
    repository.put_secret(boundary, 'replacement', secret_reference='secret-2104')
    assert repository.resolve_secret(boundary, 'secret-2104') == 'replacement'
    foreign = OwnerBoundary(8, 'workspace')
    repository.put_secret(foreign, 'foreign', secret_reference='secret-2104')
    assert repository.resolve_secret(foreign, 'secret-2104') == 'foreign'
    assert repository.resolve_secret(boundary, 'secret-2104') == 'replacement'


def test_sql_secret_demand_and_cleanup_preserve_full_active_set(tmp_path):
    with rust_sql_authority(tmp_path) as authority:
        client = authority.client
        boundary = {'owner_user_id': 7, 'tenant_id': 'workspace'}
        for index in range(2105):
            client.command(
                'model_routing.secret.put',
                dict(boundary, secret_reference=f'secret-{index:04}',
                     ciphertext='fixture-sealed', key_hint='hint',
                     updated_at=float(index + 1)),
                f'secret-put-{index}',
            )
        rows = client.query('model_routing.secret.list', boundary)
        assert len(rows) == 2105
        assert rows[-1]['secret_reference'] == 'secret-2104'
        assert 'ciphertext' not in json.dumps(rows)
        foreign = dict(boundary, owner_user_id=8)
        client.command(
            'model_routing.secret.put',
            dict(foreign, secret_reference='secret-2104',
                 ciphertext='foreign-sealed', key_hint='foreign', updated_at=1.0),
            'secret-put-foreign',
        )
        assert len(client.query('model_routing.secret.list', foreign)) == 1
        active = [f'secret-{index:04}' for index in range(1800)]
        prune = dict(boundary, active_secret_references=active, updated_before=3000.0)
        first = client.command('model_routing.secret.prune', prune, 'prune-1')
        assert first['count'] == 256
        assert first['removed'][0] == 'secret-1800'
        second = client.command('model_routing.secret.prune', prune, 'prune-2')
        assert second['count'] == 49
        assert second['removed'][-1] == 'secret-2104'
        assert client.command('model_routing.secret.prune', prune, 'prune-3')['count'] == 0
        assert len(client.query('model_routing.secret.list', boundary)) == 1800
        assert client.query(
            'model_routing.secret.get', dict(foreign, secret_reference='secret-2104')
        )['ciphertext'] == 'foreign-sealed'
